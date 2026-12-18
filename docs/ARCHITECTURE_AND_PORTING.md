# Freefall: Architecture Extraction & Linux-Native Porting Blueprint

An examination of [`walidboulanouar/freefall`](https://github.com/walidboulanouar/freefall) (~24k LOC across Python, Swift, and Rust) to extract its core features, runtime requirements, and technical roadblocks for building a **Linux-native version in a performant language**.

> [!IMPORTANT]
> **Key Discovery in the Repo:** Freefall is **already transitioning to a two-process monorepo** with a formal JSON Schema WebSocket protocol (`protocol/freefall-protocol.v1.json`) and a **Rust client workspace (`clients/`)** containing a shared `freefall-client-core` crate and an early `freefall-linux` scaffold. You do not have to reverse-engineer the architecture from scratch—the OS seams, safety arbiter, privacy guard, and wire protocol are already written in Rust.

---

## 1. High-Level Architecture

Freefall separates **planning** from **OS perception & actuation** across a loopback WebSocket (`ws://127.0.0.1:8765/v1/session`):

```mermaid
flowchart LR
    subgraph Client["OS Client (Swift on macOS / Rust on Win & Linux)"]
        CAP["Screen Capture<br/>(Change-gated JPEG)"]
        AX["Accessibility Tree<br/>(Target PID only)"]
        AUD["Mic PCM16 24kHz<br/>& TTS Playback"]
        INP["Input Executor<br/>(AX Actions / OS Events)"]
        SAFE["InputArbiter & KillSwitch<br/>(Esc×2, User Takeover)"]
        UI["Overlay & Tray UI<br/>(Companion, Ink, Confirm Pill)"]
    end

    subgraph Brain["Brain (Python 3.11+ — src/freefall/)"]
        WS["WebSocket Hub &<br/>Unix Control Socket"]
        INST["Instant Commands<br/>(~1ms regex grammar)"]
        PLAN["Planner Loop /<br/>Live Realtime Agent"]
        DEC["Fast Decider<br/>(for me? done? risky?)"]
        GATE["Safety Gate<br/>(Deny / Confirm / Allow)"]
        MCP["MCP Server<br/>(freefall mcp)"]
    end

    CAP -->|"Binary 0x01 + frame.meta"| WS
    AX -->|"ax.elements / ax.result"| WS
    AUD -->|"Binary 0x02 (AudioIn)"| WS
    SAFE -->|"computer.input.nack"| WS

    WS --> INST --> GATE
    WS --> PLAN --> GATE
    DEC --> PLAN
    DEC --> GATE
    MCP <-->|"~/.freefall/control-*.sock"| WS

    GATE -->|"computer.commands"| INP
    GATE -->|"confirm.request"| UI
    PLAN -->|"say / Binary 0x03 (VoiceOut)"| AUD
    PLAN -->|"label / point / guide"| UI
```

### Wire Protocol (`protocol/freefall-protocol.v1.json`)
- **Text frames:** Strict JSON Schema (draft 2020-12, `additionalProperties: false`) envelopes `{type, id, session, ts, data}`.
- **Binary frames:** 13-byte big-endian header (`>BdI`: `u8 kind`, `f64 ts`, `u32 seq`) + raw payload:
  - `1` (`ScreenFrame`): Client → Brain JPEG frame
  - `2` (`AudioIn`): Client → Brain PCM16, 24 kHz, mono, little-endian (20–40 ms chunks)
  - `3` (`VoiceOut`): Brain → Client PCM16, 24 kHz, mono agent speech
- **Command Grammar (`clients/core/src/lines.rs`):** One canonical command per line streamed from the LLM:
  - Pointer/keyboard: `move X Y`, `click X Y [left|right|middle] [xN]`, `double X Y`, `drag X1 Y1 X2 Y2`, `scroll X Y DX DY`, `type "text"`, `press KEY[+KEY]`, `hold KEY`, `release KEY`, `wait MS`
  - Accessibility-targeted (no pointer movement): `press #N`, `type #N "text"`, `focus #N`
  - Meta/Guide: `inspect`, `say`, `done`, `note`, `task`, `point`

---

## 2. Main Features Extracted

| Category | Feature | Implementation Details |
|---|---|---|
| **Operating Modes** | **Dry-Run** (default) | Plans OS events & AX actions, logs what would run, injects nothing. |
| | **Background** | Acts inside one bound target app via Accessibility APIs (`press #N`, `type #N`, `focus #N`) without moving the user's cursor. |
| | **Drive** | Full system pointer/keyboard injection (requires explicit user consent). |
| | **Guide** | Read-only teaching mode: points, draws ink on an overlay, explains, never acts. |
| **Capture & Privacy** | **Change-gated streaming** | Captures up to 4 FPS, downscaled (`maxEdge: 1280`), JPEG quality 0.7, 1s heartbeat, luma-diff gated. |
| | **Private Mode (Fail-Closed)** | Binds to `(pid, process_start_time)` to prevent PID reuse. Crops to target windows, blacks out everything else, and latches `FrameGuard` permanently if a foreign frame arrives or the target exits. |
| | **Secure Field Pruning** | Password fields and their entire accessibility subtrees are never read or sent. Foreign app names never leave the client. |
| **Intelligence** | **Model-Agnostic Planners** | Thin HTTP clients (no vendor SDKs): OpenAI, Anthropic, Gemini, OpenRouter, Ollama/LM Studio/vLLM, ChatGPT via Codex CLI, Gemini Computer Use. |
| | **Fast Decider** | Out-of-band small/fast model (or offline heuristic) answers bounded checks: *is speech for me?*, *is step done?*, *is action risky?*, *is plan stale?* |
| | **Live Mode (Preview)** | Always-on realtime audio+video via OpenAI Realtime, Gemini Live, or Qwen Live. |
| | **Instant Commands** | Sub-millisecond regex grammar (`scroll down`, `next tab`, `zoom in`, `click`, `type ...`, `again`) bypassing LLMs while still passing through the Safety Gate. |
| | **Dexter Pointer Lane** | Optional high-rate virtual-cursor vision model (`msgpack` wire protocol) for fast clicking in Private mode. |
| **Voice & Audio** | **Streaming Voice In** | Live mic (24 kHz mono PCM16, 40 ms chunks) with VAD + partial transcript checking so planning starts while speaking. |
| | **Spoken Replies (TTS)** | Local on-device TTS by default; optional streaming OpenAI TTS. Immediately interrupted by Esc or push-to-talk. |
| **Safety** | **Layered Safety Gate** | 1) Hard regex deny rules (e.g., `rm -rf`, `sudo`, `curl \| sh`, obfuscation normalization), 2) Always-confirm combos (file delete, multi-line text), 3) Decider risk score for irreversible actions (send/delete/pay/credentials). |
| | **Kill-Switch & Takeover** | `Esc` twice within 1s kills everything and releases held keys. Any real user click/key/scroll or 3 mouse moves in 250 ms pauses/interrupts the agent. |
| **Integrations** | **MCP Server & Telemetry** | `freefall mcp` exposes screen/task control to Claude Code/Cursor via Unix socket. 6-clock JSONL telemetry (`freefall replay`, `freefall bench`). |
| **Desktop UX** | **Overlay & Menu Bar** | Transparent click-through fullscreen overlay (animated companion cursor, click ripples, ink drawing, speech bubbles, confirm/cancel pills), push-to-talk hotkey (`Ctrl+Space`), onboarding, keychain storage. |

---

## 3. What Already Exists for Linux in the Repo

Before writing code from scratch, note what is **already built and tested** in `clients/`:

1. **`clients/core` (`freefall-client-core`, Rust 1.85 / edition 2024):**
   - Full v1 WebSocket transport (`tungstenite`) & JSON protocol codec (`protocol.rs`) + spec compliance test (`tests/spec.rs`).
   - Binary media frame encoder/decoder (`media.rs`).
   - Canonical command parser (`lines.rs`) & frame-to-screen coordinate mapper (`plan.rs`).
   - `CaptureScope`, `plan_capture`, `FrameGuard`, and `element_table` (150-element cap, reading-order sort, secure-field pruning) (`privacy.rs`).
   - `KillSwitch`, `InputArbiter`, `EVENT_TAG = 0x05C7_D1FE`, and mode gating (`safety.rs`).
   - Full `Client<T>` session loop (`session.rs`) and headless CLI runner (`runner.rs`).
   - Clean OS seam traits in `backend.rs`: `Capture`, `Accessibility`, `Input`, and `ProcessProbe`.
2. **`clients/linux` (`freefall-linux`):**
   - `proc.rs`: Working `ProcessProbe` reading field 22 (`starttime`) from `/proc/<pid>/stat` (handles spaces/parens in comm names).
   - `display.rs`: X11 vs Wayland session detection (`XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `DISPLAY`) and backend selection plan.
   - `atspi.rs`: Pure AT-SPI role mapper (`password text` → `secure: true`) and `AxNode` converter.
   - **Missing:** `real_backends()` is still a stub. No X11, Wayland, PipeWire, AT-SPI D-Bus, audio, or overlay implementations exist yet.

---

## 4. What's Needed to Run Properly on Linux

### A. Core OS Backends (Required for Headless / CLI / MCP Parity)

| Subsystem | macOS Implementation | Linux X11 Target | Linux Wayland Target |
|---|---|---|---|
| **Process Identity** | `NSRunningApplication` + Darwin `proc_pidinfo` | `/proc/<pid>/stat` (field 22) — **already done** | Same (`/proc/<pid>/stat`) |
| **Display & Window Info** | `CGDisplay` + `CGWindowList` | `x11rb` (RandR + `_NET_CLIENT_LIST`, `_NET_WM_PID`) | Portal-mediated (no global window list; see roadblocks) |
| **Screen Capture (Full)** | `ScreenCaptureKit` (`SCStream`) | `x11rb` XShm / root window + JPEG encode | `xdg-desktop-portal` `ScreenCast` (monitor) + PipeWire |
| **Screen Capture (Private)** | `SCContentFilter` (app windows + mask) | `XComposite` redirect per target window + mask | `xdg-desktop-portal` `ScreenCast` (window source) + PipeWire |
| **Accessibility Read** | `AXUIElement` (ApplicationServices) | AT-SPI2 over D-Bus (`zbus` / `atspi`) filtered by PID | Same (AT-SPI2 over D-Bus) |
| **Background Actions** | `AXUIElementPerformAction` / `AXValue` | AT-SPI2 `Action`, `EditableText`, `Component.GrabFocus` | Same (AT-SPI2) |
| **Drive Input Injection** | `CGEventPost` + `kCGEventSourceUserData` | `x11rb` `XTest` (or `uinput`) | `xdg-desktop-portal` `RemoteDesktop` (or `uinput` / `wlr-virtual-pointer`) |
| **Kill-Switch & Takeover** | `CGEventTap` (global keyboard/mouse) | `XInput2` raw events | `evdev` (`/dev/input/event*`) or `GlobalShortcuts` portal (partial) |

### B. Desktop Experience Layers (Required for Full App Parity)
- **Audio Capture & Playback:** PipeWire (`pipewire-rs`) or `cpal` resampling to 24 kHz mono PCM16 in 40 ms chunks.
- **Local TTS:** `speech-dispatcher` (`ssip-client`), `espeak-ng`, or embedded neural TTS (`piper` / `kokoro-onnx`) for zero-network spoken replies.
- **System Tray & Settings UI:** D-Bus `StatusNotifierItem` (`ksni`) + lightweight native GUI (e.g., `egui`, `iced`, `gtk4-rs`, or `slint`).
- **Secret Storage:** `org.freedesktop.secrets` (GNOME Keyring / KWallet via `oo7` crate).
- **Overlay (Companion + Guide Mode):** Fullscreen transparent click-through window with capture exclusion.

### C. Small Fixes Needed in the Python Brain (If Reusing It)
The Python brain (`freefall serve`) already runs on Linux (and uses owner-only Unix sockets `~/.freefall/control-*.sock`), **but** several files assume `sys.platform == "win32" else macOS`:
- `src/freefall/brain/prompt.py`: Sends `_MAC_PROMPT` (mentions Mac & `cmd+` shortcuts) on Linux.
- `src/freefall/live/agent.py`: Tells the realtime model *"on the user's Mac"* and `press cmd+a`.
- `src/freefall/safety/gate.py`: `SAFE_COMBOS` / `CONFIRM_COMBOS` default to macOS `cmd+...` instead of Linux `ctrl+...` and `shift+delete`.
- `src/freefall/providers/gemini_computer_use.py`: Emits `press cmd+a` instead of `press ctrl+a`.
- `src/freefall/instant.py`: Hardcodes `press cmd+=` / `cmd+-` for zoom.

---

## 5. Major Linux Roadblocks & Engineering Challenges

> [!WARNING]
> **The #1 Roadblock is Wayland's Security Model.** Wayland intentionally forbids global window enumeration, global coordinates, global keylogging, and unprompted input injection. Every feature Freefall relies on must either go through `xdg-desktop-portal` or accept compositor-specific trade-offs.

### 1. Wayland Coordinate Mapping vs. AT-SPI2
- On macOS and X11, both screen capture and Accessibility report coordinates in a shared global coordinate space.
- On Wayland, applications **do not know their global screen position**. `AT-SPI Component.GetExtents(SCREEN)` frequently returns `(0, 0)`-based window-local coordinates or garbage depending on the toolkit (GTK4, Qt6, Electron/XWayland).
- **Mitigation:** In Private mode (single-window `ScreenCast` stream), window-local AT-SPI coordinates map cleanly onto the captured window frame! In Full-Screen mode, you either rely on pixel-based vision commands or compositor-specific window-geometry IPC (Hyprland/Sway/KWin) where available.

### 2. Global Kill-Switch (`Esc×2`) & User Takeover Detection
- Freefall's safety contract requires:
  1. Pressing `Esc` twice within 1s kills the agent immediately.
  2. Any *real* user key/click/scroll (or 3 mouse moves in 250 ms) pauses Drive mode, while ignoring the agent's own synthetic events (`EVENT_TAG`).
- **X11 Roadblock:** `XTest` does not attach a custom 64-bit `user_data` tag to injected events like macOS `CGEvent` or Windows `SendInput`. You must suppress/match your own injected events via a short-lived expected-event queue or timestamp/coordinate window (or inject via a dedicated `uinput` virtual device and filter by XInput2 device ID!).
- **Wayland Roadblock:** Wayland has no `CGEventTap` equivalent. The `GlobalShortcuts` portal only binds explicit modifier chords (not raw double-tap `Esc` or passive mouse-move monitoring).
  - **Best Linux-native workaround:** Read raw input events via `evdev` (`/dev/input/event*`)—this works identically on X11 and Wayland, naturally distinguishes physical devices from a `uinput` virtual device (solving `EVENT_TAG` cleanly!), and catches `Esc×2` even during fullscreen grabs. The trade-off is requiring the user to be in the `input` group (or a tiny privileged helper daemon).

### 3. Transparent Click-Through Overlay & Capture Exclusion
- On macOS, `NSPanel` with `level = .screenSaver`, `ignoresMouseEvents = true`, and `sharingType = .none` gives a click-through overlay that ScreenCaptureKit automatically ignores.
- On Linux:
  - **X11:** Easy with `XShape` empty input region + `_NET_WM_WINDOW_TYPE_DOCK`/override-redirect, and XComposite per-window capture naturally excludes it.
  - **Wayland:** `zwlr_layer_shell_v1` + empty `wl_region` input mask works on wlroots compositors (Sway, Hyprland, River) and KDE Plasma 6, **but GNOME Mutter does not implement `wlr-layer-shell`**. Furthermore, there is no standard Wayland protocol to exclude a layer-shell surface from a `ScreenCast` monitor stream (so the LLM may see your companion cursor unless you hide it or mask it).

### 4. AT-SPI2 Performance & App Coverage
- Walking an AT-SPI2 tree naively makes hundreds of synchronous D-Bus round-trips per frame (taking 200–1000+ ms on browsers/Electron).
- **Mitigation:** Use the AT-SPI2 `org.a11y.atspi.Cache.GetItems` batch interface and/or aggressive caching with `children-changed` / `state-changed` D-Bus signals.
- Electron/Chromium apps often have accessibility disabled by default on Linux unless `ACCESSIBILITY_ENABLED=1` is set in the environment or `org.a11y.Status.IsEnabled` is toggled to `true` on the session bus.

### 5. Portal UX Friction on Wayland
- `xdg-desktop-portal` `ScreenCast` and `RemoteDesktop` show a system consent dialog on session start.
- **Mitigation:** Persist and pass `restore_token` (supported by modern `xdg-desktop-portal` implementations on GNOME, KDE, and Hyprland) so the user only approves once, and combine `ScreenCast` + `RemoteDesktop` into a single portal session.

---

## 6. Language & Architectural Recommendation

### Why Rust Is the Optimal Language Here
1. **Zero impedance mismatch with upstream Freefall:** `clients/core` and `clients/linux` are already written in Rust with pinned dependencies and protocol compliance tests.
2. **Best-in-class Linux systems ecosystem:**
   - X11: `x11rb` (pure Rust, zero C deps, supports RandR, XComposite, XShm, XTest, XInput2)
   - Wayland / Portals / AT-SPI: `zbus` (pure Rust async D-Bus), `ashpd` (xdg-desktop-portal), `atspi` (official Rust AT-SPI2 crate), `pipewire` (`pipewire-rs`)
   - Input/Kill-switch: `evdev` + `uinput`
   - Frame diffing & JPEG: `turbojpeg` or `zune-jpeg` + SIMD luma diffing (sub-millisecond per 1280px frame)
   - Audio: `cpal` / `pipewire-rs` + `rubato` (resampling to 24 kHz)
3. **Memory safety & deployment:** A computer-use agent holds elevated privileges (screen capture, input injection, accessibility). Rust eliminates memory-corruption bugs and compiles to a single fast binary with low idle RAM (~10–20 MB vs. Python's ~80–150 MB).

### Two Viable Paths Forward

| Strategy | Pros | Cons |
|---|---|---|
| **Path A: Build the Rust Linux Client (`clients/linux`) + Reuse Python Brain** | Fastest path to working end-to-end system; inherits all 10+ LLM/Live providers, MCP server, safety gate, instant commands, and protocol tests immediately; upstreamable via PR. | Still requires Python 3.11+ `.venv` alongside the Rust binary; needs small `sys.platform == "linux"` fixes in the Python brain. |
| **Path B: Standalone All-Rust Linux-Native Rewrite (Client + Brain)** | Single static/native binary, zero Python dependency, zero loopback WebSocket serialization overhead for frames/audio, lowest possible latency and memory footprint. | Must re-implement the planner loop, provider HTTP/SSE/WS adapters (`reqwest` + `tokio-tungstenite`), safety gate, instant commands, and MCP server (though Freefall's providers are deliberately thin HTTP clients with no SDKs, making them straightforward to port). |

### Suggested Phased Roadmap (Works for Both Paths)
1. **Phase 1 — X11 Headless MVP:** Implement `Capture` (`x11rb` + `XShm` + `XComposite` + JPEG), `Accessibility` (`zbus`/`atspi` with `Cache.GetItems`), `Input` (`XTest` + AT-SPI actions), and `evdev`/`XInput2` kill-switch. Validate with `Xvfb` + a GTK fixture app.
2. **Phase 2 — Wayland Native Backend:** Add `ashpd` (`ScreenCast` + `RemoteDesktop` combined session with `restore_token`) + `pipewire-rs` frame ingestion + `evdev` kill-switch/takeover monitor.
3. **Phase 3 — Voice & Audio Pipeline:** Add 24 kHz PCM16 mic capture (PipeWire/`cpal`), VAD, and local TTS (`speech-dispatcher` or Piper) + OpenAI streaming TTS.
4. **Phase 4 — Native Desktop UX:** Tray icon (`ksni`), settings/onboarding/confirm dialog, `oo7` Secret Service keyring, and click-through overlay (`wlr-layer-shell` on wlroots/KDE, XShape on X11, graceful fallback on GNOME).
5. **Phase 5 (Optional — Path B):** Port the thin HTTP/WebSocket LLM adapters, safety gate, and instant-command grammar into Rust to drop the Python brain entirely.
