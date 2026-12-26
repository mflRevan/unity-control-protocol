# PROJECT.md - Unity Control Protocol Architecture And Principles

This document captures the current architectural shape of the repository and the general engineering principles that should guide future development.

It is intentionally not a low-level rulebook. The goal is to preserve clarity, scalability, and maintainability as the CLI and Unity bridge continue to grow.

It is grounded in the current implementation in `cli/` and `unity-package/com.ucp.bridge/`.

## Scope

UCP is built from four main layers:

- a Rust CLI in `cli/`
- a Unity Editor bridge package in `unity-package/com.ucp.bridge/`
- an npm distribution wrapper in `npm/`
- documentation and website content in `docs/`, `website/`, and `skills/`

The core product is the CLI plus the Unity bridge. The other layers exist to package, distribute, and explain that system.

## Current Architecture

At a high level, the system works like this:

1. The CLI parses user intent and global runtime options.
2. Command modules resolve project context and bridge readiness.
3. The Rust client communicates with the bridge over localhost WebSocket using JSON-RPC.
4. The Unity bridge routes RPC methods into editor-side controllers.
5. Controllers translate protocol requests into Unity Editor operations and structured responses.
6. The CLI renders the result either for humans or for machine consumption.

That flow should remain easy to follow. Future work should preserve a clear separation between:

- command orchestration
- transport and lifecycle management
- protocol definition
- Unity-side execution
- presentation and documentation

## Unity Interaction Lifecycle Policy

Unity automation is only polished when a command leaves the editor genuinely ready for the next step. In practice, many Unity APIs return before the editor has finished import, metadata generation, serialization, compilation, or domain reload work.

UCP therefore treats Unity-facing commands as lifecycle categories, not just RPC calls:

- **Read-only inspection**: queries such as status, reads, search, snapshots, and logs. These do not wait after the call.
- **Editor-settle mutations**: scene/object/material/prefab/settings/file/asset operations that can trigger asset refresh, metadata writes, serialization, or other editor background work. These must wait for the editor to settle before reporting success.
- **Restart-then-settle mutations**: compile-heavy or package-heavy operations that can restart the bridge or trigger a domain reload, such as package changes, explicit recompilation, scripting-define changes, and build-target switches. These must survive bridge restart and then wait for editor settle.
- **Custom confirmation flows**: commands whose completion is defined by a domain-specific signal rather than generic editor settle, such as play-mode entry confirmation, test-run notifications, or build completion reports.

This policy is a core architectural rule, not a UX nicety. A mutating command should not claim success while Unity still has deferred catch-up work that will only surface later when the editor regains focus.

The same policy now also distinguishes between scene-editing mutations and scene-disruptive mutations:

- **Scene-editing mutations**: object, prefab, and scene-lighting operations can intentionally leave the active scene dirty. These surfaces should expose an explicit `--save` option rather than silently persisting scene changes.
- **Scene-disruptive mutations**: commands that can close the editor, switch scenes, enter play mode, trigger recompilation/domain reloads, or kick off package/build-target/define refresh flows must preflight the active scene first. If the active scene is dirty, they either save it through the bridge's modal-safe path (`play`, `scene load`: a dirty untitled scene is discarded unless `--keep-untitled`) or fail with a concise scene-change summary (`compile`, `close`, `restart`, package and build-target changes, and every command run with `--no-save`). Unity's native save dialog is never allowed to appear; `close --discard-changes` is the explicit way past it.

The editor launch policy is part of the same contract. One CLI invocation launches at most one editor, and never after it has attached to one: a command bound to an editor that exits fails with "the editor exited" rather than starting another (a stray `logs --follow` used to relaunch a crashed editor forever). Launches are also refused while Unity holds the project's `Temp/UnityLockfile`, and automatic launches pause for two minutes after an editor ucp started died young; `ucp open` is the explicit override. Editors started by Unity Hub (`-projectPath` or `-createProject`), by file association, or by hand are discovered and adopted, with `editor logs` falling back to Unity's per-user `Editor.log`. ucp never brings the Unity window to the foreground (`UCP_FOCUS_EDITOR=1` restores the old nudge); the bridge keeps an unfocused editor processing by queueing player-loop updates while work is pending, and `play` switches the Game views to "Play Unfocused" for the session (`GameViewFocusGuard`) because Unity's default focuses the view and thereby the window.

That separation is a core operability contract for autonomous Unity work: edits may stay unsaved by default, but disruptive transitions must never surprise the user with an unmanaged modal.

The editor is launched outside ucp's own process tree: `open` re-executes ucp with the hidden
`__spawn-detached` subcommand, which spawns Unity and exits, so the editor's parent is gone
before `open` returns. A harness timeout or tool kill that takes down ucp's tree (`Process.Kill(true)`,
`taskkill /T`, a Bash tool's timeout) therefore never kills the editor; the launched pid is still
recorded in `.ucp/editor-session.json` and attributed to ucp.

## Repository Shape

The current repository has a clear top-level split:

- `cli/` contains the Rust command-line product.
- `unity-package/com.ucp.bridge/` contains the Unity bridge package.
- `npm/` packages the released CLI and bridge payload for JavaScript users.
- `docs/`, `website/`, and `skills/` describe and expose the system externally.
- `scripts/` and `version.json` support release and metadata consistency.

This separation is useful and should be preserved. Code should generally evolve deeper within the right layer rather than by adding new cross-cutting entrypoints or parallel structures.

## Source Of Truth

Some parts of the repository are foundational and should stay aligned:

- `version.json` is the source of truth for release and protocol metadata.
- `scripts/sync-version.mjs` exists to propagate that metadata consistently.
- `scripts/validate-release.ps1` is the shared validation entrypoint for local release preflight and GitHub Actions gating.
- `scripts/unity-version-matrix.ps1` is the canonical Unity compatibility harness for Unity 6 slot coverage (`6000.0` through `6000.7`) with explicit fallback and skip reporting.
- `skills/*/SKILL.md` is the hand-written ground truth for every agent skill: the omni skill plus one
  focused skill per command surface. `scripts/sync-skills.mjs` validates their Agent Skills
  frontmatter, stamps `metadata.version`, mirrors the surface skills into the `ucp-surfaces`
  Claude Code plugin, writes that plugin's manifest version, and emits `skills/index.json`; the
  website serves them raw and renders them from the same files. Never edit the plugin mirror.
- `website/scripts/sync-content.mjs` derives the whole website from `docs/`, `skills/`, and
  `version.json`: the navigation table inside it is the single list of documentation pages, and
  it writes the SPA manifest (`website/.generated/content.json`, untracked) plus the agent
  surface under `website/public` (`docs/<route>.md`, `skills/<name>.md`, `skills/index.json`,
  `skills/index.md`, `llms.txt`, `llms-full.txt`, `index.md`, `sitemap.xml`). Adding a doc page
  means adding one row there; the SPA fetches the same raw files agents read.
- `.claude-plugin/plugin.json` and `.claude-plugin/marketplace.json` define the Claude Code marketplace-facing wrapper for the base skill.
- the CLI and bridge must remain aligned on protocol version and compatibility expectations.
- repo-level docs should reflect the implemented system, not an aspirational redesign.

## Engineering Principles

### 1. Preserve strong boundaries

The project scales best when each layer has a clear responsibility.

- The CLI should remain the user-facing orchestration layer.
- Transport and lifecycle behavior should stay centralized rather than being reimplemented in individual commands.
- The Unity package should remain the editor-execution layer.
- Docs and packaging should describe and distribute the product, not reshape its runtime behavior.

Good changes strengthen those boundaries. Fragile changes usually blur them.

### 2. Prefer coherent extension over structural expansion

As the command surface grows, maintainability depends more on coherence than on novelty.

- Prefer extending an existing domain before creating a new top-level abstraction.
- Prefer evolving the current command and controller families before introducing parallel patterns.
- Prefer local improvements in the correct layer over broad rewrites that spread responsibility.

New concepts should only be introduced when the current structure is no longer carrying its weight.

### 3. Keep data flow explicit

This codebase works best when runtime behavior is easy to trace.

- Inputs should be validated near the boundary where they enter the system.
- Context should be passed clearly, not hidden behind ambient state.
- Protocol shapes should be deliberate, stable, and understandable.
- Error paths should remain meaningful enough to debug real automation failures quickly.

This is especially important here because UCP spans a native CLI, a network transport, and Unity Editor internals.

### 4. Optimize for operational clarity

UCP is not just a library; it is a workflow tool used by humans, scripts, and agents.

That means maintainability includes:

- predictable lifecycle behavior
- understandable output
- consistent protocol behavior
- clear recovery when Unity, the bridge, or a project is in a bad state

Features that make the system more powerful but harder to operate should be treated carefully.

For Unity-facing mutations, operational clarity specifically means:

- the command chooses the correct lifecycle category up front
- post-action waits stay centralized instead of being reimplemented ad hoc
- the CLI reports success only after the category's readiness guarantee is satisfied
- future commands extend the same lifecycle framework instead of inventing local exceptions

### 5. Favor stable internal conventions over cleverness

The codebase already benefits from recurring patterns in both the Rust CLI and the Unity bridge. Future work should continue that direction.

In practice this means:

- readable module ownership
- unsurprising naming
- straightforward request and response shaping
- localized helpers instead of hidden magic
- explicit tradeoffs when something more complex is truly necessary

The standard to aim for is not minimal code. It is code that remains easy to extend correctly months later.

### 6. Respect the strengths of the tech stack

Each part of the stack suggests a natural style.

- In Rust, lean toward explicit types, clear ownership, and focused modules.
- In the CLI layer, keep user intent, lifecycle handling, transport, and presentation conceptually separate.
- In Unity Editor code, respect editor semantics, serialization pathways, and assembly boundaries.
- In bridge code, prefer simple and robust protocol behavior over overly abstract frameworks.

The goal is not purity for its own sake. The goal is to use each layer in a way that remains maintainable under growth.

### 7. Treat documentation as part of the architecture

In this repository, documentation is not just explanatory text. It is part of the maintenance surface.

- `README.md` explains the product and workflow.
- `PROJECT.md` explains architectural direction.
- `CONTRIBUTING.md` explains contribution expectations.
- docs and skills explain the public surface.

When the system changes materially, these documents should change with it so future work continues from reality rather than stale assumptions.

## Technology-Oriented Guidance

### Rust CLI

The Rust CLI should continue to emphasize:

- small command-oriented modules
- centralized lifecycle and bridge readiness handling
- mutating commands that leave the Unity editor settled before they report success
- a shared lifecycle-policy layer that classifies Unity mutations into read-only, settle, restart-then-settle, or custom-confirmation flows
- explicit protocol interactions
- predictable user and JSON output
- errors that are useful in automation contexts

The CLI is the orchestration layer. It should remain easy to reason about even as the command surface expands.

The CLI prints the bridge's editor-state summary once per command (`editor_state.rs`) and uses the
handshake heartbeat to detect a blocked main thread before sending a request; only dialogs it
recognises by title are answered automatically, everything else fails fast and names the dialog.

Output is a token budget (0.7.1): the default text mode prints one line per fact with the handle
the next command needs (`Name #id`, a path), rounds numbers, implies defaults (active, `Untagged`,
`Default` layer, built-in modules, package shaders) and keeps deeper detail one flag away
(`--json`, `--depth`, `--all`, `--full`). `--json` is compact unless `UCP_JSON_PRETTY=1`. Shared
renderers live in `commands/text.rs`; progress notices use `output::delayed_notice` so they only
print when a wait exceeds 1.5 s; no command writes an image or other blob to stdout unless asked
with `--base64` (`commands::default_capture_path` picks `.ucp/captures/<kind>-<time>.png`).
Subcommand help hides the global options (`hide = true`), which `GLOBAL_OPTIONS_HELP` lists once
at the root. Measure any new surface with `scripts/agent-eval/token-budget/` before shipping it.

### Unity Bridge

The Unity package should continue to emphasize:

- a clear editor-only execution boundary
- domain-oriented controller organization
- simple RPC routing
- explicit request parsing and response shaping
- compatibility with normal Unity editor behavior
- every main-thread response carries `EditorStateSummary` (mode, scene dirtiness, console
  counts, conditional flags); it must stay O(1), allocation-light, and exception-free, and the
  off-thread handshake carries the main-thread heartbeat instead of touching editor APIs
- object identity goes through `UnityObjectCompat` only: ids are `long` on the wire, backed by
  32-bit instance ids up to 6000.4 and 64-bit `EntityId` from 6000.5, and nothing outside that
  class may call `GetInstanceID()` or truncate an id to `int`

- deferred main-thread work goes through `Deferred.Run(action, delaySeconds)`, never
  `EditorApplication.delayCall`: delayCall fires after an inspector update, which an unfocused
  idle editor never performs now that ucp does not raise the window, so a quit or a recording
  queued that way waits for a mouse move. `Deferred` runs on `EditorApplication.update` and
  queues a player-loop tick so it fires promptly in the background.
- hot reload (`Editor/HotReload/HotReloadController.cs`) is the one place that patches live
  code: it compiles the given files out of process with Unity's bundled Roslyn against the
  loaded assemblies, loads the result as a side assembly, and installs Harmony prefixes
  (emitted with Reflection.Emit) that forward to the new bodies when the instance field layout
  is unchanged. It holds `AssetDatabase.DisallowAutoRefresh` while patches are live, records
  the patched files in `SessionState` so a non-rebuild domain reload (play mode entry) re-applies
  them, and drops them when the script assemblies were rebuilt. The bundled `Editor/Plugins/
  0Harmony.dll` must stay the classic Lib.Harmony 2.2.x build: the 2.3 "fat" builds fail Unity's
  assembly hasher (`Read out of bounds` while hashing type references) and the whole bridge
  then fails to load.

The bridge should stay pragmatic and reliable. It should not become harder to evolve than the editor workflows it is meant to automate.

### Screen Recording

Screen recording is a first-class visual-observation surface beside screenshots and composed views.
The Rust `record` command owns capture/start/stop/status/arm/signal orchestration, while
`RecordingController` owns camera rendering, scheduling, and Unity's native media encoder. Capture
must remain editor-only and must not inject GameObjects, components, or user scripts into a scene.

Agent-facing defaults prioritize small, rapidly decoded clips: 960px longest edge, preserved source
aspect ratio, 15fps, 2Mbps, silent video, and a bounded duration. Final files are published by an
atomic partial-file move. Detached recordings have a safety timeout; event arms survive domain
reloads through `SessionState`; active encoders finalize before reload; Game and Scene views share
the same protocol and result shape.

### UI Toolkit Harness

`ucp ui` is the authoring loop for UI Toolkit documents and stylesheets. The Rust `ui` command
owns argument validation, artifact copying, and the wait-for-notification/`ui/status` recovery
loop; the bridge's `Editor/Ui/` directory owns the rest: `UiLintService` (importer-backed lint),
`UiScenarioLoader`/`UiScenarioApplier` (strict `.ucp-ui.json` fixtures and data binding),
`UiHost` (transient window, geometry sampling, capture), `UiVisualTreeInspector` (bounded
snapshots and the audit), and `UiOperationManager` (queued, ticked render operations).

Keep the harness scene-free: it must never load, modify, or dirty a scene, and it must not leave
windows or render textures behind after success, failure, or a domain reload. Render operations
are asynchronous by design because layout and capture need editor frames; keep that contract and
the 300-second ceiling rather than blocking the RPC handler. Everything under `Editor/Ui/` is
guarded by `UNITY_6000_0_OR_NEWER`; older editors get an explicit unsupported error, not a
compile failure. Scenario schema changes are protocol changes: reject unknown fields, keep the
`set` allowlist small, and report every error with a fixture location.

### Website (`website/`)

React 19, Vite 7, Tailwind v4, shadcn primitives, framer-motion, react-router 7, react-markdown
with shiki highlighting loaded lazily per language. Routes: `/` (landing), `/docs/*` (sidebar,
in-page table of contents, prev/next, copy-as-Markdown and raw links), `/skills` and
`/skills/:name` (catalog and per-skill pages with install snippets per harness), 404. Pages fetch
their Markdown at runtime from `public/`, so the documentation is never bundled into JavaScript;
`vercel.json` serves `.md`, `.txt`, and `skills/index.json` with agent-friendly content types and
CORS. Motion respects `prefers-reduced-motion`; both themes are token-driven in `src/index.css`.

Demonstration media in `public/media` is produced by the CLI against the demo project (below),
never by hand: `ucp screenshot --width 1920 --height 1080`, `ucp view isolate --views
front,right,top --max-edge 900`, `ucp ui screenshot <scenario> --state <state>`, and
`ucp record capture` in play mode, then converted to WebP/VP9 with Pillow and ffmpeg.

### Demo Project (`unity-project-dev/ucp-demo`, untracked)

Unity's Fantasy Kingdom 3D sample (Unity 6000.4) moved from URP to HDRP through UCP itself. The
`Assets/Editor` scripts are `IUCPScript`s driven by `ucp exec run`: `demo-hdrp` (steps
`pipeline`, `materials`, `scene`, `water`; creates the HDRP asset, converts URP materials with
baked mask maps, sets physical light units, TAA, volume profile) and `demo-cinematic` (a smooth
camera path on the main camera for `ucp record`, `preview=<0..1>` for stills). URP-only lit
shader graphs were given an HDRP target by editing the graph JSON; the URP fog feature, the
quality controller, and the sample's project verifier were removed. `Assets/UI/Kingdom` holds
the Treasury UI Toolkit scenario used for the UI demo. `unity-project-dev/ucp-dev` remains the
QA project for the playground and the version matrix; never point either at a real project.

### Packaging And Metadata

Release metadata, package metadata, and protocol metadata should continue to move through a small number of known sources rather than through ad hoc edits across the repo.

Claude Code plugin metadata should also stay version-aligned with the same source of truth so marketplace installs track the same release identity as the CLI, bridge, npm package, docs, and agent skill.

This matters because UCP ships through multiple channels and the cost of drift is high.

### Validation And Release Pipeline

#### Local Validation Commands

```powershell
# CLI compile check and unit tests (76 tests)
cargo test --manifest-path cli\Cargo.toml

# Version metadata sync check
node scripts/sync-version.mjs --check <version>

# Website build validation (sync-content regenerates the agent surface from docs/ and skills/)
Push-Location website; npm run sync-content && npm run lint && npm run build; Pop-Location

# Single-version QA against the dev project (runs all 52 bridge exercise steps)
.\scripts\qa-playground.ps1 -Project unity-project-dev\ucp-dev -TimeoutSeconds 180

# Full Unity compatibility matrix (6000.0 through 6000.7)
.\scripts\unity-version-matrix.ps1 -Project 'unity-project-dev\ucp-dev' `
    -RequestedSlots @('6000.0','6000.1','6000.2','6000.3','6000.4','6000.5','6000.6','6000.7') `
    -TimeoutSeconds 180 -Run

# Shared preflight entrypoint (runs cargo test + version check + website build)
.\scripts\validate-release.ps1 -Version <version>
```

`validate-release.ps1` runs that matrix itself over every slot, so it owns the QA project for
the whole run (one to two hours): it refuses to start while another harness or an editor is on
that project, and nothing else may open or wipe the project meanwhile. One failing step ends a
slot with diagnostics; the harness never relaunches an editor to keep going.

#### Which preflight a release needs

The full preflight (every matrix slot, one to two hours) is for releases that meaningfully
touched the editor-facing surface: bridge controllers or the protocol, the Unity package's
dependencies or assembly layout, Harmony or hot reload, editor lifecycle (launch, dialogs,
domain-reload handling), or a large new command surface that talks to the editor in new ways.
Anything Unity-version-dependent belongs there.

A release that only changes how results are rendered (text and JSON shape, help text, output
trimming, docs, skills) takes the short preflight instead:

```powershell
.\scripts\validate-release.ps1 -Version <version> -SkipUnityMatrix   # cargo test/check, website, version/skills checks
ucp run-tests --mode edit                                            # bridge edit-mode suite in one open editor (ucp-dev or the demo project)
.\scripts\qa-playground.ps1 -Project unity-project-dev\ucp-dev        # optional: one-version QA when a harness-parsed output changed
```

then tag and push. The GitHub Release workflow builds the four binaries, publishes npm, and
runs its own validate job; `gh run watch` confirms it. 0.7.1 (output trimming only) shipped on
the short path; 0.7.0 (hot reload, focus guard, lifecycle) and 0.7.2 (bridge compile-grace
change, lifecycle waits, a new Unity slot) needed the full one.

Adding a Unity slot: install the editor with the standalone Unity CLI
(`%LOCALAPPDATA%\Unity\bin\unity.exe install <version> -y --accept-eula --no-cm`; the Hub's
`-- --headless` commands are gone in Hub 4), add the slot to the defaults in
`unity-version-matrix.ps1` and `validate-release.ps1`, run that slot alone first
(`-RequestedSlots @('<slot>') -Run`) to catch manifest pins and module differences, then the
full matrix. `Update-ManifestForUnityVersion` reads the editor's own built-in package list, so
a new minor usually needs no rule of its own.

#### Unity Compatibility Matrix (`scripts/unity-version-matrix.ps1`)

The matrix runner resolves each requested slot (e.g. `6000.2`) against locally installed Unity editors, preferring the exact minor version, then falling back to the nearest installed same-major editor.

Execution is sequential against a **single canonical dev project** (`unity-project-dev/ucp-dev`):

1. Close any running editor for the project.
2. Backup `Packages/manifest.json`.
3. Sanitize the manifest for the target version (removes modules unavailable in older editors).
4. Delete `Library/` for a clean reimport.
5. Run `scripts/qa-playground.ps1` with `-ForceUnityVersion` and `-SkipInstall`.
6. Restore the original manifest.
7. Close the editor and repeat for the next slot.

Per-slot JSON results are written to `.matrix-results/<slot>.json`. A markdown summary is written to `.matrix-results/summary.md`.

If a requested slot has no compatible installed editor, it is skipped with a warning rather than failing the entire run.

#### QA Harness (`scripts/qa-playground.ps1`)

The QA harness exercises all major bridge command families in sequence:

- **Lifecycle**: open, connect, scene load
- **Object operations**: create, get-children, add-component, set/get-property, remove-component, destroy
- **Prefabs**: create, instantiate, unpack, apply overrides, revert, delete
- **Assets**: search, info, inspect, reimport, delete
- **Materials**: list, info
- **Files**: read, write, search
- **Settings**: get, set
- **Build**: status, set-scenes
- **Logs/observability**: status, filtered tail/search, shader diagnostics, frame capture, profile snapshot, play log-file capture
- **Screenshot**: capture
- **Play mode**: play, pause, stop (with domain-reload resilience)
- **Test runner**: run-tests in edit mode
- **VCS**: status

Each step is tracked in a durable JSON summary file. If the harness crashes mid-run, the partial results survive for investigation.

Key parameters:
- `-Project <path>`: target Unity project
- `-ForceUnityVersion <id>`: override which editor version to use
- `-TimeoutSeconds <n>`: per-command timeout
- `-SkipInstall`: skip bridge installation (bridge already embedded)
- `-SummaryPath <path>`: where to write the JSON summary

#### CLI Dialog Handling

The CLI automatically detects and dismisses Unity startup dialogs during editor launch and bridge wait cycles. Dialog handling is controlled by `--dialog-policy`:

- `ignore` (recommended for automation): dismisses all recognized dialogs with the safest non-destructive button
- `auto`: dismisses dialogs with a balanced preference order
- `recover`: prefers recovery/restore buttons
- `safe-mode`: enters safe mode when offered
- `cancel`: cancels/quits when offered
- `manual`: never auto-dismisses; waits for human interaction

Recognized dialog titles:
- "Opening Project in Non-Matching Editor Installation" → Continue
- "Enter Safe Mode?" → Ignore (policy: ignore) / Enter Safe Mode (policy: safe-mode)
- "Project Upgrade Required" → Confirm
- "Project Downgrade Required" (6000.3+, newer project opened in an older editor) → Continue
- "Auto Graphics API Notice" → OK

Unrecognized dialogs fall through to a generic button preference list that includes: ignore, continue, confirm, skip, ok, yes.

#### Release Flow

1. **Run local Unity matrix** (pre-release, local only — requires Unity installs):
   ```powershell
   .\scripts\unity-version-matrix.ps1 -Project 'unity-project-dev\ucp-dev' `
       -RequestedSlots @('6000.0','6000.1','6000.2','6000.3','6000.4','6000.5','6000.6','6000.7') `
       -TimeoutSeconds 180 -Run
   ```
2. **Bump version**: edit `version.json`, then run `node scripts/sync-version.mjs <new-version>` to propagate to Cargo.toml, npm/package.json, Unity package.json, docs, and skill metadata.
3. **Verify sync**: `node scripts/sync-version.mjs --check <new-version>` must report all files in sync.
4. **Update CHANGELOG.md**: move `[Unreleased]` entries under a dated version heading.
5. **Commit**: `git commit -am "chore(release): prepare <version>"`
6. **Tag**: `git tag v<version>`
7. **Push**: `git push origin main --tags`
8. **GitHub Actions** (`.github/workflows/release.yml`):
   - Runs CI preflight (cargo test, version sync check) — **no Unity matrix on CI**.
   - Builds platform binaries (Linux, macOS, Windows).
   - Creates a GitHub Release with the binaries attached.
   - Publishes the npm package (`@mflrevan/ucp`) to npmjs.
9. **Website** (`.github/workflows/pages.yml`): deploys automatically from `main` on push.

> **Note**: The Unity compatibility matrix is a local-only validation step. It requires physical Unity editor installs and cannot run on GitHub Actions runners. Always run it locally before tagging a release.

#### Cross-Version Compatibility Notes

The bridge package must compile and function correctly across Unity 6.0 through 6.4. Key compatibility considerations:

- `EditorUtility.EntityIdToObject` does not exist in any Unity 6 version; use `EditorUtility.InstanceIDToObject()` via the `UnityObjectCompat` shim.
- `SerializedObject` must always call `.Update()` before reading/writing properties and use `try/finally` for `.Dispose()`. Omitting `.Update()` crashes Unity 6000.4.
- `com.unity.modules.adaptiveperformance` and `com.unity.modules.vectorgraphics` do not exist before Unity 6000.3; the matrix sanitizes these from the manifest for older editors.
- Tests in the test assembly cannot reference `internal` types from the bridge assembly; use `EditorUtility` directly instead of `UnityObjectCompat`.

### Reference Indexing (`cli/src/commands/references/`)

The `ucp references` command family provides high-performance asset reference search entirely from the Rust CLI without requiring an active Unity editor session.

#### Architecture

The feature is split into two layers:

- **Rust engine** (`engine.rs`): parses Unity text-serialized YAML files directly from disk using parallel scanning (rayon), extracting `{fileID, guid, type}` references and building an in-memory reverse-reference index. Two scanning approaches are available:
  - `grep`: fast regex-based extraction (~22ms for 424 files in release). Lower data quality — captures GUIDs and source paths but limited object context.
  - `yaml`: structured document-boundary parsing with two-pass name resolution (~24ms for 424 files in release). Captures source object type, name, property path, and file IDs. Default approach.
- **Bridge fallback** (`ReferenceController.cs`): for projects that use binary serialization, falls back to `AssetDatabase.GetDependencies` plus `SerializedObject` property walking. Requires an active editor connection.

#### Intelligent Output Grouping

Results are grouped and truncated to minimize context bloat, especially important for agent consumers:

- **Pattern detection**: repetitive reference patterns (e.g., 100 MeshRenderers all referencing the same material) are collapsed into `N × Type.property` summaries with sample names
- **File-level aggregation**: references are grouped by source file with per-file pattern summaries and distinct object counts
- **Detail levels**: `--detail summary|normal|verbose` controls output depth:
  - `summary`: file counts + patterns only (264 refs → 189 chars JSON)
  - `normal`: patterns + non-pattern details up to `--max-per-file` limit (264 refs → 499 chars)
  - `verbose`: all individual references, no truncation (264 refs → 1299 chars)
- **Configurable limits**: `--max-files`, `--max-per-file`, `--pattern-threshold`

#### Serialization Requirements

Native Rust indexing requires both:
- **Force Text** serialization (`EditorSettings.asset → m_SerializationMode: 2`)
- **Visible Meta Files** (`VersionControlSettings.asset → m_Mode: Visible Meta Files`)

The CLI auto-detects these settings from disk. If either is missing, it prints a recommendation and falls back to the bridge. `ucp doctor` and `ucp install` both surface these checks.

#### Commands

```
ucp references find --asset <path|guid> [--approach auto|rust-grep|rust-yaml|bridge]
                                        [--detail summary|normal|verbose]
                                        [--max-files 50] [--max-per-file 5]
                                        [--pattern-threshold 3]
ucp references find --object <guid:fileId>
ucp references index build [--approach grep|yaml|auto]
ucp references index status
ucp references index clear
ucp references check
```

#### Data Model

Each reference hit contains: source path, source object type, source object name (when available), source file ID, target GUID, target file ID, and the property path where the reference was found.

Grouped results (`GroupedResults`) add: per-file summaries with pattern detection, top-level cross-file patterns, total/distinct-object counts, and truncation indicators.

The index scans all Unity-serialized file types: `.unity`, `.prefab`, `.mat`, `.asset`, `.controller`, `.anim`, `.overrideController`, `.playable`, `.signal`, `.flare`, `.physicsMaterial`, `.physicMaterial`, `.renderTexture`, `.lighting`, `.giparams`, `.mask`.

#### Performance (424 files, 4377 refs, release build)

- Full index build: grep 22ms, yaml 24ms (parallel via rayon)
- Any find query: ~25ms regardless of result count
- JSON output: 112–1299 chars depending on detail level (vs 50KB+ raw)

#### Lifecycle

Reference queries are **read-only** — no editor mutations, no bridge connection required for the Rust path.

## What To Preserve As The Codebase Grows

As the repository evolves, maintainability depends on preserving a few core qualities:

- a visible architecture with low surprise
- narrow responsibilities per layer
- extension by domain rather than by duplication
- protocol and lifecycle behavior that remain coherent
- documentation that stays synchronized with implementation

If a change adds capability but weakens those qualities, it should be reconsidered or reframed.

## Practical Standard For Future Work

Future work should generally make the repository:

- easier to navigate
- easier to extend in the correct place
- easier to debug in real Unity projects
- easier to review without hidden assumptions

That is the standard this project should optimize for.
