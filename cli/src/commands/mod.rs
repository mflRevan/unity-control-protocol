pub mod asset;
pub mod bridge;
pub mod build;
pub mod compile;
pub mod connect;
pub mod doctor;
pub mod editor;
pub mod exec;
pub mod files;
pub mod frame;
pub mod hot_reload;
pub mod install;
pub mod logs;
pub mod material;
pub mod object;
pub mod packages;
pub mod play;
pub mod prefab;
pub mod profile;
pub mod profiler;
pub mod record;
pub mod references;
pub mod scene;
pub mod screenshot;
pub mod script;
pub mod settings;
pub mod shader;
pub mod snapshot;
pub mod spatial;
pub mod tests;
pub mod text;
pub mod transform;
pub mod ui;
pub mod vcs;
pub mod view;

use crate::bridge_lifecycle::{self, EditorSettleStatus, WaitMode, WaitStatus};
use crate::bridge_package;
use crate::client::BridgeClient;
use crate::config::{self, LockFile};
use crate::discovery;
use crate::editor_runtime;
use crate::error::UcpError;
use crate::output;
use clap::Subcommand;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Context {
    pub project: Option<String>,
    #[allow(dead_code)]
    pub port: Option<u16>,
    pub unity: Option<String>,
    pub force_unity_version: Option<String>,
    pub json: bool,
    pub timeout: u64,
    #[allow(dead_code)]
    pub verbose: bool,
    pub bridge_update_policy: config::BridgeUpdatePolicy,
    pub dialog_policy: config::StartupDialogPolicy,
    /// Whether this invocation was asked to launch an editor (`ucp open`, `ucp editor open`,
    /// `ucp editor restart`) or merely to use one. Automatic launches are convenience and
    /// back off when the previous editor died young; explicit ones always proceed.
    pub launch_intent: LaunchIntent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaunchIntent {
    #[default]
    Auto,
    Explicit,
}

/// Standard post-action lifecycle policy for Unity-facing commands.
///
/// Every command should classify itself into one of these buckets:
/// - `None` for read-only operations or commands with their own bespoke confirmation loop
/// - `EditorSettle` for mutations that can trigger asset refresh, metadata generation,
///   serialization, or other editor-side background processing
/// - `RestartThenSettle` for mutations that can restart the bridge or trigger domain reloads,
///   such as package changes, script recompilation, build target switches, or define changes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnityLifecyclePolicy {
    None,
    EditorSettle {
        progress_message: &'static str,
        failure_context: &'static str,
        min_timeout_secs: u64,
    },
    RestartThenSettle {
        progress_message: &'static str,
        failure_context: &'static str,
        min_timeout_secs: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnityLifecycleOutcome {
    pub bridge_status: Option<WaitStatus>,
    pub editor_status: Option<EditorSettleStatus>,
    pub log_status: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSceneGuardPolicy {
    None,
    BlockIfDirty {
        command_label: &'static str,
        max_entries: usize,
    },
}

impl ActiveSceneGuardPolicy {
    pub const fn block_if_dirty(command_label: &'static str) -> Self {
        Self::BlockIfDirty {
            command_label,
            max_entries: 8,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ActiveSceneDirtySummary {
    #[serde(rename = "isDirty")]
    is_dirty: bool,
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default, rename = "modifications")]
    changes: Vec<ActiveSceneDirtyChange>,
    #[serde(default, rename = "omittedCount")]
    omitted_count: usize,
}

#[derive(Debug, Deserialize)]
struct ActiveSceneDirtyChange {
    #[serde(rename = "instanceId")]
    instance_id: Option<i64>,
    name: String,
    #[serde(default)]
    components: Vec<String>,
}

impl UnityLifecyclePolicy {
    pub const fn editor_settle(
        progress_message: &'static str,
        failure_context: &'static str,
    ) -> Self {
        Self::EditorSettle {
            progress_message,
            failure_context,
            min_timeout_secs: 5,
        }
    }

    pub const fn editor_settle_with_timeout(
        progress_message: &'static str,
        failure_context: &'static str,
        min_timeout_secs: u64,
    ) -> Self {
        Self::EditorSettle {
            progress_message,
            failure_context,
            min_timeout_secs,
        }
    }

    pub const fn restart_then_settle(
        progress_message: &'static str,
        failure_context: &'static str,
        min_timeout_secs: u64,
    ) -> Self {
        Self::RestartThenSettle {
            progress_message,
            failure_context,
            min_timeout_secs,
        }
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Internal: start a program outside this process tree and print its pid. `open` launches
    /// the editor through it so that killing ucp (a harness timeout, Ctrl+C on a pipeline) never
    /// kills the editor.
    #[command(name = "__spawn-detached", hide = true)]
    SpawnDetached {
        /// Program to start
        program: String,
        /// Its arguments, passed through untouched
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install the UCP bridge package into a Unity project
    Install {
        /// Path to Unity project (defaults to current directory)
        path: Option<String>,
        /// Force a local-only embedded install using the best available local bridge payload
        #[arg(long)]
        embedded: bool,
        /// Force a tracked manifest dependency install
        #[arg(long)]
        manifest: bool,
        /// Mount the bridge from the local repository package path as a local-only embedded package
        #[arg(long)]
        dev: bool,
        /// Mount the bridge from a local package path as a local-only embedded package
        #[arg(long, value_name = "PATH")]
        bridge_path: Option<String>,
        /// Install the bridge from an explicit manifest reference
        #[arg(long, value_name = "REF")]
        bridge_ref: Option<String>,
        /// Skip waiting for Unity to import and restart the bridge
        #[arg(long)]
        no_wait: bool,
        /// Ask for interactive confirmation before installation
        #[arg(long)]
        confirm: bool,
    },
    /// Uninstall the UCP bridge package
    Uninstall,
    /// Check CLI and bridge health
    Doctor,
    /// Test connection to the bridge
    Connect,
    /// Manage the Unity editor process lifecycle
    Editor {
        #[command(subcommand)]
        action: editor::EditorAction,
    },
    /// Update or inspect the UCP bridge package reference
    Bridge {
        #[command(subcommand)]
        action: bridge::BridgeAction,
    },
    /// Open the Unity editor for the detected project
    Open,
    /// Close the Unity editor for the detected project
    Close,
    /// Enter play mode
    Play {
        /// Refuse with a non-zero exit instead of saving when a scene is dirty
        #[arg(long)]
        no_save: bool,
        /// Keep dirty untitled scenes instead of discarding them when auto-save runs
        #[arg(long)]
        keep_untitled: bool,
        /// Capture play-mode Debug.Log output to this file until play mode exits
        #[arg(long)]
        log_file: Option<String>,
    },
    /// Exit play mode
    Stop,
    /// Toggle pause
    Pause,
    /// Trigger recompilation (blocks until done by default). Reports per-assembly compiler
    /// errors/warnings and exits non-zero on a failed compile (needs a bridge that supports
    /// `compile/diagnostics`; older bridges still report plain completion).
    Compile {
        /// Return immediately without waiting for compilation to finish (skips error reporting)
        #[arg(long)]
        no_wait: bool,
    },
    /// Scene management
    Scene {
        #[command(subcommand)]
        action: scene::SceneAction,
    },
    /// Project file operations
    Files {
        #[command(subcommand)]
        action: files::FilesAction,
    },
    /// Capture a screenshot
    Screenshot {
        /// View to capture: game or scene
        #[arg(long, default_value = "game")]
        view: String,
        /// Width in pixels
        #[arg(long, default_value = "1920")]
        width: u32,
        /// Height in pixels
        #[arg(long, default_value = "1080")]
        height: u32,
        /// Save the PNG here (default: .ucp/captures/screenshot-<time>.png in the project)
        #[arg(short, long)]
        output: Option<String>,
        /// Print the PNG as base64 on stdout instead of saving a file
        #[arg(long, conflicts_with = "output")]
        base64: bool,
    },
    /// Record lightweight Game or Scene view video for agents and scripted workflows
    #[command(
        after_help = "Quick start:\n  ucp record capture --duration 5 --output clip.mp4\n\nUse `capture` for one blocking clip (the usual agent workflow), `start`/`stop` around a longer sequence, or `arm` for event-triggered capture."
    )]
    Record {
        #[command(subcommand)]
        action: record::RecordAction,
    },
    /// Read buffered console logs, or follow them live with --follow
    Logs {
        #[command(subcommand)]
        action: Option<logs::LogsAction>,
        #[command(flatten)]
        args: logs::LogsArgs,
    },
    /// Alias for `logs`, including `ucp log tail --follow`
    Log {
        #[command(subcommand)]
        action: Option<logs::LogsAction>,
        #[command(flatten)]
        args: logs::LogsArgs,
    },
    /// Run tests
    RunTests {
        /// Test mode: edit or play
        #[arg(long, default_value = "edit")]
        mode: String,
        /// Limit to tests whose fully-qualified name (Namespace.Fixture.Test) matches this regex,
        /// falling back to a substring match (e.g. "Combat", "Player.*Jump")
        #[arg(long)]
        filter: Option<String>,
    },
    /// Execute a UCP script (Playwright-like editor automation)
    Exec {
        #[command(subcommand)]
        action: ExecAction,
    },
    /// Diagnose script/project-file freshness
    Script {
        #[command(subcommand)]
        action: script::ScriptAction,
    },
    /// Version control (Unity VCS / Plastic SCM)
    Vcs {
        #[command(subcommand)]
        action: vcs::VcsAction,
    },
    /// Inspect and modify GameObjects, components, and properties
    Object {
        #[command(subcommand)]
        action: object::ObjectAction,
    },
    /// Search and manage project assets
    Asset {
        #[command(subcommand)]
        action: asset::AssetAction,
    },
    /// Shader diagnostics
    Shader {
        #[command(subcommand)]
        action: shader::ShaderAction,
    },
    /// Patch edited C# method bodies into the running editor without a domain reload
    HotReload {
        #[command(subcommand)]
        action: hot_reload::HotReloadAction,
    },
    /// Frame debugger/profiler export helpers
    Frame {
        #[command(subcommand)]
        action: FrameAction,
    },
    /// Read and modify project settings
    Settings {
        #[command(subcommand)]
        action: settings::SettingsAction,
    },
    /// Inspect and modify materials
    Material {
        #[command(subcommand)]
        action: material::MaterialAction,
    },
    /// Prefab operations (status, apply, revert, unpack, create)
    Prefab {
        #[command(subcommand)]
        action: prefab::PrefabAction,
    },
    /// Unity package management and .unitypackage import workflows
    Packages {
        #[command(subcommand)]
        action: packages::PackagesAction,
    },
    /// Build pipeline operations
    Build {
        #[command(subcommand)]
        action: build::BuildAction,
    },
    /// Unity profiler workflows and inspection
    Profiler {
        #[command(subcommand)]
        action: profiler::ProfilerAction,
    },
    /// Capture a short profiler summary over a time window
    Profile {
        /// Number of seconds to profile
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        /// Profiling mode: play or edit
        #[arg(long)]
        mode: Option<String>,
    },
    /// Find and index asset/object references across the project
    References {
        #[command(subcommand)]
        action: references::ReferencesAction,
    },
    /// Author transforms: move, rotate, scale, look-at (Euler, world|local)
    Transform {
        #[command(subcommand)]
        action: transform::TransformAction,
    },
    /// Spatial queries: raycast, overlap, bounds, ground, nearest
    Spatial {
        #[command(subcommand)]
        action: spatial::SpatialAction,
    },
    /// Composed visual capture: framed, isolated, and multi-angle renders
    View {
        #[command(subcommand)]
        action: view::ViewAction,
    },
    /// Inspect, lint, and render UI Toolkit UXML and USS
    Ui {
        #[command(subcommand)]
        action: ui::UiAction,
    },
}

/// Run editor-side automation scripts (Playwright-like). A script is an editor class implementing
/// `IUCPScript`, addressed by its registered name; discover available ones with `exec list`. Reach
/// for this when a task needs custom editor logic no built-in command exposes.
#[derive(Subcommand)]
pub enum ExecAction {
    /// List available scripts (the `IUCPScript` implementations registered in the editor)
    List,
    /// Run a named script (from `exec list`), passing optional JSON params it interprets
    Run {
        /// Registered script name (from `ucp exec list`)
        name: String,
        /// Params forwarded to the script as a JSON object (e.g. '{"count":3,"dry":true}'); the
        /// schema is script-defined
        #[arg(long)]
        params: Option<String>,
        /// Record the surrounding exec workflow to this video file
        #[arg(long, value_name = "PATH")]
        record: Option<String>,
        /// View to record when --record is used
        #[arg(long, default_value = "game", value_parser = ["game", "scene"], requires = "record")]
        record_view: String,
        /// Longest video edge in pixels when --record is used
        #[arg(long, default_value_t = 960, value_parser = clap::value_parser!(u32).range(64..=4096), requires = "record")]
        record_max_edge: u32,
        /// Video frames per second when --record is used
        #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u32).range(1..=60), requires = "record")]
        record_fps: u32,
        /// Target recording bitrate in kilobits per second. Default scales with resolution and
        /// frame rate (about 0.2 bits per pixel per frame, at least 2000), like `ucp record`
        #[arg(long, value_parser = clap::value_parser!(u32).range(128..=50_000), requires = "record")]
        record_bitrate_kbps: Option<u32>,
        /// Replace an existing --record output file
        #[arg(long, requires = "record")]
        record_overwrite: bool,
        /// Seconds to record before invoking the script
        #[arg(long, default_value_t = 0.25, value_parser = record::non_negative_seconds, requires = "record")]
        record_lead: f64,
        /// Seconds to keep recording after the script returns
        #[arg(long, default_value_t = 0.75, value_parser = record::non_negative_seconds, requires = "record")]
        record_tail: f64,
    },
}

/// Export profiler/frame captures to disk for offline analysis. Use this to snapshot a structured
/// frame from the running editor when you need the raw data rather than a live summary.
#[derive(Subcommand)]
pub enum FrameAction {
    /// Write a structured frame/profiler capture to JSON
    Capture {
        /// Destination JSON file path (e.g. frame.json)
        #[arg(long, short = 'o')]
        out: String,
    },
}

/// Shared target addressing. A GameObject may be addressed by hierarchy path (stable across
/// reloads, the choice for scripts), by name, or by instance id; an id wins when several are given.
#[derive(clap::Args, Clone, Debug)]
pub struct TargetArgs {
    /// Instance id from `scene snapshot` (changes after reloads; prefer --path)
    #[arg(long, allow_hyphen_values = true)]
    pub id: Option<i64>,
    /// Hierarchy path Root/Child/Leaf (stable across reloads)
    #[arg(long)]
    pub path: Option<String>,
    /// GameObject name (first match)
    #[arg(long)]
    pub name: Option<String>,
}

impl TargetArgs {
    /// Insert whichever target field is set into an existing JSON object.
    pub fn apply(
        &self,
        obj: &mut serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<()> {
        if let Some(id) = self.id {
            obj.insert("instanceId".into(), serde_json::json!(id));
        } else if let Some(p) = &self.path {
            obj.insert("path".into(), serde_json::json!(p));
        } else if let Some(n) = &self.name {
            obj.insert("name".into(), serde_json::json!(n));
        } else {
            anyhow::bail!("specify a target with --id, --path, or --name");
        }
        Ok(())
    }

    pub fn is_set(&self) -> bool {
        self.id.is_some() || self.path.is_some() || self.name.is_some()
    }
}

impl std::fmt::Display for TargetArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(id) = self.id {
            write!(f, "{id}")
        } else if let Some(path) = &self.path {
            write!(f, "{path}")
        } else if let Some(name) = &self.name {
            write!(f, "{name}")
        } else {
            write!(f, "?")
        }
    }
}

/// Convert a fixed 3-element `--flag x y z` vector into a JSON array.
/// An output path the bridge will write, made absolute against the caller's working directory.
/// The bridge resolves relative paths against the project root, which is where Unity runs, but a
/// `--out captures/frame.json` typed in a shell means "next to me": a harness that cds into the
/// repo and names `unity-project-dev/ucp-dev/x.json` got `ucp-dev/unity-project-dev/ucp-dev/x.json`.
pub fn caller_relative_path(path: &str) -> String {
    let candidate = std::path::Path::new(path);
    if candidate.is_absolute() {
        return path.to_string();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(candidate).to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string(),
    }
}

/// Where an image or clip goes when the caller gave no `--output`: `.ucp/captures/` inside the
/// project, named after the command and the time, so nothing ever lands on stdout by accident.
pub fn default_capture_path(
    project: &std::path::Path,
    kind: &str,
    extension: &str,
) -> anyhow::Result<String> {
    let dir = project.join(".ucp").join("captures");
    std::fs::create_dir_all(&dir)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut path = dir.join(format!("{kind}-{stamp}.{extension}"));
    let mut n = 1;
    while path.exists() {
        n += 1;
        path = dir.join(format!("{kind}-{stamp}-{n}.{extension}"));
    }
    Ok(path.to_string_lossy().replace('\\', "/"))
}

pub fn vec3_json(v: &[f64]) -> serde_json::Value {
    serde_json::json!([v[0], v[1], v[2]])
}

pub fn resolve_project_path(ctx: &Context) -> anyhow::Result<PathBuf> {
    Ok(discovery::resolve_project(ctx.project.as_deref())?)
}

pub async fn ensure_bridge_ready(ctx: &Context) -> anyhow::Result<(PathBuf, LockFile)> {
    let project = resolve_project_path(ctx)?;
    let _ = bridge_package::apply_update_policy(&project, ctx, true).await?;

    let previous_lock = discovery::read_lock_file(&project).ok();
    let start_outcome = editor_runtime::ensure_editor_running(&project, ctx).await?;
    let mut lock = discovery::read_lock_file(&project).ok();

    if start_outcome.started || lock.is_none() {
        let _notice = output::delayed_notice("Waiting for Unity bridge...", ctx.json);

        let wait_outcome = bridge_lifecycle::wait_for_bridge(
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
        .await?;

        if matches!(wait_outcome.status, WaitStatus::EditorNotRunning) {
            anyhow::bail!("Unity editor is not running for {}", project.display());
        }

        lock = Some(discovery::read_lock_file(&project)?);
    }

    let lock = match lock {
        Some(lock) => lock,
        None => discovery::read_lock_file(&project)?,
    };

    Ok((project, lock))
}

/// The heartbeat a 0.6.3+ bridge reports in its handshake: milliseconds since Unity's main thread
/// last pumped, `-1` when it has not pumped since the bridge loaded, `None` for older bridges.
pub fn main_thread_tick_age_ms(handshake: &serde_json::Value) -> Option<i64> {
    handshake
        .get("mainThreadTickAgeMs")
        .and_then(serde_json::Value::as_i64)
}

/// Whether the editor can actually run a request right now, as far as the handshake can tell.
/// Older bridges (no heartbeat) are assumed responsive so nothing regresses against them.
pub fn main_thread_responsive(handshake: &serde_json::Value) -> bool {
    if editor_compiling(handshake) {
        return false;
    }
    match main_thread_tick_age_ms(handshake) {
        Some(age) => (0..MAIN_THREAD_STALL_MS).contains(&age),
        None => true,
    }
}

/// Whether the bridge reported `EditorApplication.isCompiling` at its last main-thread pump. A
/// request sent now would race the domain reload that ends the compile.
pub fn editor_compiling(handshake: &serde_json::Value) -> bool {
    handshake
        .get("compiling")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// How long the editor's main thread may go without an `EditorApplication.update` tick before
/// the CLI suspects a modal dialog rather than ordinary work. An idle editor ticks every
/// ~100 ms; an unfocused one is throttled but stays well under a second.
const MAIN_THREAD_STALL_MS: i64 = 1500;

/// Uses the heartbeat the bridge reports in its (off-thread) handshake to notice a blocked main
/// thread before sending a request that would only time out. A recognised Unity dialog is
/// answered per `--dialog-policy`; an unknown one fails fast with its title and buttons so the
/// agent can answer it deliberately with `ucp editor dialog --answer`.
fn resolve_main_thread_stall(
    project: &Path,
    handshake: &serde_json::Value,
    ctx: &Context,
) -> anyhow::Result<()> {
    let Some(age_ms) = main_thread_tick_age_ms(handshake) else {
        // Bridge predates the heartbeat: nothing to judge from.
        return Ok(());
    };
    if age_ms >= 0 && age_ms < MAIN_THREAD_STALL_MS {
        return Ok(());
    }

    let dialogs = discovery::list_unity_dialogs(project);
    if dialogs.is_empty() {
        if !ctx.json {
            if age_ms < 0 {
                output::print_info(
                    "Unity's main thread has not started serving requests yet (first import or compile in progress); waiting...",
                );
            } else {
                output::print_info(&format!(
                    "Unity's main thread has been busy for {:.1}s (import, compile, or a native prompt); waiting...",
                    age_ms as f64 / 1000.0
                ));
            }
        }
        return Ok(());
    }

    let answered = discovery::answer_known_unity_dialogs(project, ctx.dialog_policy)?;
    if !ctx.json {
        for dialog in &answered {
            output::print_info(&format!("Answered Unity dialog: {dialog}"));
        }
    }

    let remaining = discovery::list_unity_dialogs(project);
    let Some(dialog) = remaining.first() else {
        return Ok(());
    };
    crate::editor_state::note_modal(&dialog.title, &dialog.buttons);
    anyhow::bail!(
        "Unity is blocked by a modal dialog \"{}\" [{}] and cannot run commands until it is closed. \
         Answer it with `ucp editor dialog --answer \"<button>\"` (or in the editor).",
        dialog.title,
        dialog.buttons.join(" | ")
    )
}

/// Per-request RPC deadline derived from the `--timeout` flag. `--timeout 0` opts out
/// (wait indefinitely) for callers that need the legacy unbounded behavior.
pub fn request_timeout(ctx: &Context) -> Option<Duration> {
    if ctx.timeout == 0 {
        None
    } else {
        Some(Duration::from_secs(ctx.timeout))
    }
}

pub async fn connect_client(ctx: &Context) -> anyhow::Result<(PathBuf, LockFile, BridgeClient)> {
    let project = resolve_project_path(ctx)?;
    let _ = bridge_package::apply_update_policy(&project, ctx, true).await?;

    // Fast path: the overwhelmingly common case is "an editor is already up and its bridge
    // answers". Going through `ensure_bridge_ready` for that case costs a full machine-wide
    // process scan plus a throwaway connect/handshake that is immediately closed and redone --
    // together the larger half of a simple command's wall-clock. If the lock file names a live
    // pid and the handshake succeeds, that *is* the readiness check, so keep the connection.
    if let Ok(lock) = discovery::read_lock_file(&project) {
        if let Ok(mut client) = BridgeClient::connect(&lock).await {
            client.set_request_timeout(request_timeout(ctx));
            if let Ok(handshake) = client.handshake().await {
                // From here on this invocation is bound to that editor: if it dies, the
                // command fails instead of launching a replacement (see editor_runtime).
                editor_runtime::note_attached(lock.pid);
                if editor_compiling(&handshake) {
                    // A request sent now would race the domain reload that ends the compile and
                    // come back as a dropped connection. Wait for the bridge to come back (or
                    // settle, if the compile produced no reload) and connect again.
                    client.close().await;
                    if !ctx.json {
                        output::print_info(
                            "Unity is compiling scripts; waiting for the reload to finish...",
                        );
                    }
                    bridge_lifecycle::wait_for_bridge(
                        &project,
                        Some(&lock),
                        ctx.timeout,
                        ctx.dialog_policy,
                        WaitMode::RestartOptional,
                    )
                    .await?;
                    let lock = discovery::read_lock_file(&project)?;
                    let mut client = BridgeClient::connect(&lock).await?;
                    client.set_request_timeout(request_timeout(ctx));
                    let handshake = client.handshake().await?;
                    resolve_main_thread_stall(&project, &handshake, ctx)?;
                    return Ok((project, lock, client));
                }
                resolve_main_thread_stall(&project, &handshake, ctx)?;
                return Ok((project, lock, client));
            }
            client.close().await;
        }
    }

    // Slow path: no lock file, a stale one, or a bridge that would not handshake. Fall back to
    // the full lifecycle (launch/adopt the editor, dismiss startup dialogs, wait for the bridge).
    let (project, lock) = ensure_bridge_ready(ctx).await?;

    if let Ok(mut client) = BridgeClient::connect(&lock).await {
        client.set_request_timeout(request_timeout(ctx));
        if client.handshake().await.is_ok() {
            return Ok((project, lock, client));
        }
        client.close().await;
    }

    let wait_outcome = bridge_lifecycle::wait_for_bridge(
        &project,
        Some(&lock),
        ctx.timeout,
        ctx.dialog_policy,
        WaitMode::RestartOptional,
    )
    .await?;

    if matches!(wait_outcome.status, WaitStatus::EditorNotRunning) {
        anyhow::bail!(
            "Unity editor exited before the bridge became available for {}",
            project.display()
        );
    }

    let lock = discovery::read_lock_file(&project)?;
    let mut client = BridgeClient::connect(&lock).await?;
    client.set_request_timeout(request_timeout(ctx));
    client.handshake().await?;
    Ok((project, lock, client))
}

pub async fn await_unity_lifecycle(
    project: &std::path::Path,
    previous_lock: Option<&LockFile>,
    policy: UnityLifecyclePolicy,
    ctx: &Context,
) -> anyhow::Result<UnityLifecycleOutcome> {
    let (progress_message, failure_context, min_timeout_secs, restart_first) = match policy {
        UnityLifecyclePolicy::None => {
            return Ok(UnityLifecycleOutcome {
                bridge_status: None,
                editor_status: None,
                log_status: None,
            });
        }
        UnityLifecyclePolicy::EditorSettle {
            progress_message,
            failure_context,
            min_timeout_secs,
        } => (progress_message, failure_context, min_timeout_secs, false),
        UnityLifecyclePolicy::RestartThenSettle {
            progress_message,
            failure_context,
            min_timeout_secs,
        } => (progress_message, failure_context, min_timeout_secs, true),
    };

    let _notice = output::delayed_notice(progress_message, ctx.json);

    let timeout_secs = ctx.timeout.max(min_timeout_secs);
    let mut bridge_status = None;

    if restart_first {
        let wait_outcome = bridge_lifecycle::wait_for_bridge(
            project,
            previous_lock,
            timeout_secs,
            ctx.dialog_policy,
            if previous_lock.is_some() {
                WaitMode::RestartOptional
            } else {
                WaitMode::FirstAvailable
            },
        )
        .await?;

        if matches!(wait_outcome.status, WaitStatus::EditorNotRunning) {
            anyhow::bail!(
                "Unity editor exited before {} finished for {}",
                failure_context,
                project.display()
            );
        }

        bridge_status = Some(wait_outcome.status);
    }

    let settle = bridge_lifecycle::wait_for_editor_settle(
        project,
        previous_lock,
        timeout_secs,
        ctx.dialog_policy,
    )
    .await?;

    if matches!(settle.status, EditorSettleStatus::EditorNotRunning) {
        anyhow::bail!(
            "Unity editor exited before {} finished for {}",
            failure_context,
            project.display()
        );
    }

    let log_status = fetch_lifecycle_log_status(project).await;

    // Surface the console only when THIS command produced errors; a project with old errors
    // sitting in its console must not get the whole summary after every mutation.
    if !ctx.json {
        if let Some(status) = &log_status {
            if crate::editor_state::command_produced_errors() && log_status_has_failures(status) {
                crate::commands::logs::print_status(status, ctx);
            }
        }
    }

    Ok(UnityLifecycleOutcome {
        bridge_status,
        editor_status: Some(settle.status),
        log_status,
    })
}

pub(crate) fn log_status_has_failures(status: &serde_json::Value) -> bool {
    status
        .get("byLevel")
        .and_then(serde_json::Value::as_object)
        .map(|levels| {
            ["error", "exception"]
                .iter()
                .any(|level| levels.get(*level).and_then(serde_json::Value::as_u64).unwrap_or(0) > 0)
        })
        .unwrap_or(false)
}

async fn fetch_lifecycle_log_status(project: &std::path::Path) -> Option<serde_json::Value> {
    let lock = discovery::read_lock_file(project).ok()?;
    let mut client = BridgeClient::connect(&lock).await.ok()?;
    if client.handshake().await.is_err() {
        client.close().await;
        return None;
    }

    let status = crate::commands::logs::fetch_status(&mut client).await.ok();
    client.close().await;
    status
}

/// Mutating commands used to append the whole `logs status` payload to their JSON result. The
/// `editor` appendix now carries the console counts (including what this command added), so the
/// payload is no longer attached: it cost 100-400 tokens of mostly zero counters per command.
/// The outcome stays available to callers that print a console summary on failure.
pub fn attach_lifecycle_log_status(
    result: serde_json::Value,
    _outcome: &UnityLifecycleOutcome,
) -> serde_json::Value {
    result
}

pub async fn enforce_active_scene_guard(
    client: &mut BridgeClient,
    policy: ActiveSceneGuardPolicy,
) -> anyhow::Result<()> {
    let ActiveSceneGuardPolicy::BlockIfDirty {
        command_label,
        max_entries,
    } = policy
    else {
        return Ok(());
    };

    let result = match client
        .call(
            "scene/dirty-summary",
            serde_json::json!({ "maxEntries": max_entries }),
        )
        .await
    {
        Ok(value) => value,
        Err(err) => {
            return Err(map_bridge_method_error(
                err,
                "scene/dirty-summary",
                "dirty-scene preflight",
            ));
        }
    };
    let summary: ActiveSceneDirtySummary = serde_json::from_value(result)
        .map_err(|err| anyhow::anyhow!("Invalid scene/dirty-summary payload: {err}"))?;

    if !summary.is_dirty {
        return Ok(());
    }

    anyhow::bail!(
        "{}",
        format_active_scene_guard_message(command_label, &summary)
    );
}

/// Whether the active scene has unsaved changes; false when the bridge cannot say.
/// `(dirty, untitled)` for the active scene, or `None` when the bridge cannot say.
pub async fn active_scene_dirty_state(client: &mut BridgeClient) -> Option<(bool, bool)> {
    client
        .call("scene/dirty-summary", serde_json::json!({}))
        .await
        .ok()
        .and_then(|value| serde_json::from_value::<ActiveSceneDirtySummary>(value).ok())
        .map(|summary| (summary.is_dirty, summary.path.trim().is_empty()))
}


/// One quick handshake with the bridge, or `None` when nothing answers. Lets a command find out
/// whether the editor's main thread can run a request at all before it waits on one.
pub async fn probe_bridge(project: &std::path::Path) -> Option<serde_json::Value> {
    let lock = discovery::read_lock_file(project).ok()?;
    let mut client = BridgeClient::connect(&lock).await.ok()?;
    let handshake = client.handshake().await.ok();
    client.close().await;
    handshake
}

pub async fn enforce_active_scene_guard_for_project(
    project: &std::path::Path,
    policy: ActiveSceneGuardPolicy,
) -> anyhow::Result<()> {
    if matches!(policy, ActiveSceneGuardPolicy::None) {
        return Ok(());
    }

    let Ok(lock) = discovery::read_lock_file(project) else {
        return Ok(());
    };

    let Ok(mut client) = BridgeClient::connect(&lock).await else {
        return Ok(());
    };
    let handshake_ok = client.handshake().await.is_ok();
    if !handshake_ok {
        client.close().await;
        return Ok(());
    }

    let result = enforce_active_scene_guard(&mut client, policy).await;
    client.close().await;
    result
}

pub async fn save_active_scene(
    client: &mut BridgeClient,
    ctx: &Context,
) -> anyhow::Result<serde_json::Value> {
    let _notice = output::delayed_notice("Saving active scene...", ctx.json);

    match client
        .call("scene/save-active", serde_json::json!({}))
        .await
    {
        Ok(value) => Ok(value),
        Err(err) => Err(map_bridge_method_error(
            err,
            "scene/save-active",
            "active-scene save support",
        )),
    }
}

/// Whether the editor is currently in Play Mode. Returns `false` on any error (older
/// bridges, transient failures) so callers degrade to normal edit-mode behavior.
pub async fn editor_is_playing(client: &mut BridgeClient) -> bool {
    match client.call("play/status", serde_json::json!({})).await {
        Ok(value) => value
            .get("playing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// Warning surfaced when a scene/object edit is applied while the editor is in Play Mode.
/// Unity discards runtime edits on exit and refuses to save the scene during play, so the
/// change is non-persistent — callers also skip the `--save` step when this applies.
pub const PLAY_MODE_NONPERSISTENT_WARNING: &str = "Editor is in Play Mode: this change applies to the running instance only and will NOT persist after you exit Play Mode. The scene was not saved (Unity does not allow saving scenes during play).";

pub fn map_bridge_method_error(err: UcpError, method: &str, capability: &str) -> anyhow::Error {
    match err {
        UcpError::BridgeError { code, message } if code == -32601 && message.contains(method) => {
            anyhow::anyhow!(
                "The connected Unity bridge does not expose `{method}` yet, so {capability} is unavailable. Refresh or update the bridge package, then let Unity finish recompiling before retrying."
            )
        }
        other => other.into(),
    }
}

fn format_active_scene_guard_message(
    command_label: &str,
    summary: &ActiveSceneDirtySummary,
) -> String {
    let scene_path = if summary.path.is_empty() {
        "<untitled scene>".to_string()
    } else {
        summary.path.clone()
    };

    let mut lines = vec![format!(
        "Cannot {command_label} while the active scene has unsaved changes: {} ({scene_path})",
        summary.name
    )];

    if summary.changes.is_empty() {
        lines.push("Modified objects: unavailable".to_string());
    } else {
        lines.push("Modified objects:".to_string());
        for change in &summary.changes {
            let id = change
                .instance_id
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string());
            let component_summary = if change.components.is_empty() {
                "Unknown".to_string()
            } else {
                change.components.join(", ")
            };
            lines.push(format!("  {id} {} [{component_summary}]", change.name));
        }
        if summary.omitted_count > 0 {
            lines.push(format!(
                "  ... {} more object(s) modified",
                summary.omitted_count
            ));
        }
    }

    lines.push("Run `ucp scene save` to persist the active scene, or re-run the scene-editing command with `--save` if supported.".to_string());
    lines.join("\n")
}

pub async fn run(cmd: Command, ctx: Context) -> anyhow::Result<()> {
    match cmd {
        Command::Install {
            path,
            embedded,
            manifest,
            dev,
            bridge_path,
            bridge_ref,
            no_wait,
            confirm,
        } => {
            let options = install::InstallOptions {
                embedded,
                manifest,
                dev,
                bridge_path,
                bridge_ref,
                no_wait,
                confirm,
            };
            install::run(path.or(ctx.project.clone()), options, &ctx).await
        }
        Command::Uninstall => install::uninstall(&ctx).await,
        Command::Doctor => doctor::run(&ctx).await,
        Command::SpawnDetached { program, args } => {
            editor_runtime::spawn_detached_child(&program, &args)
        }
        Command::Connect => connect::run(&ctx).await,
        Command::Editor { action } => editor::run(action, &ctx).await,
        Command::Bridge { action } => bridge::run(action, &ctx).await,
        Command::Open => editor::run(editor::EditorAction::Open, &ctx).await,
        Command::Close => editor::run(editor::EditorAction::Close { force: false, discard_changes: false }, &ctx).await,
        Command::Play {
            no_save,
            keep_untitled,
            log_file,
        } => {
            let payload = serde_json::json!({
                "saveDirtyScenes": !no_save,
                "discardUntitled": !keep_untitled,
                "logFile": log_file,
                // The Game view may only grab the window when the old focus behaviour is asked for.
                "focusGameView": crate::discovery::focus_nudges_enabled(),
            });
            play::run("play", payload, &ctx).await
        }
        Command::Stop => play::run("stop", serde_json::json!({}), &ctx).await,
        Command::Pause => play::run("pause", serde_json::json!({}), &ctx).await,
        Command::Compile { no_wait } => compile::run(no_wait, &ctx).await,
        Command::Scene { action } => scene::run(action, &ctx).await,
        Command::Files { action } => files::run(action, &ctx).await,
        Command::Screenshot {
            view,
            width,
            height,
            output,
            base64,
        } => screenshot::run(&view, width, height, output, base64, &ctx).await,
        Command::Record { action } => record::run(action, &ctx).await,
        Command::Logs { action, args } => logs::run(action, args, &ctx).await,
        Command::Log { action, args } => logs::run(action, args, &ctx).await,
        Command::RunTests { mode, filter } => tests::run(&mode, filter, &ctx).await,
        Command::Exec { action } => match action {
            ExecAction::List => exec::list(&ctx).await,
            ExecAction::Run {
                name,
                params,
                record,
                record_view,
                record_max_edge,
                record_fps,
                record_bitrate_kbps,
                record_overwrite,
                record_lead,
                record_tail,
            } => {
                let recording = record.map(|path| exec::RecordingOptions {
                    path,
                    view: record_view,
                    max_edge: record_max_edge,
                    fps: record_fps,
                    bitrate_kbps: record_bitrate_kbps,
                    overwrite: record_overwrite,
                    lead: record_lead,
                    tail: record_tail,
                });
                exec::run(&name, params, recording, &ctx).await
            }
        },
        Command::Script { action } => script::run(action, &ctx).await,
        Command::Vcs { action } => vcs::run(action, &ctx).await,
        Command::Object { action } => object::run(action, &ctx).await,
        Command::Asset { action } => asset::run(action, &ctx).await,
        Command::Shader { action } => shader::run(action, &ctx).await,
        Command::HotReload { action } => hot_reload::run(action, &ctx).await,
        Command::Frame { action } => match action {
            FrameAction::Capture { out } => frame::capture(out, &ctx).await,
        },
        Command::Settings { action } => settings::run(action, &ctx).await,
        Command::Material { action } => material::run(action, &ctx).await,
        Command::Prefab { action } => prefab::run(action, &ctx).await,
        Command::Packages { action } => packages::run(action, &ctx).await,
        Command::Build { action } => build::run(action, &ctx).await,
        Command::Profiler { action } => profiler::run(action, &ctx).await,
        Command::Profile { seconds, mode } => profile::run(seconds, mode, &ctx).await,
        Command::References { action } => references::run(action, &ctx).await,
        Command::Transform { action } => transform::run(action, &ctx).await,
        Command::Spatial { action } => spatial::run(action, &ctx).await,
        Command::View { action } => view::run(action, &ctx).await,
        Command::Ui { action } => ui::run(action, &ctx).await,
    }
}

#[cfg(test)]
mod output_path_tests {
    use super::caller_relative_path;

    #[test]
    fn relative_output_paths_resolve_against_the_callers_directory() {
        let cwd = std::env::current_dir().unwrap();
        let resolved = caller_relative_path("captures/frame.json");
        assert!(std::path::Path::new(&resolved).is_absolute());
        assert!(resolved.starts_with(&cwd.to_string_lossy().replace('\\', "/")));
        assert!(resolved.ends_with("captures/frame.json"));
    }

    #[test]
    fn absolute_output_paths_are_left_alone() {
        let absolute = if cfg!(windows) { "C:/tmp/frame.json" } else { "/tmp/frame.json" };
        assert_eq!(caller_relative_path(absolute), absolute);
    }
}
