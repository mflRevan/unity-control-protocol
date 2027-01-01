use crate::client::BridgeClient;
use crate::commands;
use crate::config;
use crate::discovery;
use crate::output;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The editor this invocation attached to or launched. One `ucp` process works with one
/// editor: once it has one, a later reconnect that finds the editor gone is a failure to
/// report, never a reason to launch another. A hung `logs --follow` reconnecting forever used
/// to relaunch the editor after every crash, hours after the human had stopped looking.
static ATTACHED_PID: OnceLock<u32> = OnceLock::new();

pub fn note_attached(pid: u32) {
    let _ = ATTACHED_PID.set(pid);
}

pub fn attached_pid() -> Option<u32> {
    ATTACHED_PID.get().copied()
}

/// An editor ucp launched that disappears again within this window is treated as crashed
/// on startup; automatic launches stop until a human runs `ucp open`.
const YOUNG_EDITOR_SECS: i64 = 120;

#[derive(Debug, Clone)]
struct UnityLaunchTarget {
    path: PathBuf,
    requested_version: Option<String>,
    warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorSession {
    pub pid: u32,
    pub project_path: String,
    pub executable_path: Option<String>,
    pub log_path: String,
    pub started_at: String,
    /// "ucp" for editors this CLI launched, "hub" or "manual" for ones it adopted.
    #[serde(default = "default_launched_by")]
    pub launched_by: String,
}

fn default_launched_by() -> String {
    "ucp".to_string()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorStartOutcome {
    pub started: bool,
    pub already_running: bool,
    pub pid: Option<u32>,
    pub executable_path: Option<String>,
    pub log_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorCloseOutcome {
    pub was_running: bool,
    pub pid: Option<u32>,
    pub graceful: bool,
    pub forced: bool,
    pub via_bridge: bool,
    pub exited: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub executable_path: Option<String>,
    pub resolved_unity_path: Option<String>,
    pub resolution_error: Option<String>,
    pub project_version: Option<String>,
    pub requested_version: Option<String>,
    pub installed_versions: Vec<String>,
    pub resolution_warning: Option<String>,
    pub log_path: String,
    pub session: Option<EditorSession>,
    /// "ucp", "hub", or "manual" for a running editor: from the session when ucp launched or
    /// adopted it, otherwise from the process command line, so an editor that only ever saw
    /// fast-path commands still reports where it came from.
    pub launched_by: Option<String>,
}

pub async fn ensure_editor_running(
    project: &Path,
    ctx: &commands::Context,
) -> anyhow::Result<EditorStartOutcome> {
    if let Some(mut pid) = discovery::unity_editor_pid_for_project(project) {
        let wait_deadline = Instant::now() + Duration::from_secs(ctx.timeout.max(15).min(120));

        loop {
            if !discovery::is_process_running(pid) {
                // Keep the session file: it is the evidence `start_editor` uses to tell a
                // crash loop from a normal first launch.
                break;
            }

            if bridge_is_available(project).await {
                let outcome = already_running_outcome(project, pid);
                note_attached(pid);
                persist_session(project, &outcome)?;
                return Ok(outcome);
            }

            // A running editor without a bridge is very often one parked on a startup prompt
            // ("Enter Safe Mode?", "Packages with Errors", ...). Answer it per the dialog policy
            // here, in the loop that actually waits on such editors; previously this only
            // happened in `wait_for_bridge`, which this function never reached in that case.
            if let Ok(handled) = discovery::handle_unity_startup_dialogs(project, ctx.dialog_policy)
            {
                for dialog in handled {
                    if !ctx.json {
                        output::print_info(&format!("Answered Unity dialog: {dialog}"));
                    }
                }
            }

            if Instant::now() >= wait_deadline {
                // Before blaming a slow shutdown, check the far more common cause: the editor is
                // in Safe Mode (or otherwise failed to load packages), so the bridge assembly
                // never loaded and never will for this session.
                let diagnosis = crate::editor_diagnosis::diagnose(project);
                if !diagnosis.is_empty() {
                    let mut message = format!(
                        "Unity editor process {pid} for {} is running but its bridge is not loaded.",
                        project.display()
                    );
                    for line in diagnosis.explain() {
                        message.push_str(
                            "
  ",
                        );
                        message.push_str(&line);
                    }
                    for detail in diagnosis.details() {
                        message.push_str(
                            "
    ",
                        );
                        message.push_str(&detail);
                    }
                    anyhow::bail!(message);
                }

                anyhow::bail!(
                    "Unity editor process {pid} for {} is still running without a live bridge. It is likely still closing or stuck. Wait a moment and retry, or run `ucp editor close --force`.",
                    project.display()
                );
            }

            tokio::time::sleep(Duration::from_secs(1)).await;

            if let Some(current_pid) = discovery::unity_editor_pid_for_project(project) {
                pid = current_pid;
            } else {
                break;
            }
        }
    }

    if let Some(previous) = attached_pid() {
        anyhow::bail!(
            "Unity editor (pid {previous}) exited while this command was running. It is not relaunched automatically: \
             check `ucp editor logs` for the reason, then run `ucp open`."
        );
    }

    start_editor(project, ctx).await
}

pub async fn start_editor(
    project: &Path,
    ctx: &commands::Context,
) -> anyhow::Result<EditorStartOutcome> {
    let launch_target = resolve_unity_launch_target(project, ctx)?;
    let unity_path = launch_target.path.clone();
    let log_path = config::editor_log_path(project);
    ensure_log_dir(project)?;

    if let Some(warning) = launch_target.warning.as_deref() {
        if !ctx.json {
            output::print_warn(warning);
        }
    }

    // Final guard against launching a second editor on a project that already has one.
    // `ensure_editor_running` checks earlier, but a close/open race (or two concurrent
    // `ucp open` calls) can leave a window where the existing process reappears between
    // that check and this spawn. A second Unity instance on the same project locks
    // Library/ScriptAssemblies and silently blocks recompilation, so re-scan here and
    // adopt the existing instance instead of starting a rival one.
    if let Some(existing_pid) = discovery::unity_editor_pid_for_project(project) {
        if !ctx.json {
            output::print_warn(&format!(
                "Unity editor (PID {existing_pid}) is already running for this project; adopting it instead of launching a second instance."
            ));
        }
        let outcome = already_running_outcome(project, existing_pid);
        note_attached(existing_pid);
        persist_session(project, &outcome)?;
        return Ok(outcome);
    }

    // Unity itself refuses a second editor on a held project, with a modal or a hand-off to
    // the Hub; either way the launch below would not produce the editor the caller expects.
    if discovery::project_is_held_by_unity(project) {
        anyhow::bail!(
            "The project is open in a Unity editor that ucp could not identify (Temp/UnityLockfile is held). \
             Close that editor, or open the project from a terminal with `ucp open` next time so ucp can attach to it."
        );
    }

    if ctx.launch_intent == commands::LaunchIntent::Auto {
        if let Ok(Some(session)) = read_session(project) {
            let age = chrono::DateTime::parse_from_rfc3339(&session.started_at)
                .map(|started| (Utc::now() - started.with_timezone(&Utc)).num_seconds())
                .unwrap_or(i64::MAX);
            if session.launched_by == "ucp" && (0..YOUNG_EDITOR_SECS).contains(&age) {
                anyhow::bail!(
                    "The Unity editor ucp launched {age}s ago (pid {}) is no longer running. Not relaunching it automatically, \
                     since an editor that dies that quickly usually dies again: check `ucp editor logs`, then run `ucp open` to try deliberately.",
                    session.pid
                );
            }
        }
    }

    rotate_editor_log(&log_path);

    if !ctx.json {
        output::print_info(&format!(
            "Launching Unity editor with {}...",
            unity_path.display()
        ));
    }

    let editor_args = [
        std::ffi::OsString::from("-projectPath"),
        project.as_os_str().to_os_string(),
        std::ffi::OsString::from("-logFile"),
        log_path.as_os_str().to_os_string(),
    ];
    let launched_pid = launch_detached(&unity_path, &editor_args).map_err(|error| {
        anyhow::anyhow!(
            "Failed to launch Unity editor {}: {error}",
            unity_path.display()
        )
    })?;

    let mut pid = Some(launched_pid);
    let wait_deadline = Instant::now() + Duration::from_secs(ctx.timeout.max(15).min(45));
    while Instant::now() < wait_deadline {
        if let Some(actual_pid) = discovery::unity_editor_pid_for_project(project) {
            pid = Some(actual_pid);
            break;
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    let outcome = EditorStartOutcome {
        started: true,
        already_running: false,
        pid,
        executable_path: Some(unity_path.display().to_string()),
        log_path: log_path.display().to_string(),
    };

    if let Some(pid) = pid {
        note_attached(pid);
    }
    persist_session(project, &outcome)?;
    Ok(outcome)
}

/// Keep one previous log. A long session's `editor.log` runs into gigabytes, and the log from
/// the editor that just crashed is exactly what the next launch must not overwrite.
fn rotate_editor_log(log_path: &Path) {
    let Ok(metadata) = fs::metadata(log_path) else {
        return;
    };
    if metadata.len() == 0 {
        return;
    }
    let previous = log_path.with_file_name("editor.prev.log");
    let _ = fs::remove_file(&previous);
    let _ = fs::rename(log_path, &previous);
}

/// Where the editor for this project is writing its log: the `-logFile` ucp gave it, the one
/// its own command line names, or Unity's per-user log for Hub and manual launches.
pub fn effective_editor_log_path(project: &Path) -> Option<PathBuf> {
    let own = config::editor_log_path(project);
    let process = discovery::unity_editor_pid_for_project(project).and_then(|pid| {
        discovery::list_running_unity_editors()
            .into_iter()
            .find(|process| process.pid == pid)
    });
    match process {
        // An editor started without `-logFile` (by hand, by the Hub, by a file association)
        // writes Unity's per-user Editor.log; the project log next to it is a stale leftover
        // from an earlier ucp launch and must not shadow the live one.
        Some(process) => process
            .log_file()
            .filter(|path| path.is_file())
            .or_else(|| config::global_editor_log_path().filter(|path| path.is_file()))
            .or_else(|| own.is_file().then_some(own.clone())),
        None => own.is_file().then_some(own),
    }
}

/// Nulling the child's stdio is not enough on Windows: `CreateProcess` is called with handle
/// inheritance on, so every inheritable handle in this process (the pipe a shell gave us as
/// stdout, for one) is duplicated into the editor as well. The editor then holds that pipe open
/// for hours after ucp exits, and `ucp open | grep ...` or a script line like `ucp scene list |
/// head` never sees end-of-file. Clearing the inherit flag on our own standard handles keeps
/// them usable here while leaving the editor with nothing but the NUL handles it was given.
/// Starts `program` so that it is not a descendant of this process: ucp re-executes itself with
/// the hidden `__spawn-detached` subcommand, that short-lived process spawns the editor and exits,
/// and the editor is left with a parent that no longer exists. Harnesses that time a command out
/// kill its whole process tree (`Process.Kill(true)`, `taskkill /T`, a Bash tool's timeout), and
/// with the editor as ucp's direct child that killed Unity mid-import.
fn launch_detached(program: &Path, args: &[std::ffi::OsString]) -> anyhow::Result<u32> {
    let me = std::env::current_exe()?;
    let mut command = Command::new(me);
    command
        .arg("__spawn-detached")
        .arg(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
        // Our own stdin/stdout/stderr must not be inheritable either: the intermediary would
        // carry a copy of them (a `ucp open | tail` pipe, for one) into the editor, which then
        // holds the pipe open for its whole life and the pipeline never sees end-of-file.
        stop_inheriting_std_handles();
    }
    let output = command.output()?;
    if !output.status.success() {
        anyhow::bail!(
            "{}",
            String::from_utf8_lossy(&output.stderr).trim().to_string()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .trim()
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("launcher returned no pid (got {stdout:?})"))
}

/// The `__spawn-detached` subcommand: spawn `program` detached, print its pid, exit.
pub fn spawn_detached_child(program: &str, args: &[String]) -> anyhow::Result<()> {
    let mut command = Command::new(program);
    command
        .args(args)
        // The editor must not inherit our standard handles: Unity 6000.6 prints its compiler
        // pre-warm lines to stdout before -logFile takes over, which would land inside the
        // JSON a caller is parsing, and an inherited stdin can keep a pipe open forever.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        stop_inheriting_std_handles();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own session and process group: a group-wide signal to ucp's shell never reaches it.
        command.process_group(0);
    }

    let child = command
        .spawn()
        .map_err(|error| anyhow::anyhow!("Failed to start {program}: {error}"))?;
    println!("{}", child.id());
    Ok(())
}

#[cfg(windows)]
fn stop_inheriting_std_handles() {
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    let handles = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    for handle in handles {
        if !handle.is_null() {
            // Failure only means the handle was already non-inheritable or invalid; nothing to do.
            unsafe {
                SetHandleInformation(handle.cast(), HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

pub async fn close_editor(
    project: &Path,
    ctx: &commands::Context,
    force: bool,
) -> anyhow::Result<EditorCloseOutcome> {
    let pid = discovery::unity_editor_pid_for_project(project);
    let Some(pid) = pid else {
        clear_session(project)?;
        return Ok(EditorCloseOutcome {
            was_running: false,
            pid: None,
            graceful: false,
            forced: false,
            via_bridge: false,
            exited: true,
        });
    };

    let mut via_bridge = false;
    let mut graceful = false;

    // Right after a compile, a test run, or play mode the bridge is mid-restart; give it a
    // bounded moment to come back so the quit can be the clean in-editor one. A bridge that
    // answers with a stalled main thread (modal dialog, hung operation) gets no such wait and no
    // quit request: neither would ever run, and the terminate below is the recovery path.
    let probe = commands::probe_bridge(project).await;
    if probe.as_ref().is_none_or(|info| commands::editor_compiling(info)) {
        let _ = crate::bridge_lifecycle::wait_for_bridge(
            project,
            discovery::read_lock_file(project).ok().as_ref(),
            ctx.timeout.min(60),
            ctx.dialog_policy,
            crate::bridge_lifecycle::WaitMode::RestartOptional,
        )
        .await;
    }
    if let Ok(lock) = discovery::read_lock_file(project) {
        if let Ok(mut client) = BridgeClient::connect(&lock).await {
            let responsive = client
                .handshake()
                .await
                .map(|info| commands::main_thread_responsive(&info))
                .unwrap_or(false);
            if responsive
                && client
                    .call("editor/quit", serde_json::json!({}))
                    .await
                    .is_ok()
            {
                via_bridge = true;
                graceful = true;
            }
            client.close().await;
        }
    }

    // Deliberately NO OS window-close (WM_CLOSE) fallback here. On a dirty scene a window-close
    // makes Unity raise its native save-on-quit dialog, which blocks the editor's main thread —
    // and the bridge — with no one present to dismiss it. That is the exact modal hang we must
    // never cause, and it is what an agent hit when trying to recover a wedged editor. If the
    // bridge could not perform a clean in-editor quit (editor/quit -> EditorApplication.Exit),
    // we escalate straight to a force-kill below instead of risking that dialog.

    if graceful {
        let wait_deadline = Instant::now() + Duration::from_secs(ctx.timeout.max(10).min(30));
        while Instant::now() < wait_deadline {
            if !discovery::is_process_running(pid) {
                clear_session(project)?;
                return Ok(EditorCloseOutcome {
                    was_running: true,
                    pid: Some(pid),
                    graceful,
                    forced: false,
                    via_bridge,
                    exited: true,
                });
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    let forced = if force || !graceful {
        discovery::terminate_process(pid).unwrap_or(false)
    } else {
        false
    };

    if forced {
        let forced_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < forced_deadline {
            if !discovery::is_process_running(pid) {
                clear_session(project)?;
                return Ok(EditorCloseOutcome {
                    was_running: true,
                    pid: Some(pid),
                    graceful,
                    forced: true,
                    via_bridge,
                    exited: true,
                });
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    Ok(EditorCloseOutcome {
        was_running: true,
        pid: Some(pid),
        graceful,
        forced,
        via_bridge,
        exited: false,
    })
}

/// Wait for `pid` to leave the process table, polling until `timeout` elapses.
///
/// `close_editor` returns as soon as its own budget is spent, which on a large project can be
/// before Unity has finished writing its caches. Callers that immediately re-open the editor need
/// to know the old process is really gone, otherwise they observe it and skip their own work.
pub async fn wait_for_process_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !discovery::is_process_running(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    !discovery::is_process_running(pid)
}

pub fn status(project: &Path, ctx: &commands::Context) -> EditorStatus {
    let process = discovery::unity_editor_pid_for_project(project).and_then(|pid| {
        discovery::list_running_unity_editors()
            .into_iter()
            .find(|process| process.pid == pid)
    });

    let roots = unity_install_roots();
    let installed_versions = installed_unity_versions(&roots);

    let (resolved_unity_path, resolution_error, requested_version, resolution_warning) =
        match resolve_unity_launch_target(project, ctx) {
            Ok(target) => (
                Some(target.path.display().to_string()),
                None,
                target.requested_version,
                target.warning,
            ),
            Err(error) => (
                None,
                Some(format!("{error:#}")),
                resolve_requested_unity_version(project, ctx),
                None,
            ),
        };

    EditorStatus {
        running: process.is_some(),
        pid: process.as_ref().map(|process| process.pid),
        executable_path: process
            .as_ref()
            .and_then(|process| process.executable_path.as_ref())
            .map(|path| path.display().to_string()),
        resolved_unity_path,
        resolution_error,
        project_version: resolve_project_unity_version(project),
        requested_version,
        installed_versions,
        resolution_warning,
        log_path: effective_editor_log_path(project)
            .unwrap_or_else(|| config::editor_log_path(project))
            .display()
            .to_string(),
        launched_by: process.as_ref().map(|process| {
            match read_session(project).ok().flatten() {
                Some(session) if session.pid == process.pid => session.launched_by,
                _ if process.launched_by_hub() => "hub".to_string(),
                _ => "manual".to_string(),
            }
        }),
        session: read_session(project).ok().flatten(),
    }
}

fn resolve_unity_launch_target(
    project: &Path,
    ctx: &commands::Context,
) -> anyhow::Result<UnityLaunchTarget> {
    let project_version = resolve_project_unity_version(project);
    let requested_version = ctx.force_unity_version.clone().or(project_version.clone());
    let warning = forced_version_warning(
        project_version.as_deref(),
        ctx.force_unity_version.as_deref(),
    );
    let roots = unity_install_roots();
    let installed_versions = installed_unity_versions(&roots);

    if let Some(path) = ctx.unity.as_ref() {
        let candidate = PathBuf::from(path);
        if candidate.is_file() {
            return Ok(UnityLaunchTarget {
                path: candidate,
                requested_version,
                warning,
            });
        }

        anyhow::bail!(
            "Configured Unity executable was not found at {}",
            candidate.display()
        );
    }

    if let Some(version) = requested_version.as_deref() {
        let candidates = unity_candidate_paths(version, &roots);
        if let Some(path) = candidates.iter().find(|path| path.is_file()) {
            return Ok(UnityLaunchTarget {
                path: path.clone(),
                requested_version,
                warning,
            });
        }

        let installed_display = format_installed_versions(&installed_versions);
        if ctx.force_unity_version.is_some() {
            anyhow::bail!(
                "Forced Unity editor version {version} is not installed. Project expects {}. Installed versions: {}. Forcing a different editor version can upgrade project metadata or assets; create a backup or commit your work first.",
                project_version.as_deref().unwrap_or("unknown"),
                installed_display,
            );
        }

        anyhow::bail!(
            "Project expects Unity {version}, but that editor is not installed. Installed versions: {}. Use --force-unity-version <version> to override. Opening a project with a different Unity editor can upgrade project metadata or assets; create a backup or commit your work first.",
            installed_display,
        );
    }

    let candidates = unity_path_fallbacks();
    if let Some(path) = candidates.iter().find(|path| path.is_file()) {
        return Ok(UnityLaunchTarget {
            path: path.clone(),
            requested_version,
            warning,
        });
    }

    let checked = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let installed_display = format_installed_versions(&installed_versions);

    anyhow::bail!(
        "Unable to locate a Unity editor executable for this project. Checked: {}. Installed versions: {}. Set --unity or --force-unity-version to override.",
        checked,
        installed_display,
    );
}

fn resolve_requested_unity_version(project: &Path, ctx: &commands::Context) -> Option<String> {
    ctx.force_unity_version
        .clone()
        .or_else(|| resolve_project_unity_version(project))
}

fn resolve_project_unity_version(project: &Path) -> Option<String> {
    read_project_version(project)
        .ok()
        .flatten()
        .or_else(|| read_hub_project_version(project))
}

pub fn read_project_version(project: &Path) -> anyhow::Result<Option<String>> {
    let path = project.join("ProjectSettings").join("ProjectVersion.txt");
    if !path.is_file() {
        return Ok(None);
    }

    let content = fs::read_to_string(path)?;
    Ok(content.lines().find_map(|line| {
        line.strip_prefix("m_EditorVersion:")
            .map(|value| value.trim().to_string())
    }))
}

fn unity_candidate_paths(version: &str, roots: &[PathBuf]) -> Vec<PathBuf> {
    dedupe_paths(
        roots
            .iter()
            .map(|root| {
                root.join(version)
                    .join("Editor")
                    .join(unity_executable_name())
            })
            .collect(),
    )
}

fn unity_path_fallbacks() -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if cfg!(windows) {
        if let Ok(output) = Command::new("where").arg("Unity.exe").output() {
            if output.status.success() {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    let candidate = PathBuf::from(line.trim());
                    if !line.trim().is_empty() {
                        candidates.push(candidate);
                    }
                }
            }
        }
    }

    candidates.push(PathBuf::from(unity_executable_name()));
    dedupe_paths(candidates)
}

fn unity_install_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();

    #[cfg(windows)]
    {
        if let Some(app_data) = std::env::var_os("APPDATA") {
            let hub_dir = PathBuf::from(app_data).join("UnityHub");

            if let Some(path) = read_hub_path_string(&hub_dir.join("secondaryInstallPath.json")) {
                roots.push(path);
            }
        }

        for root in [
            std::env::var_os("ProgramFiles"),
            std::env::var_os("ProgramFiles(x86)"),
        ] {
            let Some(root) = root else {
                continue;
            };
            let root = PathBuf::from(root);
            roots.push(root.join("Unity").join("Hub").join("Editor"));
            roots.push(root.join("Unity Hub").join("Editor"));
            roots.push(root.join("Unity"));
        }
    }

    #[cfg(unix)]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            roots.push(home.join("Unity").join("Hub").join("Editor"));
            roots.push(
                home.join(".local")
                    .join("share")
                    .join("Unity")
                    .join("Hub")
                    .join("Editor"),
            );
            roots.push(home.join(".unityhub").join("Editor"));
        }
        roots.push(PathBuf::from("/opt/Unity").join("Hub").join("Editor"));
        roots.push(PathBuf::from("/usr/local/Unity").join("Hub").join("Editor"));

        if let Ok(config_dir) = std::env::var("XDG_CONFIG_HOME") {
            let hub_dir = PathBuf::from(config_dir).join("unityhub");
            if let Some(path) = read_hub_path_string(&hub_dir.join("secondaryInstallPath.json")) {
                roots.push(path);
            }
        } else if let Some(home) = std::env::var_os("HOME") {
            let hub_dir = PathBuf::from(home).join(".config").join("unityhub");
            if let Some(path) = read_hub_path_string(&hub_dir.join("secondaryInstallPath.json")) {
                roots.push(path);
            }
        }
    }

    dedupe_paths(roots)
}

fn read_hub_path_string(path: &Path) -> Option<PathBuf> {
    let content = fs::read_to_string(path).ok()?;
    let value: String = serde_json::from_str(&content).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    Some(PathBuf::from(trimmed))
}

fn hub_projects_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let app_data = std::env::var_os("APPDATA")?;
        Some(
            PathBuf::from(app_data)
                .join("UnityHub")
                .join("projects-v1.json"),
        )
    }

    #[cfg(unix)]
    {
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(config_dir.join("unityhub").join("projects-v1.json"))
    }
}

fn read_hub_project_version(project: &Path) -> Option<String> {
    let path = hub_projects_path()?;
    let content = fs::read_to_string(path).ok()?;
    let json_start = content.find('{')?;
    let value: serde_json::Value = serde_json::from_str(&content[json_start..]).ok()?;
    let project_key = project.display().to_string();

    // Try exact match first, then with normalized separators
    let data = value.get("data")?;
    if let Some(version) = data
        .get(&project_key)
        .and_then(|entry| entry.get("version"))
        .and_then(|v| v.as_str())
    {
        return Some(version.to_owned());
    }

    #[cfg(windows)]
    {
        let alt_key = project_key.replace('/', "\\");
        data.get(&alt_key)
            .and_then(|entry| entry.get("version"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
    }

    #[cfg(unix)]
    {
        None
    }
}

fn installed_unity_versions(roots: &[PathBuf]) -> Vec<String> {
    let mut versions = Vec::new();

    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };

            if path.join("Editor").join(unity_executable_name()).is_file()
                && !versions.iter().any(|existing| existing == name)
            {
                versions.push(name.to_string());
            }
        }
    }

    versions.sort();
    versions
}

fn format_installed_versions(versions: &[String]) -> String {
    if versions.is_empty() {
        "none detected".to_string()
    } else {
        versions.join(", ")
    }
}

fn forced_version_warning(
    project_version: Option<&str>,
    forced_version: Option<&str>,
) -> Option<String> {
    let forced_version = forced_version?;
    let project_version = project_version?;
    if forced_version == project_version {
        return None;
    }

    Some(format!(
        "Project is configured for Unity {project_version}, but UCP will launch Unity {forced_version} because --force-unity-version was set. This can upgrade project metadata or assets; create a backup or commit your work first."
    ))
}

fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::new();
    for path in paths {
        if unique.iter().any(|existing: &PathBuf| existing == &path) {
            continue;
        }
        unique.push(path);
    }
    unique
}

fn unity_executable_name() -> &'static str {
    #[cfg(windows)]
    {
        "Unity.exe"
    }

    #[cfg(not(windows))]
    {
        "Unity"
    }
}

fn ensure_log_dir(project: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(config::editor_logs_dir(project))?;
    Ok(())
}

fn already_running_outcome(project: &Path, pid: u32) -> EditorStartOutcome {
    let process = discovery::list_running_unity_editors()
        .into_iter()
        .find(|process| process.pid == pid);

    EditorStartOutcome {
        started: false,
        already_running: true,
        pid: Some(pid),
        executable_path: process
            .and_then(|process| process.executable_path)
            .map(|path| path.display().to_string()),
        log_path: config::editor_log_path(project).display().to_string(),
    }
}

async fn bridge_is_available(project: &Path) -> bool {
    let Ok(lock) = discovery::read_lock_file(project) else {
        return false;
    };

    let Ok(mut client) = BridgeClient::connect(&lock).await else {
        return false;
    };

    let ready = client.handshake().await.is_ok();
    client.close().await;
    ready
}

fn persist_session(project: &Path, outcome: &EditorStartOutcome) -> anyhow::Result<()> {
    let Some(pid) = outcome.pid else {
        return Ok(());
    };

    fs::create_dir_all(config::ucp_dir(project))?;
    let launched_by = if outcome.started {
        "ucp".to_string()
    } else {
        let hub = discovery::list_running_unity_editors()
            .into_iter()
            .find(|process| process.pid == pid)
            .is_some_and(|process| process.launched_by_hub());
        if hub { "hub".to_string() } else { "manual".to_string() }
    };
    // An adopted editor keeps its original record; only a launch starts a new session.
    if !outcome.started {
        if let Ok(Some(existing)) = read_session(project) {
            if existing.pid == pid {
                return Ok(());
            }
        }
    }
    let session = EditorSession {
        pid,
        project_path: project.display().to_string(),
        executable_path: outcome.executable_path.clone(),
        log_path: outcome.log_path.clone(),
        started_at: Utc::now().to_rfc3339(),
        launched_by,
    };
    fs::write(
        config::editor_session_path(project),
        format!("{}\n", serde_json::to_string_pretty(&session)?),
    )?;
    Ok(())
}

fn read_session(project: &Path) -> anyhow::Result<Option<EditorSession>> {
    let path = config::editor_session_path(project);
    if !path.is_file() {
        return Ok(None);
    }

    let content = fs::read_to_string(path)?;
    Ok(Some(serde_json::from_str(&content)?))
}

fn clear_session(project: &Path) -> anyhow::Result<()> {
    let path = config::editor_session_path(project);
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        forced_version_warning, installed_unity_versions, read_hub_path_string,
        unity_executable_name,
    };
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn reads_hub_path_json_string() {
        let temp_root =
            std::env::temp_dir().join(format!("ucp-hub-path-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_root);
        fs::create_dir_all(&temp_root).unwrap();
        let path = temp_root.join("secondaryInstallPath.json");
        fs::write(&path, "\"D:\\\\Unity\\\\Installs\"").unwrap();

        assert_eq!(
            read_hub_path_string(&path),
            Some(PathBuf::from("D:\\Unity\\Installs"))
        );

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn discovers_installed_versions_from_roots() {
        let temp_root = std::env::temp_dir().join(format!(
            "ucp-installed-versions-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_root);
        let root = temp_root.join("Installs");
        fs::create_dir_all(root.join("6000.3.1f1").join("Editor")).unwrap();
        fs::create_dir_all(root.join("2023.1.7f1").join("Editor")).unwrap();
        fs::write(
            root.join("6000.3.1f1")
                .join("Editor")
                .join(unity_executable_name()),
            b"",
        )
        .unwrap();
        fs::write(
            root.join("2023.1.7f1")
                .join("Editor")
                .join(unity_executable_name()),
            b"",
        )
        .unwrap();

        let versions = installed_unity_versions(&[root]);
        assert_eq!(versions, vec!["2023.1.7f1", "6000.3.1f1"]);

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn warns_on_forced_version_mismatch() {
        let warning = forced_version_warning(Some("6000.3.1f1"), Some("2023.1.7f1"))
            .expect("warning expected");

        assert!(warning.contains("6000.3.1f1"));
        assert!(warning.contains("2023.1.7f1"));
        assert!(warning.contains("backup"));
    }
}
