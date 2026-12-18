---
name: jarvis-self-improve
description: >-
  Run the Jarvis CUA self-improvement loop from your own session: evaluate the harness scenarios,
  read the feedback packet, fix the code, and submit the fix to a gate that keeps it only if the
  on-screen ground truth and timing get better. Use when asked to improve task accuracy or speed,
  fix failing harness scenarios, or "run the self-improve loop".
---

# Jarvis self-improvement loop (interactive)

You are the fixer. The loop measures; you edit. Nothing needs to run headless.

```bash
python3 harness/self_improve.py start            # baseline eval + feedback packet (≈ minutes: real runs)
#   read the feedback.md it prints, then edit crates/ however you normally work
python3 harness/self_improve.py submit           # gate: kept, or reverted with the reason
python3 harness/self_improve.py status           # where the session stands
python3 harness/self_improve.py finish           # proof report + cross-session regressions
```

Exit codes: `0` everything passes (session closed), `1` still failing (read the new feedback.md),
`2` nothing to do (no edits to submit, or a session already active),
`3` environment not ready: a model slot failed its real test request in `jarvis-live doctor`. Nothing was evaluated or
changed; fix the service, not the code, then rerun the same command.

Faster iterations: `start --scenario-id <id> --repeats 1` (held-out scenarios still run; add
`--no-holdout` only for quick local iteration, never for the final check).

## Rules the gate enforces (don't fight them)
- Never edit `harness/` or `crates/live/src/harness.rs`. Any submit touching them is reverted whole.
- `submit` runs `cargo test --workspace` and the build; a red build reverts your edits.
- A patch is kept only if total pass rate rises, or stays equal and median wall time drops.
- Held-out scenarios count toward success, but their details are hidden. Fix causes, not symptoms.
- Ground truth is read by the harness from the X server after the run (window titles), plus
  latency budgets. Claiming `done`, or printing `SENT`/`SCREEN_CHANGED`, proves nothing.

## Reading feedback
Each failing scenario lists failure codes across repeats, one run in detail (STT transcript, turns,
the tail of `duplex_stderr.log`, slowest stages), and hints at files. Runs live in
`runs/<session>/<label>/<scenario>/run_N/` with `frames/`, `contact_sheet.png`, `task_replay.mp4`,
`flamegraph.html`, `ground_truth.json`. If a previous attempt was rejected, the packet shows why
and the reverted diff.

## Unattended
`python3 harness/self_improve.py run --max-iters 5 --fixer-cmd '<agent cmd using {prompt_file}>'`
runs the same loop with no one watching (e.g. `claude -p "$(cat {prompt_file})" --permission-mode acceptEdits`).
