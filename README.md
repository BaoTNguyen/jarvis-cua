# Jarvis CUA (`jarvis-mcp`)

Ultra-lean, zero-GPUI **stdio MCP server** in **100% Rust** giving any external Agent Brain and Voice frontend live screen eyes, OS hands, AT-SPI2 semantic refs, and always-hot background OS awareness across Linux, macOS, and Windows.

## Workspace Layout (3 Lean Crates)

- `crates/core` (`jarvis-core`): Canonical command grammar, coordinate mapping, `FrameGuard`, `KillSwitch` (`M4` / `Esc×2`), `safety_gate`, snapshot-scoped `@s<id>:e<N>` refs + web-wrapper flattening, `DownloadsWatcher`, `FrameFingerprint`, and backend/lease traits.
- `crates/platform` (`jarvis-platform`): Live OS adapters:
  - **Linux X11 (Live):** `x11rb` RandR displays, 4 fps hot ring-buffer capture (`LiveX11Capture`) + full-res `zoom`, `XTest` pointer/keyboard + 16-step smooth `Drag`, `>12 px` physical mouse takeover, `zbus` AT-SPI2 accessibility tree & `DoAction`, `/proc` probe, and leased `Xvfb`/`Xephyr` isolated background sessions.
  - **macOS / Windows:** Architecture descriptors & trait seams.
- `crates/mcp` (`jarvis-mcp`): Zero-GPUI stdio JSON-RPC 2.0 MCP server with Always-Hot `WorldObserver` (`OS_DELTA` + `/proc` app names & terminal CWDs + `~/Downloads`).

## MCP Tools

- `desktop_look` — Hot `1280×720` JPEG (or full-res normalized `zoom`) + piggybacked `BACKGROUND_WINDOWS` / `OS_DELTA`.
- `desktop_act` — Executes 1–12 canonical commands (`click`, `double`, `drag`, `scroll`, `type`, `press`, `focus`, `open`, `wait`) with `safety_gate`, `M4` kill-switch, `>12 px` takeover, `"SENT"` + `SCREEN_CHANGED` + `OS_DELTA`.
- `desktop_snapshot` — Bounded, password-pruned AT-SPI2 tree returning `@s<id>:e<N>` refs.
- `desktop_context` — Zero-vision dump of all displays, background windows, `/proc` app names & terminal CWDs, and `~/Downloads`.
- `desktop_background` — `start`, `stop`, or `reap` leased isolated virtual display sessions.

## Quickstart

```bash
cargo build -p jarvis-mcp --release
./scripts/e2e.sh
```

Configure in any MCP client (Claude Code, Mercury, Codex, or your own Voice + Brain harness):

```json
{
  "mcpServers": {
    "jarvis": {
      "command": "/path/to/jarvis-cua/target/release/jarvis-mcp",
      "args": ["--live"],
      "env": { "DISPLAY": ":1" }
    }
  }
}
```
*(Omit `--live` for safe dry-run, or pass `--background` to run inside an isolated virtual display.)*
