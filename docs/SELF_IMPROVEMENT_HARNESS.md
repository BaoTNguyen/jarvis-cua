# Jarvis CUA Self-Improvement Harness

This harness closes the gap between background evals and live voice-driven computer use — without ever playing audio through your speakers or touching your foreground desktop.

## Why Background Evals Passed While Live Voice Failed

A critical audit of the original `jarvis-live eval --suite` revealed four structural blind spots:

1. **Single-turn static-image theater:** `workflow_1`..`workflow_10` only sent one VLM prompt against a blank Xephyr frame, never executed any command, and checked only that `commands` was non-empty.
2. **Silent-pass cheating (`unwrap_or(true)`):** GLiNER intent & mid-task routing checks returned `true` whenever GLiNER failed or was unreachable; `run_eval` accepted a bare `done` claim with zero executed actions.
3. **`duplex.rs` was never tested end-to-end:** Over 2,600 lines of live-only logic (PulseAudio capture, 120 Hz HPF, 1.0s ambient calibration, VAD, noise gate, STT, L0 reflex, mid-task barge-in, `infer_target_window` focus-lock, auto-zoom) were completely bypassed by `eval.rs`.
4. **No visual/timing proof bundles:** Runs did not save per-turn frames, replay videos, contact sheets, or standalone PNG flame graphs.

## Architecture

### 1. Silent Virtual-Audio Voice Injection (`crates/live/src/voice_sim.rs`)
- Creates a leased, **100% silent** PulseAudio/PipeWire null-sink (`pactl load-module module-null-sink`) and automatically unloads it on drop.
- Synthesizes real spoken English WAVs via `ffmpeg`'s built-in `flite` TTS (`slt`, `rms`, `awb`, `kal16`) with optional low-level pink room noise (`anoisesrc`).
- Routes `jarvis-live duplex --background --audio-device <sink>.monitor` so the **exact live audio -> HPF -> 1.0s room calibration -> VAD -> noise gate -> STT -> L0/System 1/System 2 -> Xephyr** pipeline runs completely silently in the background.
- Supports timed **mid-task barge-in** utterances (`--barge-in` + `--barge-in-delay-secs`).

### 2. Anti-Reward-Hacking Verifier & Diagnostician (`crates/live/src/harness.rs`)
- Never accepts `done_claimed` alone: requires real `SCREEN_CHANGED: true` transitions (`--min-screen-changes`), zero `LOOP_DETECTED` stalls, STT Word Error Rate below `--max-wer`, and external ground-truth checks: `--verify-window-title` (terms joined by `&&` that must all appear in one window title on the *final* screen, read by the harness itself from the X server after the agent exits; the harness creates the virtual display and passes it down via `JARVIS_BG_XDISPLAY`, so this evidence never comes from code a fixer can edit), `--verify-file-exists`, `--verify-act-contains`, and the `--max-wall-ms` latency budget. Note `--verify-act-contains SENT:` alone proves nothing: `SENT` only means input reached the OS, even when the screen stayed black.
- Emits `diagnosis.json` with structured failure codes (`VAD_NOT_TRIGGERED`, `STT_EMPTY_OR_CRASHED`, `STT_HIGH_WER`, `INSUFFICIENT_SCREEN_CHANGES`, `LOOP_DETECTED`, `ACT_ERRORS`, `LATENCY_BUDGET_EXCEEDED`) and exact code pointers.

### 3. Visual & Timing Proof Bundle (`crates/live/src/flamegraph.rs`)
Every harness run automatically outputs:
- `frames/turn_001.jpg`, ... — per-turn screenshots
- `contact_sheet.png` — labeled multi-turn keyframe grid
- `task_replay.mp4` — H.264 video replay of the task being performed
- `flamegraph.png` + `flamegraph.svg` + `flamegraph.html` + `trace_perfetto.json` — stage-by-stage timing breakdown

## Usage

### Run a Single Silent-Voice Harness Scenario
```bash
cargo build -p jarvis-live -p jarvis-mcp --release

./target/release/jarvis-live harness \
  --task "Open Wikipedia and search for Rust programming language" \
  --voice slt \
  --ambient-noise 0.003 \
  --min-screen-changes 1 \
  --max-wer 0.45
```

### Run the Automated Self-Improvement Loop (`test -> diagnose -> fix -> rebuild -> retest`)
Step by step, from any agent session, IDE, or by hand:
```bash
python3 harness/self_improve.py start --scenario-id silent_voice_wikipedia_search
# read the printed feedback.md, fix crates/
python3 harness/self_improve.py submit      # repeat edit -> submit until ALL SCENARIOS PASSED
python3 harness/self_improve.py finish      # or stop early; writes proof_report.md
```
`status` shows the active session. Exit codes: 0 all pass, 1 still failing, 2 nothing to do, 3 environment not ready (before every evaluation the loop runs `jarvis-live doctor`, which sends one real request to every configured model slot, whether it is a local endpoint, a cloud API or a command; a broken slot stops the loop instead of being scored as agent failures).

Unattended, with a CLI agent as the fixer:
```bash
python3 harness/self_improve.py run \
  --scenario-id silent_voice_wikipedia_search \
  --max-iters 5 --repeats 3 \
  --fixer-cmd 'claude -p "$(cat {prompt_file})" --permission-mode acceptEdits'
```
(The old flags-only form still means `run`.)

How the loop decides what to keep (no git required):
- **Repeats, not one lucky run.** Each scenario runs `--repeats` times (default 3) and must reach `--min-pass-rate` (default 1.0).
- **Snapshot + gate.** `crates/`, `harness/`, `Cargo.toml` and `Cargo.lock` are snapshotted before every fix. The patch is reverted if it touches the grader (`harness/`, `crates/live/src/harness.rs`), breaks `cargo test`/build, or lowers the score (total pass rate, then median wall time). The rejected diff and the reason go into the next feedback packet.
- **Held-out scenarios** (`"holdout": true` in `scenarios.json`) run every evaluation and count toward success, but their details never reach the fixer, so it can't tune to them. They run even with `--scenario-id`; skip them with `--no-holdout`.
- **History.** Every evaluation is appended to `runs/self_improve_history.jsonl`; pass-rate drops and >20% slowdowns versus the previous session are printed as `REGRESSION` and listed in `proof_report.md`.
- Per-fix artifacts live in `runs/<session>/fix_N/`: `feedback.md`, `fixer.patch`, `snapshot/`.

Self-check for the loop's gates (no models, Xephyr or audio needed): `python3 harness/test_self_improve.py`.
