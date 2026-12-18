# Cross-Platform Background Computer Use Plan for Jarvis CUA

Inspired by [`aunysillyme/lean-computer-use`](https://github.com/aunysillyme/lean-computer-use) (`desk`, `desk-read`, `desk-clean`, `desk-reap`), adapted for **100% Rust** across **Linux (X11/Wayland), macOS, and Windows**.

---

## 1. Key Patterns Adopted from `lean-computer-use`

| Pattern in `lean-computer-use` | Why It Matters | How Jarvis CUA Adopts It |
|---|---|---|
| **Cached `(pid, window_id)` binding (`desk`)** | Avoids re-resolving or stealing foreground focus on every call. | `WindowTarget { app_id, pid, start_time, window_id }` bound into `FrameGuard` (already tracks PID reuse!). |
| **Filtered accessibility read + full artifact (`desk-read`)** | Cuts token burn vs. full-screen vision every turn while keeping full evidence on disk; redacts password fields. | New `read "<substring>"` command returning ≤40 redacted lines + saving full tree JSON under `runs/`. |
| **Action chaining + 2-strike retry guard** | Chains deterministic steps in one turn; hard-stops after 2 identical native errors; never replays half-completed mutations. | Add `consecutive_errors` guard in `Engine` + chain execution before re-capturing. |
| **Lease-based process cleanup (`desk-reap`)** | Guarantees zero leaked daemons/virtual displays without ever killing user apps or browsers. | `LeaseManager` in `jarvis-platform` recording `(pid, start_time, cmdline, uid)` + `SIGTERM → 3s → SIGKILL` + `jarvis --reap`. |
| **Ownership-aware app teardown (`desk-clean`)** | Only gently quits apps launched by the run; leaves user's existing apps untouched. | `SessionOwnership { launched_by_run: bool }` on every `BackgroundSession`. |

---

## 2. Three-Tier Cross-Platform Background Architecture

No single OS API gives 100% background compatibility for every app (e.g., Firefox/Electron ignore synthetic X11 `XSendEvent` and Win32 `PostMessage` for security). Jarvis CUA therefore uses a **3-tier capability ladder** behind one `BackgroundSession` trait in `jarvis-core`:

### Tier 1 — Native Accessibility + Direct Window Dispatch (Zero Focus Steal, Lowest Cost)
Best for native apps (calculators, editors, file managers, system settings) where semantic controls work directly:
- **Linux (X11 & Wayland):** `AT-SPI2` over D-Bus (`atspi` crate) for filtered tree reads + semantic actions (`DoAction`, `EditableText`); `XComposite` (`NameWindowPixmap`) or PipeWire `ScreenCast` for occluded window capture.
- **macOS:** `AXUIElementCreateApplication(pid)` + `CGEventPostToPid(pid, event)` (same mechanism as `cua-driver`) + `ScreenCaptureKit` per-window capture.
- **Windows:** `UI Automation` (`IUIAutomation`: `InvokePattern`, `ValuePattern`, `ScrollPattern`) + `PrintWindow(PW_RENDERFULLCONTENT)` / `Windows.Graphics.Capture` per-HWND capture.

### Tier 2 — Isolated Virtual Display / Off-Screen Desktop (100% App Compatibility, Zero User Disruption)
Best for browsers, Electron apps, and any UI needing real pointer hover, drag, scroll, and keyboard focus without touching the user's physical mouse, keyboard, or monitors:
- **Linux (X11 & Wayland):** Leased **`Xvfb`** (or headless Wayland compositor like `weston --backend=headless`) on a private display (e.g. `:99`, `1600x900x24`) + lightweight WM (`openbox` / none). Our existing `LinuxX11Backend` (`x11rb` + `XTest`) connects directly to `DISPLAY=:99` — **zero changes to `Engine`**, 100% real mouse/keyboard/hover, completely invisible to your physical `:1` desktop.
- **macOS:** Off-screen `CGVirtualDisplay` + per-display `ScreenCaptureKit` + targeted `CGEventPostToPid`.
- **Windows:** Isolated Win32 Desktop (`CreateDesktopW`) or virtual monitor (IddCx) with isolated input queue.

### Tier 3 — Browser Background Bridge (CDP / WebDriver BiDi)
Optional fast-path for web tasks (HuggingFace, GitHub, YouTube) that works identically across Linux, macOS, and Windows:
- Attaches to a dedicated background browser profile via CDP/BiDi for instant DOM text reads, exact element clicks, and deterministic download-completion events.

---

## 3. Concrete Implementation Roadmap

### Phase 1 — Core Traits, Lease Manager & Linux Virtual-Display Background (Immediate Win)
1. **`crates/core/src/background.rs`:**
   - Define `BackgroundTier` (`NativeAccessibility`, `VirtualDisplay`, `BrowserBridge`), `BackgroundTarget`, `ReadFilter`, and `BackgroundSession` trait.
   - Add `Command::Read { filter: String, max_lines: usize }` to `crates/core/src/commands.rs`.
2. **`crates/platform/src/lease.rs`:**
   - Cross-platform lease registry (`~/.local/state/jarvis-cua/leases/`, mode `0700`) storing `{ pid, start_time, cmdline, uid, kind, session_id }`.
   - Never leases user browsers or desktop apps; verifies `(pid, start_time, cmdline)` match before `SIGTERM → 3s → SIGKILL` (exact PID-reuse safety from `lean-computer-use`).
   - Add `jarvis --reap [--apply]` CLI subcommand + automatic cleanup on `Drop` / `SIGINT` / `SIGTERM`.
3. **`crates/platform/src/linux_bg.rs`:**
   - Spawns a leased `Xvfb :99 -screen 0 1600x900x24` (choosing the first free display `:99..:120`) and wraps our existing `LinuxX11Backend::connect_display(":99")`.
   - Launches requested apps/URLs inside `DISPLAY=:99` with `launched_by_run = true`.
4. **Wire `Mode::Background` end-to-end:**
   - `crates/brain/src/engine.rs`: Add 2-strike identical-error retry guard; route `Mode::Background` to `BackgroundSession` backends; support `Command::Read`.
   - `crates/app/src/main.rs`: Add `--background` flag to `jarvis --run`; wire the GPUI `Background` mode pill to `BackgroundSession` with a small live preview thumbnail + active lease count.
   - `scripts/task_loop.py`: Add `--background` flag so autonomous task iteration runs completely in the background while you keep using your computer normally!

### Phase 2 — Native Accessibility Reads (`desk-read` Equivalent)
1. **Linux:** `crates/platform/src/linux_atspi.rs` using `atspi` over D-Bus → populates `jarvis_core::privacy::ElementNode` (already has password-subtree pruning!), powers `Command::Read`.
2. **macOS:** `crates/platform/src/macos_bg.rs` using `AXUIElement` + `CGEventPostToPid` + `ScreenCaptureKit`.
3. **Windows:** `crates/platform/src/windows_bg.rs` using `windows` crate (`UIAutomation` + `Windows.Graphics.Capture`).

### Phase 3 — High-Res / Hover Polish & Browser Bridge
1. Upgrade capture resolution to `1600×900` (with optional 2× zoom-crop) so small HuggingFace/web icons are crisp.
2. Add hover-before-click + two-frame stability settle in `Engine` so pages finish loading before clicking.
3. Optional CDP/BiDi browser driver for deterministic web downloads.

---

## 4. Architecture Upgrades Inspired by `vercel-labs/agent-desktop`

Studying [`vercel-labs/agent-desktop`](https://github.com/vercel-labs/agent-desktop) (also 100% Rust across Linux, macOS, and Windows) sharpens **Phase 2 & Phase 3** significantly:

| Pattern in `agent-desktop` | What It Solves for Jarvis CUA | Where It Lands |
|---|---|---|
| **Snapshot-scoped refs (`@s<id>:e<N>`) + strict re-identification** | Eliminates clicking the wrong button after UI churn (`STALE_REF` / `AMBIGUOUS_TARGET` fail-closed instead of guessing). | `crates/core/src/refs.rs` + `Command::PressElement` / `TypeElement` |
| **Web Wrapper Flattening** | Chromium/Firefox/Electron wrap links in 15+ nameless `panel`/`section`/`filler` containers; skipping transparent wrappers keeps HuggingFace/GitHub trees tiny and reachable. | `crates/core/src/background.rs` & `crates/platform/src/linux_atspi.rs` |
| **Skeleton → Drill-Down (`--skeleton` → `--root @ref`)** | Avoids blowing token budgets on dense browsers/IDEs by mapping top-level landmarks first, then drilling into one container. | `Command::Read` + `Engine` |
| **Evidence Tri-State (`Known` / `Absent` / `Unknown`) & 4-way Read Outcomes** | Distinguishes "property does not exist" (`SettledAbsence`, never retry) from "D-Bus timed out" (`RetryableFailure`) so the engine never wastes turns retrying impossible actions. | `crates/core/src/background.rs` |
| **Identity Sandwich + Delivery Chain** | Verifies `(window_id, pid, start_time)` *both before and after* capture/action; tries semantic AX action first (zero pointer/focus steal), then falls back to isolated `Xvfb`/`Xephyr` or physical `XTest`. | `crates/brain/src/engine.rs` |
| **Pure-Rust `zbus` AT-SPI2 on Linux** | Zero Python/external daemon dependencies on Linux; works on both X11 and Wayland (`zbus` + `x11rb` + `wayland-client`/`reis`). | `crates/platform/src/linux_atspi.rs` |
| **Optional `jarvis mcp` stdio server** | Exposes `snapshot`, `click`, `read`, `background`, and `reap` as MCP tools so external coding agents can drive Jarvis directly. | `crates/app/src/main.rs` |

---

## 5. Continuous Duplex Streaming Architecture (Skydive North Star)

Instead of a stop-and-wait loop (`capture → wait for VLM → act → sleep → capture`), evolve `Engine` into three concurrent tracks:
1. **Live Video Track (Continuous Ring Buffer):** A dedicated background capture thread grabs frames continuously (e.g., 1–2 fps or on X11 `XDamage` / Wayland frame events), keeping the latest frame hot in memory (0 ms capture stall when the model is ready) and automatically detecting page-load settle.
2. **Live Audio Track (Continuous Duplex Voice):** Continuous 16 kHz mic + VAD stream running *in parallel* with action execution so you can speak mid-task ("no, click the GGUF link below that" or "stop") to steer or interrupt the active run without waiting for a turn to finish.
3. **Async Action Track (Model → Action Stream):** The model continuously consumes the latest frame + accessibility snapshot + live audio steering deltas and dispatches non-blocking actions (semantic AT-SPI2 / AX / UIA refs first, virtual-display or physical input fallback).

---

## 6. Verification Strategy
- **Unit & Property Tests (`jarvis-core`):** Lease PID-reuse rejection, safe-directory permission checks (`0700`), password-node redaction in `ReadFilter`, 2-strike retry guard.
- **Fake-Backend Contract Tests:** Mirror `lean-computer-use`'s `desk/tests` — verify cold-launch, stale-window recovery, `launched_by_run` teardown, and lease reaping without touching the real desktop.
- **Live Linux Background E2E:** Run `DISPLAY=:1 ./scripts/task_loop.py --background --task "..."` while verifying the physical `:1` cursor position and active window never move, and `jarvis --reap` reports `left=0` after exit.
