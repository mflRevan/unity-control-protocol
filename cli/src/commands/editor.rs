use crate::bridge_lifecycle::{self, BridgeWaitOutcome, WaitMode, WaitStatus};
use crate::discovery;
use crate::editor_runtime;
use crate::output;
use clap::Subcommand;
use std::fs;
use std::io::{self, Write};
use std::time::Duration;

use super::{Context, resolve_project_path};

/// Manage the Unity editor process for the detected project: open, close, restart, and inspect it.
/// Operates on whichever editor UCP launched or discovered for the project, no id needed. Reach for
/// this to bring the editor up before other commands, recover from a wedged session, or read its log.
#[derive(Subcommand)]
pub enum EditorAction {
    /// Open the Unity editor and wait for the bridge
    Open,
    /// Close the Unity editor for the project
    Close {
        /// Close even if the active scene has unsaved changes (they are lost)
        #[arg(long)]
        discard_changes: bool,
        /// Force kill the editor if graceful shutdown times out
        #[arg(long)]
        force: bool,
    },
    /// Restart the Unity editor for the project
    Restart {
        /// Restart even if the active scene has unsaved changes (they are lost)
        #[arg(long)]
        discard_changes: bool,
        /// Force kill the editor if graceful shutdown times out
        #[arg(long)]
        force: bool,
    },
    /// Show editor runtime status for the project
    Status,
    /// Print the Unity editor log for the project
    Logs {
        /// Number of trailing lines to show
        #[arg(long, default_value_t = 200)]
        lines: usize,
    },
    /// List all running Unity editor processes discovered by UCP
    Ps,
    /// List the modal dialogs currently blocking this project's editor, or press a button on one
    Dialog {
        /// Button label to press (exact or substring, case-insensitive), e.g. "Ignore"
        #[arg(long, value_name = "BUTTON")]
        answer: Option<String>,
    },
}

pub async fn run(action: EditorAction, ctx: &Context) -> anyhow::Result<()> {
    match action {
        EditorAction::Ps => ps(ctx),
        EditorAction::Open => open(ctx).await,
        EditorAction::Close { force, discard_changes } => close(ctx, force, discard_changes).await,
        EditorAction::Restart { force, discard_changes } => restart(ctx, force, discard_changes).await,
        EditorAction::Status => status(ctx),
        EditorAction::Logs { lines } => logs(ctx, lines),
        EditorAction::Dialog { answer } => dialog(ctx, answer),
    }
}

/// Modal dialogs block Unity's main thread, and with it every bridge request, while the bridge
/// socket keeps answering; this is the escape hatch for the unknown ones the CLI refuses to
/// answer on its own.
fn dialog(ctx: &Context, answer: Option<String>) -> anyhow::Result<()> {
    let project = resolve_project_path(ctx)?;
    let dialogs = discovery::list_unity_dialogs(&project);

    if let Some(label) = answer {
        let pressed = discovery::answer_unity_dialog(&project, &label)?;
        if ctx.json {
            output::print_json(&output::success_json(serde_json::json!({
                "answered": pressed,
                "dialogs": dialogs.iter().map(dialog_json).collect::<Vec<_>>(),
            })));
            return Ok(());
        }
        match pressed {
            Some(pressed) => output::print_success(&format!("Pressed {pressed}")),
            None => anyhow::bail!(
                "No open Unity dialog has a button matching \"{label}\"{}",
                if dialogs.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; open dialogs: {}",
                        dialogs
                            .iter()
                            .map(|d| format!("\"{}\" [{}]", d.title, d.buttons.join(" | ")))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            ),
        }
        return Ok(());
    }

    if ctx.json {
        output::print_json(&output::success_json(serde_json::json!({
            "dialogs": dialogs.iter().map(dialog_json).collect::<Vec<_>>(),
        })));
        return Ok(());
    }
    if dialogs.is_empty() {
        output::print_success("No modal dialogs are open");
        return Ok(());
    }
    output::print_warn(&format!("{} modal dialog(s) open", dialogs.len()));
    for dialog in &dialogs {
        eprintln!("  \"{}\" [{}]", dialog.title, dialog.buttons.join(" | "));
    }
    eprintln!("  Answer with: ucp editor dialog --answer \"<button>\"");
    Ok(())
}

fn dialog_json(dialog: &discovery::DialogInfo) -> serde_json::Value {
    serde_json::json!({ "title": dialog.title, "buttons": dialog.buttons })
}

async fn open(ctx: &Context) -> anyhow::Result<()> {
    let project = resolve_project_path(ctx)?;
    let _ = crate::bridge_package::apply_update_policy(&project, ctx, true).await?;
    let previous_lock = discovery::read_lock_file(&project).ok();
    let outcome = editor_runtime::ensure_editor_running(&project, ctx).await?;

    let handshake = if outcome.already_running {
        super::probe_bridge(&project).await
    } else {
        None
    };
    let wait_outcome = if already_ready(outcome.already_running, handshake.as_ref()) {
        BridgeWaitOutcome {
            status: WaitStatus::Available,
            nudged_editor: false,
            handled_dialogs: Vec::new(),
        }
    } else {
        bridge_lifecycle::wait_for_bridge(
            &project,
            previous_lock.as_ref(),
            ctx.timeout,
            ctx.dialog_policy,
            if previous_lock.is_some() {
                WaitMode::RestartOptional
            } else {
                WaitMode::FirstAvailable
            },
        )
        .await?
    };

    if ctx.json {
        output::print_json(&output::success_json(serde_json::json!({
            "editor": outcome,
            "bridge": match wait_outcome.status {
                WaitStatus::Available => "available",
                WaitStatus::Restarted => "restarted",
                WaitStatus::Stable => "stable",
                WaitStatus::EditorNotRunning => "editor-not-running",
            }
        })));
        return Ok(());
    }

    if outcome.already_running {
        output::print_success("Unity editor already running");
    } else {
        output::print_success("Unity editor opened");
    }
    if let Some(pid) = outcome.pid {
        eprintln!("  PID: {pid}");
    }
    eprintln!("  Log: {}", outcome.log_path);
    for handled in wait_outcome.handled_dialogs {
        eprintln!("  Dialog: {handled}");
    }
    Ok(())
}

/// Whether `open` has nothing left to wait for. `RestartOptional` holds out 8 s for a bridge
/// restart, but opening an editor that is already up triggers none: a bridge that answers from a
/// main thread that is pumping and not compiling is as ready as it will get.
fn already_ready(already_running: bool, handshake: Option<&serde_json::Value>) -> bool {
    already_running && handshake.is_some_and(super::main_thread_responsive)
}

async fn close(ctx: &Context, force: bool, discard_changes: bool) -> anyhow::Result<()> {
    let project = resolve_project_path(ctx)?;
    if !discard_changes {
        match super::probe_bridge(&project).await {
            // The bridge answers but the editor's main thread is not ticking: a modal dialog or a
            // hung operation. No request will run, so do not wait on one; say so, or terminate.
            Some(info) if !super::main_thread_responsive(&info) && !super::editor_compiling(&info) => {
                let age = super::main_thread_tick_age_ms(&info)
                    .map(|ms| format!(" for {} s", ms / 1000))
                    .unwrap_or_default();
                if !force {
                    anyhow::bail!(
                        "Unity's main thread is not responding{age} (a modal dialog, or a hung operation), \
                         so the editor can neither save nor quit cleanly. Answer the dialog with \
                         `ucp editor dialog`, or run `ucp editor close --force` to terminate the process; \
                         unsaved changes are then lost."
                    );
                }
                output::print_warn(&format!(
                    "Unity's main thread is not responding{age}; skipping the dirty-scene check and terminating the process"
                ));
            }
            Some(info) if super::main_thread_responsive(&info) => {
                super::enforce_active_scene_guard_for_project(
                    &project,
                    super::ActiveSceneGuardPolicy::block_if_dirty("close the Unity editor"),
                )
                .await?;
            }
            _ => {
                // Right after tests, a compile, or play mode the bridge is mid-restart; give it a
                // bounded moment so the dirty-scene check can answer instead of failing.
                let _ = crate::bridge_lifecycle::wait_for_bridge(
                    &project,
                    crate::discovery::read_lock_file(&project).ok().as_ref(),
                    ctx.timeout.min(60),
                    ctx.dialog_policy,
                    crate::bridge_lifecycle::WaitMode::RestartOptional,
                )
                .await;
                super::enforce_active_scene_guard_for_project(
                    &project,
                    super::ActiveSceneGuardPolicy::block_if_dirty("close the Unity editor"),
                )
                .await?;
            }
        }
    }
    let outcome = editor_runtime::close_editor(&project, ctx, force).await?;

    if ctx.json {
        output::print_json(&output::success_json(serde_json::to_value(outcome)?));
        return Ok(());
    }

    if !outcome.was_running {
        output::print_info("Unity editor is not running for this project");
        return Ok(());
    }

    if !outcome.exited {
        output::print_warn("Unity editor shutdown requested, but the process is still closing");
    } else if outcome.forced {
        output::print_warn("Unity editor was force-terminated");
    } else {
        output::print_success("Unity editor closed");
    }
    Ok(())
}

async fn restart(ctx: &Context, force: bool, discard_changes: bool) -> anyhow::Result<()> {
    let project = resolve_project_path(ctx)?;
    if !discard_changes {
        match super::probe_bridge(&project).await {
            // The bridge answers but the editor's main thread is not ticking: a modal dialog or a
            // hung operation. No request will run, so do not wait on one; say so, or terminate.
            Some(info) if !super::main_thread_responsive(&info) && !super::editor_compiling(&info) => {
                let age = super::main_thread_tick_age_ms(&info)
                    .map(|ms| format!(" for {} s", ms / 1000))
                    .unwrap_or_default();
                if !force {
                    anyhow::bail!(
                        "Unity's main thread is not responding{age} (a modal dialog, or a hung operation), \
                         so the editor can neither save nor quit cleanly. Answer the dialog with \
                         `ucp editor dialog`, or run `ucp editor restart --force` to terminate the process; \
                         unsaved changes are then lost."
                    );
                }
                output::print_warn(&format!(
                    "Unity's main thread is not responding{age}; skipping the dirty-scene check and terminating the process"
                ));
            }
            Some(info) if super::main_thread_responsive(&info) => {
                super::enforce_active_scene_guard_for_project(
                    &project,
                    super::ActiveSceneGuardPolicy::block_if_dirty("restart the Unity editor"),
                )
                .await?;
            }
            _ => {
                // Right after tests, a compile, or play mode the bridge is mid-restart; give it a
                // bounded moment so the dirty-scene check can answer instead of failing.
                let _ = crate::bridge_lifecycle::wait_for_bridge(
                    &project,
                    crate::discovery::read_lock_file(&project).ok().as_ref(),
                    ctx.timeout.min(60),
                    ctx.dialog_policy,
                    crate::bridge_lifecycle::WaitMode::RestartOptional,
                )
                .await;
                super::enforce_active_scene_guard_for_project(
                    &project,
                    super::ActiveSceneGuardPolicy::block_if_dirty("restart the Unity editor"),
                )
                .await?;
            }
        }
    }
    let outcome = editor_runtime::close_editor(&project, ctx, force).await?;

    // close_editor gives up once its own budget is spent, so a slow shutdown comes back as
    // `exited: false` with the process still alive. Opening at that point finds the old editor
    // and reports "already running" -- the restart silently becomes a no-op. Wait it out first.
    if !outcome.exited {
        if let Some(pid) = outcome.pid {
            let grace = Duration::from_secs(ctx.timeout.max(30).min(120));
            if !editor_runtime::wait_for_process_exit(pid, grace).await {
                anyhow::bail!(
                    "Unity editor (pid {pid}) did not exit within {}s, so it was not restarted.                      It may be blocked by a modal dialog. Re-run with --force to terminate it.",
                    grace.as_secs()
                );
            }
        }
    }

    open(ctx).await
}

fn status(ctx: &Context) -> anyhow::Result<()> {
    let project = resolve_project_path(ctx)?;
    let status = editor_runtime::status(&project, ctx);

    if ctx.json {
        // Flat and without nulls: the session block repeated four fields, and the version
        // inventory belongs to `ucp doctor`.
        let mut payload = serde_json::json!({
            "running": status.running,
            "pid": status.pid,
            "launchedBy": status.launched_by,
            "executablePath": status.executable_path.clone().or(status.resolved_unity_path.clone()),
            "projectVersion": status.project_version,
            "requestedVersion": status.requested_version,
            "logPath": status.log_path,
            "startedAt": status.session.as_ref().map(|s| s.started_at.clone()),
            "resolutionWarning": status.resolution_warning,
            "resolutionError": status.resolution_error,
        });
        if let Some(obj) = payload.as_object_mut() {
            obj.retain(|_, v| !v.is_null());
        }
        output::print_json(&output::success_json(payload));
        return Ok(());
    }

    if status.running {
        let origin = match status.launched_by.as_deref() {
            Some("hub") => " (launched by Unity Hub)",
            Some("manual") => " (launched outside ucp)",
            Some(_) => " (launched by ucp)",
            None => "",
        };
        output::print_success(&format!("Unity editor is running{origin}"));
    } else {
        output::print_warn("Unity editor is not running");
    }
    if let Some(pid) = status.pid {
        eprintln!("  PID: {pid}");
    }
    if let Some(path) = status.executable_path.as_deref() {
        eprintln!("  Executable: {path}");
    } else if let Some(path) = status.resolved_unity_path.as_deref() {
        eprintln!("  Resolved Unity: {path}");
    }
    if let Some(version) = status.project_version.as_deref() {
        eprintln!("  Project Unity version: {version}");
    }
    if let Some(version) = status.requested_version.as_deref() {
        if status.project_version.as_deref() != Some(version) {
            eprintln!("  Requested Unity version: {version}");
        }
    }
    eprintln!("  Log: {}", status.log_path);
    if let Some(warning) = status.resolution_warning.as_deref() {
        eprintln!("  Warning: {warning}");
    }
    if let Some(error) = status.resolution_error.as_deref() {
        eprintln!("  Resolution: {error}");
    }
    Ok(())
}

fn logs(ctx: &Context, lines: usize) -> anyhow::Result<()> {
    let project = resolve_project_path(ctx)?;
    let Some(log_path) = editor_runtime::effective_editor_log_path(&project) else {
        anyhow::bail!(
            "No editor log found: ucp writes {} for editors it launches, and editors opened from the Hub or by hand write Unity's per-user Editor.log",
            crate::config::editor_log_path(&project).display()
        );
    };

    let content = fs::read_to_string(&log_path)?;
    let rendered = tail_lines(&content, lines);

    if ctx.json {
        output::print_json(&output::success_json(serde_json::json!({
            "path": log_path.display().to_string(),
            "content": rendered,
        })));
    } else {
        io::stdout().write_all(rendered.as_bytes())?;
        if !rendered.ends_with('\n') {
            io::stdout().write_all(b"\n")?;
        }
    }

    Ok(())
}

fn ps(ctx: &Context) -> anyhow::Result<()> {
    let editors = discovery::list_running_unity_editors();
    if ctx.json {
        output::print_json(&output::success_json(serde_json::json!({
            "editors": editors,
            "ucpProcesses": discovery::list_other_ucp_processes(),
        })));
        return Ok(());
    }

    if editors.is_empty() {
        output::print_info("No running Unity editor processes were found");
        return Ok(());
    }

    output::print_success(&format!("Found {} Unity editor process(es)", editors.len()));
    for editor in &editors {
        let origin = if editor.launched_by_hub() { "  (Unity Hub)" } else { "" };
        eprintln!("  PID {}  {}{origin}", editor.pid, editor.project_path.display());
        if let Some(path) = editor.executable_path.as_ref() {
            eprintln!("    Executable: {}", path.display());
        }
    }
    let strays = discovery::list_other_ucp_processes();
    if !strays.is_empty() {
        eprintln!();
        output::print_warn(&format!("{} other ucp process(es) running:", strays.len()));
        for stray in strays {
            eprintln!(
                "  PID {}  {}  ucp {}",
                stray.pid,
                format_age(stray.age_seconds),
                stray.command
            );
        }
        eprintln!("  A ucp that outlives its task keeps acting on the editor; stop it if nobody is waiting on it.");
    }
    Ok(())
}

fn format_age(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn tail_lines(content: &str, lines: usize) -> String {
    if lines == 0 {
        return String::new();
    }

    let collected = content.lines().rev().take(lines).collect::<Vec<_>>();
    collected.into_iter().rev().collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::already_ready;
    use serde_json::json;

    #[test]
    fn open_skips_the_wait_only_for_a_running_responsive_editor() {
        let idle = json!({ "mainThreadTickAgeMs": 40, "compiling": false });
        assert!(already_ready(true, Some(&idle)));
        assert!(!already_ready(false, Some(&idle)), "a fresh launch must wait");
    }

    #[test]
    fn open_still_waits_for_a_busy_or_silent_editor() {
        let compiling = json!({ "mainThreadTickAgeMs": 40, "compiling": true });
        let stalled = json!({ "mainThreadTickAgeMs": 60_000, "compiling": false });
        let never_ticked = json!({ "mainThreadTickAgeMs": -1, "compiling": false });
        assert!(!already_ready(true, Some(&compiling)));
        assert!(!already_ready(true, Some(&stalled)));
        assert!(!already_ready(true, Some(&never_ticked)));
        assert!(!already_ready(true, None));
    }
}
