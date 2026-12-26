use crate::output;
use anyhow::anyhow;
use serde_json::Value;
use std::fmt;
use tokio::time::{Duration, Instant, sleep, timeout};

use super::Context;
use crate::config::LockFile;

/// How long the bridge must stay up, with its main thread pumping, after an edit-mode run before
/// we conclude that no reload follows. Edit-mode runs reload only when a test queued a recompile;
/// the runner holds that back until its cleanup, a few updates after the result is reported.
const EDIT_RUN_QUIET: Duration = Duration::from_secs(1);
const EDIT_RUN_POLL: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub struct TestRunFailure {
    pub message: String,
    pub result: Value,
}

impl fmt::Display for TestRunFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TestRunFailure {}

/// Keeps only the tests that did not pass, and the console summary only when it has something
/// to say (errors or exceptions during the run).
fn lean_test_result(mut result: Value) -> Value {
    if let Some(tests) = result.get_mut("tests").and_then(Value::as_array_mut) {
        tests.retain(|t| t.get("status").and_then(Value::as_str) != Some("passed"));
    }
    let logs_matter = result
        .get("logs")
        .map(super::log_status_has_failures)
        .unwrap_or(false);
    if !logs_matter {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("logs");
        }
    }
    result
}

pub async fn run(mode: &str, filter: Option<String>, ctx: &Context) -> anyhow::Result<()> {
    let (project, lock, mut client) = super::connect_client(ctx).await?;

    // Right after a previous run (or a compile) the bridge may still be restarting; the first
    // request then dies with the connection instead of answering. Wait and ask once more.
    let guard = super::ActiveSceneGuardPolicy::block_if_dirty("run Unity tests");
    if let Err(error) = super::enforce_active_scene_guard(&mut client, guard).await {
        let lost = matches!(
            error.downcast_ref::<crate::error::UcpError>(),
            Some(crate::error::UcpError::BridgeConnectionLost { .. })
        );
        if !lost {
            return Err(error);
        }
        client.close().await;
        crate::bridge_lifecycle::wait_for_bridge(
            &project,
            Some(&lock),
            ctx.timeout.min(60).max(5),
            ctx.dialog_policy,
            crate::bridge_lifecycle::WaitMode::RestartOptional,
        )
        .await?;
        let (_, _, reconnected) = super::connect_client(ctx).await?;
        client = reconnected;
        super::enforce_active_scene_guard(
            &mut client,
            super::ActiveSceneGuardPolicy::block_if_dirty("run Unity tests"),
        )
        .await?;
    }

    let start_notice = output::delayed_notice(&format!("Starting {mode}-mode tests..."), ctx.json);

    let mut params = serde_json::json!({ "mode": mode });
    if let Some(f) = &filter {
        params["filter"] = serde_json::json!(f);
    }

    let start_result = client.call("tests/run", params).await?;

    drop(start_notice);
    // Tests run asynchronously in Unity. Wait for the tests/result notification.
    let _running_notice = match start_result.get("status").and_then(|v| v.as_str()) {
        Some("started") => output::delayed_notice(
            &format!("{mode}-mode tests running; waiting for results..."),
            ctx.json,
        ),
        _ => output::DelayedNotice::silent(),
    };

    let wait_timeout = Duration::from_secs(ctx.timeout.max(1));

    // Wait for tests/result notification
    let result = loop {
        match timeout(wait_timeout, client.next_notification()).await {
            Ok(Some(notif)) if notif.method == "tests/result" => break notif.params,
            Ok(Some(_)) => continue, // skip other notifications (logs, etc.)
            Ok(None) => {
                anyhow::bail!("Connection closed before test results arrived");
            }
            Err(_) => {
                anyhow::bail!(
                    "Timed out after {}s waiting for Unity test results notification",
                    wait_timeout.as_secs()
                );
            }
        }
    };

    client.close().await;

    // The test runner's cleanup reloads the domain right after it reports; the next command
    // would otherwise connect to a bridge that closes on it. Let it come back first. Edit-mode
    // runs usually reload nothing, so check for that before paying for the full restart wait.
    if is_play_mode(mode) || !bridge_stayed_up(&project, &lock).await {
        let _ = crate::bridge_lifecycle::wait_for_bridge(
            &project,
            Some(&lock),
            ctx.timeout.min(60).max(5),
            ctx.dialog_policy,
            crate::bridge_lifecycle::WaitMode::RestartOptional,
        )
        .await;
    }

    let summary = result
        .get("summary")
        .ok_or_else(|| anyhow!("Unity test runner returned no summary"))?;
    let total = summary.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
    let failed = summary.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
    let dur = summary
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let console_warnings = summary
        .get("consoleWarnings")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let console_errors = summary
        .get("consoleErrors")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    // A run that executed nothing must never read as a pass. This is the failure mode a typo'd
    // filter produces, and it silently green-lights whatever the filter was meant to verify.
    if total == 0 {
        if let Some(f) = &filter {
            return Err(TestRunFailure {
                message: format!(
                    "No tests matched filter '{f}' -- nothing ran. The filter is a regular expression matched against each test's full name; run with no filter to see what is available."
                ),
                result,
            }
            .into());
        }
        output::print_warn(&format!("No {mode}-mode tests were found to run"));
    }

    if ctx.json {
        // The summary carries the counts; listing every passed test (6k tokens for a 170-test
        // project) tells the caller nothing it can act on. Failures and skips stay, in full.
        let result = lean_test_result(result);
        if failed == 0 {
            output::print_json(&output::success_json(result));
            return Ok(());
        }

        return Err(TestRunFailure {
            message: format_failure_message(total, failed, dur, console_errors, console_warnings),
            result,
        }
        .into());
    }

    if failed == 0 {
        output::print_success(&format!("All {total} tests passed ({dur:.2}s)"));
    } else {
        output::print_error(&format!("{failed}/{total} tests failed ({dur:.2}s)"));
    }

    if console_warnings > 0 {
        output::print_warn(&format!(
            "Unity emitted {console_warnings} warning log(s) during the test run"
        ));
    }

    if console_errors > 0 {
        output::print_error(&format!(
            "Unity emitted {console_errors} error/exception log(s) during the test run"
        ));
        print_log_summary(&result);
    }

    if let Some(tests) = result.get("tests").and_then(|v| v.as_array()) {
        for t in tests {
            let st = t.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if st == "failed" {
                let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                let msg = t.get("message").and_then(|v| v.as_str()).unwrap_or("");
                let icon = if output::supports_unicode() {
                    "✖"
                } else {
                    "x"
                };
                eprintln!("  {icon} {name}");
                if !msg.is_empty() {
                    eprintln!("    {msg}");
                }
            }
        }
    }

    if failed == 0 {
        Ok(())
    } else {
        Err(TestRunFailure {
            message: format_failure_message(total, failed, dur, console_errors, console_warnings),
            result,
        }
        .into())
    }
}

/// Mirrors the bridge's reading of `--mode`: anything that is not play mode runs in edit mode.
fn is_play_mode(mode: &str) -> bool {
    matches!(mode.to_ascii_lowercase().as_str(), "play" | "playmode")
}

/// True when the same bridge instance answered, responsive and not compiling, for the whole quiet
/// window. Any gap, new token, or compile in progress returns false at once.
async fn bridge_stayed_up(project: &std::path::Path, lock: &LockFile) -> bool {
    let started = Instant::now();
    loop {
        let same_bridge = crate::discovery::read_lock_file(project)
            .is_ok_and(|current| current.token == lock.token);
        if !same_bridge {
            return false;
        }
        match timeout(Duration::from_millis(500), super::probe_bridge(project)).await {
            Ok(Some(handshake)) if super::main_thread_responsive(&handshake) => {}
            _ => return false,
        }
        if started.elapsed() >= EDIT_RUN_QUIET {
            return true;
        }
        sleep(EDIT_RUN_POLL).await;
    }
}

fn format_failure_message(
    total: u64,
    failed: u64,
    duration: f64,
    console_errors: u64,
    console_warnings: u64,
) -> String {
    let mut message = format!("{failed}/{total} tests failed ({duration:.2}s)");
    if console_errors > 0 {
        message.push_str(&format!(
            "; Unity emitted {console_errors} error/exception log(s)"
        ));
    } else if console_warnings > 0 {
        message.push_str(&format!(
            "; Unity emitted {console_warnings} warning log(s)"
        ));
    }
    message
}

fn print_log_summary(result: &Value) {
    let Some(logs) = result.get("logs") else {
        return;
    };
    let Some(categories) = logs.get("topCategories").and_then(|v| v.as_array()) else {
        return;
    };
    if categories.is_empty() {
        return;
    }

    eprintln!("  Top log categories:");
    for category in categories.iter().take(3) {
        let count = category.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        let level = category
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("info");
        let sample = category
            .get("sampleMessage")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        eprintln!("    {count}x [{level}] {sample}");
    }
}

#[cfg(test)]
mod tests {
    use super::is_play_mode;

    #[test]
    fn only_play_mode_runs_always_wait_for_the_reload() {
        assert!(is_play_mode("play"));
        assert!(is_play_mode("PlayMode"));
        assert!(!is_play_mode("edit"));
        assert!(!is_play_mode("editmode"));
    }
}
