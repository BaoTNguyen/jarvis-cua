# Jarvis CUA — Agent Operating Guide (`AGENTS.md`)

This repository is a 100% Rust voice-first Computer Use Agent (`jarvis-mcp` + `jarvis-live`) with a cross-platform native desktop UI (`eframe`/`egui`) and a silent-voice, anti-reward-hacking self-improvement harness.

## Quick Commands for Agents

- **Verify build & unit/property tests:**
  ```bash
  cargo test --workspace && cargo build -p jarvis-live -p jarvis-mcp --release
  ```
- **Probe configured model slots:**
  ```bash
  jarvis-live doctor
  ```
- **Run a silent-voice E2E test (inaudible PipeWire/PulseAudio null-sink + isolated Xephyr):**
  ```bash
  jarvis-live harness \
    --task "Open Wikipedia and search for Rust programming language" \
    --speech-profile stutter \
    --min-screen-changes 1
  ```
  - Speech profiles: `clean`, `natural` (default), `stutter` (fillers + word repetition + 920ms VAD-splitting pause), `noisy_room` (room floor + <50ms click spikes + reverb).
  - Never weaken `--min-screen-changes` or `--max-wer` to make a failing scenario pass.
- **Inspect finalized episodes, failure codes, and flame graph bottlenecks (JSON):**
  ```bash
  jarvis-live runs list --limit 10
  jarvis-live runs show <run_id>
  ```
  *(In-progress live sessions have a `.in_progress` marker and are excluded until finalized.)*
- **Run the self-improvement loop (you are the fixer, no headless mode needed):**
  ```bash
  python3 harness/self_improve.py start     # baseline + feedback.md
  # edit crates/ to fix what feedback.md reports
  python3 harness/self_improve.py submit    # kept if the score rises, reverted (with reason) otherwise
  python3 harness/self_improve.py finish    # proof report + regressions vs the previous session
  ```
  - Full runbook: `.agents/skills/jarvis-self-improve/SKILL.md`. Unattended: `self_improve.py run --fixer-cmd '...'`.
  - Never edit `harness/` or `crates/live/src/harness.rs` during a session; the gate reverts the whole patch.
  - Loop self-check (no models needed): `python3 harness/test_self_improve.py`
- **Launch the native desktop UI for the user (zero flags):**
  ```bash
  jarvis-live
  ```
- **Install on PATH + Desktop App Launcher (Linux/macOS/Windows):**
  - Linux / macOS: `./scripts/install.sh` (pass `--autostart` on Linux for login autostart)
  - Windows: `powershell -ExecutionPolicy Bypass -File scripts/install.ps1`
- **Register `jarvis-mcp` in an MCP client:**
  ```bash
  jarvis-live mcp-config
  ```

## Key Source Locations
- `crates/live/src/duplex.rs` — Live coordinator state machine, VAD/HPF/STT pipeline, L0 reflex, lazy episode splitting.
- `crates/live/src/native_ui.rs` — Cross-platform native `eframe`/`egui` Control Panel (`Live` + `History` tabs + GPU flame graph).
- `crates/live/src/voice_sim.rs` — Silent PulseAudio/PipeWire null-sink + realistic disfluent TTS + pluggable neural TTS.
- `crates/live/src/harness.rs` — Anti-reward-hacking verifier & structured failure diagnostician (`diagnosis.json`).
- `crates/live/src/runs_store.rs` — Shared `runs/` episode index for the native UI, HTTP `/api/runs`, and `jarvis-live runs` CLI.
- `crates/live/src/flamegraph.rs` — Span recorder, HTML/SVG/PNG flame graphs, Perfetto JSON, and `task_replay.mp4` / `contact_sheet.png`.
- `harness/self_improve.py` & `harness/scenarios.json` — Automated self-improvement loop orchestrator & scenario suite.
