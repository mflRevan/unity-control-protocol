use std::fmt;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::client::BridgeClient;
use crate::config::LockFile;
use crate::error::UcpError;
use crate::{discovery, output};

use super::{Context, UnityLifecycleOutcome, UnityLifecyclePolicy};

/// How long to wait, after the editor settles, for the tracked compilation to report completion.
const DIAGNOSTICS_POLL_SECS: u64 = 15;
/// Cadence and per-request bound while watching a running compile. The bound is short because a
/// reload can sever the request mid-flight, and a slow answer only means "ask again".
const WATCH_POLL: Duration = Duration::from_millis(200);
const WATCH_REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
/// Cap on per-assembly compiler messages printed in human mode (full set is in --json).
const MAX_PRINTED_MESSAGES: usize = 50;

/// Carries compile-error details so `main` can render them (including in `--json` mode) and exit
/// nonzero. `ucp compile` used to always report success even when assemblies failed to compile;
/// this surfaces the real per-assembly compiler messages and fails the command on errors.
#[derive(Debug)]
pub struct CompileFailure {
    pub message: String,
    pub result: Value,
}

impl fmt::Display for CompileFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CompileFailure {}

pub async fn run(no_wait: bool, ctx: &Context) -> anyhow::Result<()> {
    let (project, lock, mut client) = super::connect_client(ctx).await?;

    super::enforce_active_scene_guard(
        &mut client,
        super::ActiveSceneGuardPolicy::block_if_dirty("trigger recompilation"),
    )
    .await?;

    let trigger_notice = output::delayed_notice("Triggering recompilation...", ctx.json);

    // A synchronous AssetDatabase.Refresh can take well over the default --timeout on
    // large projects; don't bound this call. Domain-reload waiting is handled below.
    let trigger = client
        .call_with_timeout("compile", serde_json::json!({}), None)
        .await?;
    let request_id = trigger.get("requestId").and_then(|v| v.as_i64());
    client.close().await;
    drop(trigger_notice);

    if no_wait {
        if ctx.json {
            output::print_json(&output::success_json(trigger));
        } else {
            output::print_success("Compilation triggered (not waiting)");
        }
        return Ok(());
    }

    // Both run at once, so watching for a failure never delays a compile that succeeds.
    let lifecycle = tokio::select! {
        () = failed_without_reload(&project, &lock, request_id, ctx) => UnityLifecycleOutcome {
            bridge_status: None,
            editor_status: None,
            log_status: None,
        },
        outcome = super::await_unity_lifecycle(
            &project,
            Some(&lock),
            UnityLifecyclePolicy::restart_then_settle(
                "Waiting for compilation...",
                "compilation",
                5,
            ),
            ctx,
        ) => outcome?,
    };

    let bridge_status = match lifecycle
        .bridge_status
        .unwrap_or(crate::bridge_lifecycle::WaitStatus::Stable)
    {
        crate::bridge_lifecycle::WaitStatus::Restarted => "restarted",
        crate::bridge_lifecycle::WaitStatus::Stable => "stable",
        crate::bridge_lifecycle::WaitStatus::Available => "available",
        crate::bridge_lifecycle::WaitStatus::EditorNotRunning => "editor-not-running",
    };

    // Read back the per-assembly compiler diagnostics now that the editor has settled. Older
    // bridges without `compile/diagnostics` return None, in which case we keep the previous
    // behavior (report completion without an error breakdown) rather than failing.
    let diagnostics = collect_compile_diagnostics(ctx, request_id).await;
    let (error_count, warning_count) = match &diagnostics {
        Some(d) => (
            d.get("errorCount").and_then(|v| v.as_i64()).unwrap_or(0),
            d.get("warningCount").and_then(|v| v.as_i64()).unwrap_or(0),
        ),
        None => (0, 0),
    };

    let failed = error_count > 0;
    let mut result = serde_json::json!({
        "status": if failed { "failed" } else { "ok" },
        "bridge": bridge_status,
        "errorCount": error_count,
        "warningCount": warning_count,
    });
    match &diagnostics {
        // The per-assembly messages are the payload; the counts already sit at the top level.
        Some(d) => {
            result["messages"] = d.get("messages").cloned().unwrap_or_else(|| serde_json::json!([]));
            if d.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false) {
                result["truncated"] = serde_json::json!(true);
            }
        }
        None => result["diagnosticsAvailable"] = serde_json::json!(false),
    }
    let result = super::attach_lifecycle_log_status(result, &lifecycle);

    if failed {
        if !ctx.json {
            output::print_error(&format!(
                "Compilation failed: {error_count} error(s){}",
                if warning_count > 0 {
                    format!(", {warning_count} warning(s)")
                } else {
                    String::new()
                }
            ));
            print_messages(diagnostics.as_ref());
        }
        return Err(CompileFailure {
            message: format!("Compilation failed with {error_count} error(s)"),
            result,
        }
        .into());
    }

    if ctx.json {
        output::print_json(&output::success_json(result));
    } else if warning_count > 0 {
        output::print_success(&format!(
            "Compilation completed with {warning_count} warning(s)"
        ));
        print_messages(diagnostics.as_ref());
    } else {
        output::print_success("Compilation completed");
        if diagnostics.is_none() {
            output::print_info(
                "Compile diagnostics unavailable on this bridge; update the Unity bridge package to surface per-assembly errors.",
            );
        }
    }

    Ok(())
}

/// What one look at a running compile says about the domain reload that may follow it.
#[derive(Debug, PartialEq, Eq)]
enum CompileProgress {
    Running,
    /// Finished with errors and the editor is idle: Unity keeps the old domain, so there is no
    /// restart to wait for.
    Failed,
    /// Succeeded, or not attributable to this request: leave it to the lifecycle wait.
    ReloadExpected,
}

fn classify_progress(diagnostics: &Value, request_id: i64, editor_busy: bool) -> CompileProgress {
    if diagnostics.get("requestId").and_then(Value::as_i64) != Some(request_id) {
        return CompileProgress::ReloadExpected;
    }
    if diagnostics.get("status").and_then(Value::as_str) != Some("completed") {
        return CompileProgress::Running;
    }
    if diagnostics.get("errorCount").and_then(Value::as_i64).unwrap_or(0) == 0 {
        return CompileProgress::ReloadExpected;
    }
    let compiling = diagnostics.get("compiling").and_then(Value::as_bool).unwrap_or(false);
    if editor_busy || compiling {
        CompileProgress::Running
    } else {
        CompileProgress::Failed
    }
}

/// Resolves once the compile has failed in place, and otherwise never: a failed compile does not
/// restart the bridge, and the generic restart wait can only learn that by sitting out its full
/// stability window, while the bridge's own diagnostics say so as soon as Unity is done. Race it
/// against that wait, which stays in charge of every other outcome.
async fn failed_without_reload(
    project: &std::path::Path,
    lock: &LockFile,
    request_id: Option<i64>,
    ctx: &Context,
) {
    if let Some(request_id) = request_id {
        let deadline = Instant::now() + Duration::from_secs(ctx.timeout.max(5));
        while Instant::now() < deadline {
            match look_at_compile(project, lock, request_id).await {
                CompileProgress::Running => tokio::time::sleep(WATCH_POLL).await,
                CompileProgress::Failed => return,
                CompileProgress::ReloadExpected => break,
            }
        }
    }
    std::future::pending().await
}

async fn look_at_compile(
    project: &std::path::Path,
    lock: &LockFile,
    request_id: i64,
) -> CompileProgress {
    match discovery::read_lock_file(project) {
        Ok(current) if current.token == lock.token => {}
        _ => return CompileProgress::ReloadExpected,
    }
    let Ok(mut client) = BridgeClient::connect(lock).await else {
        return CompileProgress::ReloadExpected;
    };
    client.set_request_timeout(Some(WATCH_REQUEST_TIMEOUT));
    let looked = async {
        let handshake = client.handshake().await?;
        let diagnostics = client
            .call("compile/diagnostics", serde_json::json!({}))
            .await?;
        Ok::<_, UcpError>((super::editor_compiling(&handshake), diagnostics))
    }
    .await;
    client.close().await;

    match looked {
        Ok((busy, diagnostics)) => classify_progress(&diagnostics, request_id, busy),
        // The main thread is busy compiling or importing; that is not an answer yet.
        Err(UcpError::RequestTimeout { .. }) => CompileProgress::Running,
        Err(_) => CompileProgress::ReloadExpected,
    }
}

/// Poll `compile/diagnostics` until the tracked compilation reports completion (or we time out).
/// Returns None when the bridge does not expose the method (older package) so the caller can
/// degrade gracefully instead of failing.
async fn collect_compile_diagnostics(ctx: &Context, request_id: Option<i64>) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(DIAGNOSTICS_POLL_SECS);
    let (_, _, mut client) = super::connect_client(ctx).await.ok()?;

    let outcome = loop {
        match client
            .call("compile/diagnostics", serde_json::json!({}))
            .await
        {
            Ok(value) => {
                let status = value
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("idle");
                let request_matches = match request_id {
                    Some(id) => value.get("requestId").and_then(|v| v.as_i64()) == Some(id),
                    None => true,
                };
                let done = status == "completed" && request_matches;
                // Break with the freshest snapshot once the compile completes or we time out.
                if done || Instant::now() >= deadline {
                    break Some(value);
                }
            }
            // Method missing on an older bridge, or a transient error: degrade to no breakdown.
            Err(_) => break None,
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    };

    client.close().await;
    outcome
}

/// Print compiler messages (errors first, then warnings) in human mode, capped to keep output
/// readable; the full list is always present in `--json`.
fn print_messages(diagnostics: Option<&Value>) {
    let Some(messages) = diagnostics
        .and_then(|d| d.get("messages"))
        .and_then(|m| m.as_array())
    else {
        return;
    };

    let mut ordered: Vec<&Value> = messages.iter().collect();
    ordered.sort_by_key(|m| match m.get("type").and_then(|v| v.as_str()) {
        Some("error") => 0,
        Some("warning") => 1,
        _ => 2,
    });

    for message in ordered.iter().take(MAX_PRINTED_MESSAGES) {
        let kind = message
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("info");
        let text = message
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let file = message.get("file").and_then(|v| v.as_str()).unwrap_or("");
        let line = message.get("line").and_then(|v| v.as_i64()).unwrap_or(0);
        let assembly = message
            .get("assembly")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let location = if file.is_empty() {
            assembly.to_string()
        } else {
            format!("{file}:{line}")
        };
        eprintln!("  [{kind}] {location}: {text}");
    }

    if ordered.len() > MAX_PRINTED_MESSAGES {
        eprintln!(
            "  ... {} more message(s); use --json for the full list",
            ordered.len() - MAX_PRINTED_MESSAGES
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{CompileProgress, classify_progress};
    use serde_json::json;

    fn report(status: &str, errors: i64, compiling: bool) -> serde_json::Value {
        json!({ "requestId": 7, "status": status, "errorCount": errors, "compiling": compiling })
    }

    #[test]
    fn a_finished_failure_on_an_idle_editor_needs_no_restart_wait() {
        assert_eq!(classify_progress(&report("completed", 2, false), 7, false), CompileProgress::Failed);
    }

    #[test]
    fn a_failure_is_not_final_while_the_editor_is_busy() {
        // `compile` refreshes and then requests a compile, so a second pass can still be queued.
        assert_eq!(classify_progress(&report("completed", 2, false), 7, true), CompileProgress::Running);
        assert_eq!(classify_progress(&report("completed", 2, true), 7, false), CompileProgress::Running);
        assert_eq!(classify_progress(&report("requested", 0, false), 7, false), CompileProgress::Running);
        assert_eq!(classify_progress(&report("compiling", 0, true), 7, true), CompileProgress::Running);
    }

    #[test]
    fn success_or_another_request_keeps_the_restart_wait() {
        assert_eq!(classify_progress(&report("completed", 0, false), 7, false), CompileProgress::ReloadExpected);
        assert_eq!(classify_progress(&report("completed", 2, false), 8, false), CompileProgress::ReloadExpected);
    }
}
