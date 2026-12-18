# End-to-End CUA Workflow Comparison: Freefall vs. Opensky vs. OpenSkydive vs. Jarvis CUA

| Dimension | Freefall (`walidboulanouar/freefall`) | Opensky (`saadkamal/opensky`) | OpenSkydive (`wr-web/openskydive`) | Jarvis CUA (Our Rust + GPUI Stack) |
|---|---|---|---|---|
| **Process Architecture** | Python Brain + Swift/Rust Client over v1 WebSocket | Electron App + native OS helpers (`xdotool`, AT-SPI) | Electron HUD + Python Daemon + Inference Gateway | **Single native Rust binary** (`jarvis-core` + `brain` + `platform` + GPUI) |
| **Zero-LLM Fast Path** | Instant English grammar (~1 ms) | Local shortcuts + `xdg-open` + active-window AT-SPI (~20 ms) | L0 bypass (app launch, window focus, scroll, shortcuts <50 ms) | Instant commands + `open` (`xdg-open`) + `focus "Window"` (<5 ms) |
| **Grounding & Precision** | Frame + AX element table (`#N`) + optional Dexter pointer | Active-window AT-SPI + `point`/`label` visual check | Exact-label anchor + **zoom-in high-res crop** grounder | 1280×720 JPEG + GBNF `json_schema` + open-window titles (0–2 px error in local testing) |
| **Multi-Turn Memory & Recovery** | 6-clock telemetry + `step_done`/`replan` decider | Fresh post-action screenshot + Action Review modal | **Stateful RadixAttention KV prefix** + **unchanged-screen guard** + repeat-loop guard | **Upgraded:** Unchanged-screen feedback + anti-loop click guard + persistent keep-alive HTTP + JSONL traces |
| **Voice / STT** | 24 kHz PCM16 streaming + VAD + Realtime WS | Local Whisper (`base`/`small`) + early transcription during pause | Local CPU `sherpa-onnx` SenseVoice-Small (0 VRAM, ~80 ms) + Silero VAD + voice stop words | Any STT you configure: an HTTP endpoint (`stt.url`, local or cloud) or any CLI (`stt.command`), checked with a real test clip by `doctor` |
| **Safety & Kill-Switch** | 3-tier Safety Gate + Private `FrameGuard` + `Esc×2` | Control guard + `PRIVATE` regex + `Allow once` review | 2-tier safety + `WH_MOUSE_LL` mouse takeover + `Esc×2` | Layered Safety Gate + `FrameGuard` + customizable **XInput2 `M4`** kill-switch + `Esc×2` fallback |
| **Automated Eval & Self-Iteration** | Scripted fake brain + replay/bench | Benchmark JSONL + synthetic speech tests | Virtual 5-app desktop + GRPO / synthetic UI training | **`./scripts/e2e.sh`** (proptest + randomized VLM layouts) + **`scripts/task_loop.py`** (trace-reading self-iterating task runner) |

## Key Takeaways Applied to Jarvis CUA
1. **Unchanged-screen detection after every turn** (from OpenSkydive): Immediately tells the brain VLM when a click didn't change the screen, cutting wasted turns in half.
2. **Persistent HTTP keep-alive client** (from OpenSkydive): Eliminates per-turn connection overhead to the brain endpoint.
3. **Structured JSONL trace logging + headless `--run` CLI** (from Freefall + OpenSkydive): Enables automated trace analysis, regression testing, and self-iterating task loops (`scripts/task_loop.py`).
4. **Next future high-ROI upgrades:** (a) AT-SPI2 local button matching before VLM calls (Opensky), (b) Zoom-in crop grounding for tiny 8px links (OpenSkydive), (c) Local CPU `sherpa-onnx` SenseVoice-Small for ~80 ms 0-VRAM STT (OpenSkydive).
