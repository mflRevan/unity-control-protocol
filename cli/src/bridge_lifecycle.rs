use std::path::Path;
use std::time::{Duration, Instant};

use crate::client::BridgeClient;
use crate::config::LockFile;
use crate::config::StartupDialogPolicy;
use crate::discovery;
use crate::output;
use serde::Deserialize;

/// How often the wait loops look at the bridge. A look is a lock-file read plus a loopback
/// handshake, so it can be frequent; the caller otherwise sits out the rest of the interval after
/// the editor is already back.
const BRIDGE_POLL: Duration = Duration::from_millis(250);
const SETTLE_POLL: Duration = Duration::from_millis(100);
/// How often the wait loops scan the machine's process list (editor liveness, startup dialogs).
/// Unlike a bridge look this reads every process's command line, so it keeps the old cadence.
const BRIDGE_PROCESS_SCAN: Duration = Duration::from_secs(2);
const SETTLE_PROCESS_SCAN: Duration = Duration::from_millis(500);
/// How long a bridge that reports its own compile state must answer "responsive, not compiling"
/// before a restart-optional wait concludes that no reload is coming. Such a bridge (0.6.3+)
/// flags a requested compile from the moment of the request until Unity picks it up, so once it
/// says "not compiling" from a pumping main thread there is nothing left to wait out. Bridges
/// without that flag keep the long window below.
const QUICK_STABLE_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitMode {
    FirstAvailable,
    RestartOptional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitStatus {
    Available,
    Restarted,
    Stable,
    EditorNotRunning,
}

#[derive(Debug, Clone)]
pub struct BridgeWaitOutcome {
    pub status: WaitStatus,
    pub nudged_editor: bool,
    pub handled_dialogs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSettleStatus {
    Settled,
    BridgeRestarted,
    EditorNotRunning,
}

#[derive(Debug, Clone)]
pub struct EditorSettleOutcome {
    pub status: EditorSettleStatus,
}

#[derive(Debug, Deserialize)]
struct EditorStatusResponse {
    compiling: bool,
    updating: bool,
}

pub async fn wait_for_bridge(
    project: &Path,
    previous_lock: Option<&LockFile>,
    timeout_secs: u64,
    dialog_policy: StartupDialogPolicy,
    mode: WaitMode,
) -> anyhow::Result<BridgeWaitOutcome> {
    if !discovery::is_unity_editor_running_for_project(project) {
        return Ok(BridgeWaitOutcome {
            status: WaitStatus::EditorNotRunning,
            nudged_editor: false,
            handled_dialogs: Vec::new(),
        });
    }

    let max_wait = timeout_secs.max(5);
    let stable_after = Duration::from_secs(8);
    let start = Instant::now();
    let previous_token = previous_lock.map(|lock| lock.token.as_str());
    let mut bridge_went_down = false;
    let mut nudged_editor = discovery::focus_unity_editor(project).unwrap_or(false);
    let mut last_nudge = start;
    let mut last_process_scan = start;
    let mut handled_dialogs = Vec::new();
    // When the same bridge instance first answered from a responsive, non-compiling main thread.
    let mut stable_since: Option<Instant> = None;

    tokio::time::sleep(BRIDGE_POLL).await;

    loop {
        if start.elapsed().as_secs() > max_wait {
            maybe_report_editor_log_failure(project);
            let expectation = match mode {
                WaitMode::FirstAvailable => "Bridge did not become available",
                WaitMode::RestartOptional => "Bridge did not stabilize",
            };
            // A dialog the policy did not answer is the usual reason; name it so a caller (or a
            // harness) can stop retrying instead of relaunching the editor into the same prompt.
            let blocking = discovery::list_unity_dialogs(project);
            if let Some(dialog) = blocking.first() {
                crate::editor_state::note_modal(&dialog.title, &dialog.buttons);
                anyhow::bail!(
                    "{expectation} after waiting {max_wait}s: Unity is blocked by the dialog \"{}\" [{}].                      Answer it with `ucp editor dialog --answer \"<button>\"` (or in the editor).",
                    dialog.title,
                    dialog.buttons.join(" | ")
                );
            }
            anyhow::bail!("{expectation} after waiting {max_wait}s");
        }

        match discovery::read_lock_file(project) {
            Ok(lock) => match BridgeClient::connect(&lock).await {
                Ok(mut client) => {
                    let handshake = client.handshake().await;
                    client.close().await;
                    // The socket answers from a background thread; "available" has to mean the
                    // main thread is pumping too, or `ucp open` returns into a first import.
                    let responsive = handshake
                        .as_ref()
                        .map(crate::commands::main_thread_responsive)
                        .unwrap_or(false);
                    if handshake.is_ok() && !responsive {
                        // Keep polling; the editor is importing or compiling behind a live bridge.
                        stable_since = None;
                    } else if let Ok(handshake) = &handshake {
                        let token_changed = previous_token
                            .map(|token| lock.token != token)
                            .unwrap_or(true);

                        let status = match mode {
                            WaitMode::FirstAvailable => Some(WaitStatus::Available),
                            WaitMode::RestartOptional => {
                                if token_changed || bridge_went_down {
                                    Some(WaitStatus::Restarted)
                                } else {
                                    let since = *stable_since.get_or_insert_with(Instant::now);
                                    let needed = if handshake.get("compiling").is_some() {
                                        QUICK_STABLE_AFTER
                                    } else {
                                        stable_after
                                    };
                                    if since.elapsed() >= needed {
                                        Some(WaitStatus::Stable)
                                    } else {
                                        None
                                    }
                                }
                            }
                        };

                        if let Some(status) = status {
                            return Ok(BridgeWaitOutcome {
                                status,
                                nudged_editor,
                                handled_dialogs,
                            });
                        }
                    } else {
                        bridge_went_down = true;
                    }
                }
                Err(_) => {
                    bridge_went_down = true;
                }
            },
            Err(_) => {
                bridge_went_down = true;
            }
        }

        if last_process_scan.elapsed() >= BRIDGE_PROCESS_SCAN {
            last_process_scan = Instant::now();
            if let Ok(newly_handled) = discovery::handle_unity_startup_dialogs(project, dialog_policy) {
                for handled in newly_handled {
                    if !handled_dialogs.contains(&handled) {
                        handled_dialogs.push(handled);
                    }
                }
            }
        }

        if last_nudge.elapsed() >= Duration::from_secs(10) {
            nudged_editor =
                discovery::focus_unity_editor(project).unwrap_or(false) || nudged_editor;
            last_nudge = Instant::now();
        }

        tokio::time::sleep(BRIDGE_POLL).await;
    }
}

fn maybe_report_editor_log_failure(project: &Path) {
    let diagnosis = crate::editor_diagnosis::diagnose(project);
    if diagnosis.is_empty() {
        return;
    }

    for line in diagnosis.explain() {
        output::print_warn(&line);
    }
    for detail in diagnosis.details() {
        eprintln!("  {detail}");
    }
}

/// Wait until Unity stops reporting editor-side background work such as
/// compilation or asset-database updates. This is the standard readiness
/// primitive for post-mutation command flows, including cases where the bridge
/// temporarily disappears during a domain reload and the editor must be nudged
/// back into foreground processing.
pub async fn wait_for_editor_settle(
    project: &Path,
    previous_lock: Option<&LockFile>,
    timeout_secs: u64,
    dialog_policy: StartupDialogPolicy,
) -> anyhow::Result<EditorSettleOutcome> {
    if !discovery::is_unity_editor_running_for_project(project) {
        return Ok(EditorSettleOutcome {
            status: EditorSettleStatus::EditorNotRunning,
        });
    }

    let max_wait = timeout_secs.max(5);
    let stable_after = Duration::from_millis(750);
    let start = Instant::now();
    let previous_token = previous_lock.map(|lock| lock.token.as_str());
    let mut bridge_went_down = false;
    let mut nudged_editor = discovery::focus_unity_editor(project).unwrap_or(false);
    let mut last_nudge = start;
    let mut handled_dialogs = Vec::new();
    let mut stable_since: Option<Instant> = None;
    // The entry check above already scanned once.
    let mut last_process_scan = start;

    loop {
        if start.elapsed().as_secs() > max_wait {
            anyhow::bail!("Unity editor did not settle after waiting {max_wait}s");
        }

        let scan_processes = last_process_scan.elapsed() >= SETTLE_PROCESS_SCAN;
        if scan_processes {
            last_process_scan = Instant::now();
            if !discovery::is_unity_editor_running_for_project(project) {
                return Ok(EditorSettleOutcome {
                    status: EditorSettleStatus::EditorNotRunning,
                });
            }
        }

        let mut editor_is_busy = true;

        match discovery::read_lock_file(project) {
            Ok(lock) => match BridgeClient::connect(&lock).await {
                Ok(mut client) => {
                    if client.handshake().await.is_ok() {
                        let token_changed = previous_token
                            .map(|token| lock.token != token)
                            .unwrap_or(false);
                        bridge_went_down |= token_changed;

                        match client.call("editor/status", serde_json::json!({})).await {
                            Ok(result) => {
                                let status: EditorStatusResponse = serde_json::from_value(result)
                                    .map_err(|err| {
                                    anyhow::anyhow!("Invalid editor/status payload: {err}")
                                })?;
                                editor_is_busy = status.compiling || status.updating;
                            }
                            Err(_) => {
                                bridge_went_down = true;
                                editor_is_busy = true;
                            }
                        }
                    } else {
                        bridge_went_down = true;
                    }
                    client.close().await;
                }
                Err(_) => {
                    bridge_went_down = true;
                }
            },
            Err(_) => {
                bridge_went_down = true;
            }
        }

        if !editor_is_busy {
            stable_since.get_or_insert_with(Instant::now);
            if stable_since
                .map(|stable_start| stable_start.elapsed() >= stable_after)
                .unwrap_or(false)
            {
                return Ok(EditorSettleOutcome {
                    status: if bridge_went_down {
                        EditorSettleStatus::BridgeRestarted
                    } else {
                        EditorSettleStatus::Settled
                    },
                });
            }
        } else {
            stable_since = None;
        }

        if scan_processes {
            if let Ok(newly_handled) = discovery::handle_unity_startup_dialogs(project, dialog_policy) {
                for handled in newly_handled {
                    if !handled_dialogs.contains(&handled) {
                        handled_dialogs.push(handled);
                    }
                }
            }
        }

        if last_nudge.elapsed() >= Duration::from_secs(2) {
            nudged_editor =
                discovery::focus_unity_editor(project).unwrap_or(false) || nudged_editor;
            last_nudge = Instant::now();
        }

        tokio::time::sleep(SETTLE_POLL).await;
    }
}
