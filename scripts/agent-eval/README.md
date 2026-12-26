# Agent-in-the-loop CLI evaluation

UCP's primary users are AI agents, not the humans behind them. So interactive/CLI features are
validated the way an agent will actually consume them: a **weak, cheap model** drives the new surface
from nothing but the CLI's own `--help`, given a **deliberately terse, outcome-only task**. Wherever
it stumbles — repeated `--help` probing, guessed/misused flags, wrong addressing, dead-ends, giving up
— that is a documentation or ergonomics defect, surfaced cheaply before it reaches a frontier agent.

This is the standard validation step for any new/changed `ucp` command, flag, output shape, or
skill/docstring.

## Run it

```pwsh
./scripts/agent-eval/run-eval.ps1 -TaskFile scripts/agent-eval/tasks/arrange-and-inspect.md -Name arrange
```

The runner: ensures the live editor + **local** bridge are up, hands the task to the model
(`opencode run -m opencode/deepseek-v4-flash-free --dir sandbox`), and captures the transcript, the
`ucp` command sequence, and before/after scene snapshots under `runs/<name>-<stamp>/` (gitignored).

- **Sandbox / model constraints:** `sandbox/AGENTS.md` (intentionally minimal — tests whether
  `--help` alone is self-sufficient).
- **Tasks:** `tasks/*.md`.
- **Default model:** a free weak one on purpose (`deepseek-v4-flash-free`, `mimo-v2.5-free`). Strong
  models paper over doc gaps; weak ones expose them.

## Procedure

1. Build the surface with honest, non-exhaustive docstrings (don't over-polish docs up front).
2. Stand up a live editor with the local bridge embedded.
3. Hand a terse, outcome-only task to a weak model; sandbox it to `ucp` only.
4. Read the **trace**, not just the outcome.
5. Fix docstrings/ergonomics/missing-commands, then **re-run the same task** to confirm.
6. Record durable lessons below.

## Recorded pitfalls (from real runs)

First in-scene-authoring eval (`deepseek-v4-flash-free`, "arrange three pillars") — each became a fix:

1. **Every "create a thing in the scene" workflow needs a one-call primitive/builder.** The model
   could not make a cube: `object create` only made empty GameObjects, so it hand-added
   MeshFilter+MeshRenderer+Collider and could not reference the built-in mesh over the CLI. Fix:
   `ucp object create --primitive`. Expose the intent ("a cube"), not just the parts.
2. **Never terminate the editor with an OS window-close (WM_CLOSE).** On a dirty scene it raises
   Unity's native save-on-quit dialog, which hangs the main thread and the bridge. Use the in-editor
   `editor/quit` (`EditorApplication.Exit(0)`, prompt-free); else force-kill. Recovery must never risk
   another modal.
3. **`ucp exec` / user IUCPScript code bypasses `EditorModalGuard`.** A script that calls
   `SaveScene()` on an untitled scene (or any DisplayDialog/file panel) hangs the bridge. `--timeout`
   protects the CLI, not the editor. Exec scripts must be modal-safe; force-close is the recovery.
4. **`opencode run` with stdout redirected only flushes summary lines.** The real command trace is in
   `~/.local/share/opencode/log/opencode.log` (or the sqlite db), filtered to the run window — or use
   a logging `ucp` shim first on PATH.
5. **Do not mutate the bridge package while a live eval runs against it.** It is mounted by symlink;
   editing a controller — or `git commit` rewriting line endings via autocrlf — triggers a Unity
   domain reload mid-run, making the bridge unresponsive and corrupting the eval. Freeze it.
6. **A new flag/command is not enough — it must be discoverable from `--help` alone.** Adding
   `object create --primitive` did not, by itself, change the weak model's behavior: it read the
   help, created empty objects out of habit, then hunted (`grep CreatePrimitive`, `instantiate
   "PrimitiveType.Cube"`) and fell back to an exec script. Weak agents follow habit and the first
   line they read. Mitigations applied: put the right path in the command's one-line summary, add a
   redirecting error on the predictable wrong path (`instantiate "PrimitiveType.X"` → "use
   `--primitive`"), and show it in the skill examples.
7. **Calibrate the probe model — and confirm it actually does agentic tool-use.** Choosing the model
   is as important as the task. Of the free models tried: `deepseek-v4-flash-free` *engages* (runs
   commands) and is excellent at surfacing **missing-capability** gaps (it found the modal hang and
   the primitive gap) — but it is too habit-bound to follow even explicit docs, so it cannot confirm
   a **documentation/ergonomics** fix (it ignored prominent `--primitive` help and a redirecting
   error across two runs). `mimo-v2.5-free` and `north-mini-code-free` barely engaged (~10 log lines,
   zero `ucp` calls — they don't reliably tool-call through opencode). Lesson: use the weak *engaging*
   model to find capability gaps; use a *capable* model to confirm that a doc/ergonomics fix actually
   changes behavior. A model that ignores instructions, or won't tool-call, gives no signal about doc
   quality. Note on this opencode account: the capable models (e.g. `qwen3.6-plus`) require a payment
   method — without one, `opencode run` exits 0 after bootstrap with no model turn (a silent no-op
   that looks like "the agent did nothing"). Probe a model with a trivial prompt first to confirm it
   actually responds before trusting an empty eval result.
8. **Put the canonical blocking recording command in `ucp record --help`.** A local Qwen3.6 video
   eval found the command but first guessed Playwright-shaped flags (`start --length --game-view`).
   Parent help now leads with `record capture --duration ...` and names when to use detached
   `start`/`stop` or event-driven `arm`; new media surfaces cannot assume an established agent habit.
9. **Ask video graders about translation, rotation, and bobbing separately.** Qwen initially called
   visibly rotating collectibles "stationary" because their centers stayed fixed. It identified
   the rotation when asked to compare face orientation and shadows across frames. Avoid a single
   binary "moving or stationary" prompt when validating animation.
10. **Measure token cost, not just success.** The 0.7.1 baseline (Sonnet, 100 `ucp` calls on the
    demo project) spent 455k tokens of CLI output, 419k of them on one `view isolate` without `-o`
    that printed a base64 PNG. Nothing a weak or strong model does will surface that; only the
    per-call tally does. Run every new surface through `token-budget/` before shipping it.

## Token budget comparison (`token-budget/`)

Before/after measurement of what the CLI puts into an agent's context, with the same model and
the same prompt on both sides:

1. Copy `token-budget/shim.env.example` to `token-budget/shim.env` and point `UCP_SHIM_REAL` at
   the binary under test (keep a copy of the old release for the baseline), `UCP_SHIM_LOG` at an
   empty directory per run, and `UCP_PROJECT` at the project.
2. Hand the agent `tasks/long-workflow.md` (or any task) with the instruction to invoke
   `<repo>/scripts/agent-eval/token-budget/ucp` instead of `ucp`. The shim replays stdout/stderr
   unchanged and records each call's args, exit code, wall time, and both streams.
3. `python token-budget/tally.py <log-dir> -v` prints per-call and total tokens (cl100k_base via
   `tiktoken`), the number and cost of `--help` probes, and failed calls. Compare the two runs.
4. `python token-budget/measure.py <ucp.exe> <commands.txt> <out-dir>` runs a fixed list of
   commands (prefix a line with `@json ` to run it both plain and with `--json`) and ranks them by
   output tokens; use it to find the next offender before any agent run.

Results for 0.7.0 -> 0.7.1 are in the changelog.
11. **A tool timeout kills the whole process tree, editor included.** `qa-playground.ps1` caps
    `ucp open` at 30 s and kills it with `Process.Kill(true)`; on Unity 6000.7 that took the
    editor (ucp's child) down mid-import and the slot "failed" with a dead editor and no error
    in its log. Since 0.7.2 `ucp open` launches the editor through an intermediary so it is never
    in ucp's tree; when an editor vanishes with exit code 1 and a short log, suspect the caller's
    kill before Unity.

