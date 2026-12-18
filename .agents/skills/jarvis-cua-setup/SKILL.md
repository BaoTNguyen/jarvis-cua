---
name: jarvis-cua-setup
description: >-
  End-to-end installer and configurator for Jarvis CUA (`jarvis-mcp` + `jarvis-live`).
  Use when setting up Jarvis CUA on a new machine, discovering and connecting existing local
  or cloud models (1 to 4 model slots, including Omni mode), registering `jarvis-mcp` in an
  MCP client, and verifying the installation with `doctor` and `eval --suite`.
---

# Jarvis CUA Setup & Model Onboarding Skill

Follow this runbook to install `jarvis-cua`, connect any existing local or cloud models (1–4 slots max; 2–3 models recommended by default), register the MCP server, and verify everything end-to-end.

## 1. Prerequisites & Build Core Repo
Check that Rust (`cargo`) is installed; if missing, install via `rustup`:
- **Linux / macOS:** `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
- **Windows:** `winget install Rustlang.Rustup`

Build the pure-Rust workspace in release mode:
```bash
cargo build --workspace --release
```
Verify both binaries exist:
- `target/release/jarvis-mcp` (MCP desktop server)
- `target/release/jarvis-live` (duplex voice/vision orchestrator, HUD, doctor, eval)

## 2. Auto-Discover Existing Running Models & Resident Apps First
Before downloading or starting anything new, reuse whatever is already warm on the user's machine (**zero cold start, zero duplicate servers**):

1. **Run built-in auto-discovery first** — `jarvis-live init` automatically probes common local ports and queries `GET /v1/models` to wire already-running models into `~/.config/jarvis-cua/config.toml`:
   - **Existing Brain (Slot 1):** probes `Ollama` (`:11434`), `LM Studio` (`:1234`), `vLLM / vLLM-Omni` (`:8000`), and `llama.cpp` (`:8080`), reads the exact served model ID from `/v1/models` (preferring vision/omni models), and auto-sets `mode = "omni"` if an Omni model is served.
   - **Existing Grounder (Slot 4):** if the brain's server also serves a point grounder (`UI-TARS` / `UGround` in `/v1/models`), it is wired in automatically.
   - **STT (Slot 2), System 1 (Slot 3), other grounders:** these have no standard ports, so discovery never guesses them. Find them with step 2 and wire them with `jarvis-live configure` (section 4).
   - **Every slot can be reached three ways**, and slots mix freely (e.g. a local brain, cloud STT, and a seat grounder):
     | Way | Fields | Notes |
     |---|---|---|
     | Local or custom endpoint | `url` (+ `model`) | LLM slots: OpenAI-compatible `/v1/chat/completions`. STT: multipart `file` → JSON `text`. System 1 may also be a custom server with `/entities`, `/decide`, `/route_midtask`. |
     | Cloud API | `url` + `model` + `api_key_env` | `api_key_env` is the NAME of the env var holding the key. Requests carry only standard fields. |
     | Seat or any program | `command` | Gets the prompt on stdin; `{image}` (screenshot) and `{wav}` (STT audio) become file paths; stdout is the reply (JSON, fenced or with prose around it is fine). |
2. **Check non-standard ports for already-running Brain or System 1 servers:**
   - If the user has an existing Brain or System 1 server on a custom port, inspect listening local ports (`ss -ltnp` on Linux, `lsof -iTCP -sTCP:LISTEN` on macOS, `netstat -ano` on Windows), query `GET /v1/models` (for Brain/Grounder) or check `/decide` / `/entities` (for System 1), and wire those exact URLs + model IDs directly into `config.toml` instead of launching a second server.
3. **Check resident dictation apps** (warm in background, zero cold start):
   - Ask the user, or look at what's running, for any dictation or speech-to-text app they already use. Jarvis works with whichever one they have; none is required or preferred.
   - If the user prefers their resident dictation app, leave `[stt] url = ""` and launch `jarvis-live duplex --live --hud --stdin` (a per-utterance `stt.command` also works, but CLIs that load a model each call add cold-start latency; prefer a warm server or app).
4. **Check local model caches on disk** (only if no server is running yet):
   - `~/models`, `~/.cache/huggingface/hub`, `~/.ollama/models`, `~/.cache/lm-studio/models`
5. **Check cloud API keys in env** (if the user prefers cloud models):
   - `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `GROQ_API_KEY`

## 3. Choose a Brain Path & 1-to-4 Model Slot Configuration
If `jarvis-live init` already found running local models or a cloud API key, confirm the detected slots with the user.

If **nothing was detected**, ask the user how they want to power `[brain]` (or honor any specific models/providers they named):

1. **Seat / Subscription Mode (Zero API key, Zero GPU):**
   - Best when the user already has a subscription seat in **Antigravity, Claude Code/Desktop, Cursor, Codex, or Windsurf**.
   - Run `./target/release/jarvis-live configure --seat` and register `jarvis-mcp` in their MCP client (Section 5). Their subscribed host agent directly drives `desktop_look` and `desktop_act` as the Brain.
   - For the voice loop and the self-improvement harness, also give the brain a command that runs their agent CLI headless. It must read the prompt on stdin and be able to open the screenshot file. For example (check the flags against the CLI's `--help`):
     ```bash
     ./target/release/jarvis-live configure --seat --brain-command 'claude -p --allowedTools Read'
     ./target/release/jarvis-live configure --seat --brain-command 'codex exec -i {image} -'
     ```
     `jarvis-live doctor` sends it one real test turn; any agent CLI that passes works.
2. **Any Cloud Provider API (HTTPS + Bearer Auth):**
   - Plug any OpenAI-compatible cloud vision endpoint (OpenAI, Gemini, OpenRouter, Groq, Together, Fireworks, or a custom gateway) in one command:
     ```bash
     ./target/release/jarvis-live configure \
       --brain-url "https://openrouter.ai/api/v1/chat/completions" \
       --brain-model "google/gemini-2.5-flash" \
       --brain-key-env "OPENROUTER_API_KEY"
     ```
3. **Local Models (Auto-Provision Whatever the User Requests, Hardware-Aware):**
   - If the user names specific models they want (e.g. *"set up Qwen2.5-VL + faster-whisper + GLiNER"*), download/pull them with the user's preferred runtime (`ollama`, `llama-server`, `vllm`, `huggingface-cli`), launch them as **persistent warm HTTP daemons** (never per-utterance cold-start CLIs), and wire them with `jarvis-live configure`.
   - If the user asks for a recommendation, check GPU VRAM (`nvidia-smi` / `rocm-smi` / Apple Silicon unified RAM) and propose a tier that fits:

| Hardware | Recommended Tier | Active Slots |
| :--- | :--- | :--- |
| **CPU / ≤ 8 GB RAM** | Seat Mode or Cloud API (+ optional resident dictation app) | `[brain]` (seat or cloud) |
| **12–24 GB VRAM** | **2–3 Models (Default)** | `[brain]` (`Qwen2.5-VL-7B` or `UI-TARS-1.5-7B`) + `[stt]` (any warm STT server, `stt.command`, or `--stdin`) + optional `[system1]` (`a GLiNER-based router`) |
| **32+ GB VRAM / Dual GPU** | **1 Model (Omni)** or **3–4 Models (Max)** | `[brain]` (`Qwen3-Omni` with `mode="omni"`) OR `[brain]` (a large local VLM) + `[stt]` + `[system1]` + `[grounder]` (`OmniParser V2` `/parse` or `UI-TARS-1.5-7B`) |

## 4. Write `~/.config/jarvis-cua/config.toml` via `jarvis-live configure`
Do **not** ask the user to hand-edit TOML files — always use `jarvis-live init` (auto-discovery) and `jarvis-live configure` (for any custom slots/providers/seat mode):
```bash
./target/release/jarvis-live init
# Or set any slot explicitly. Every slot (brain, stt, system1, grounder) takes the same flags:
#   --<slot>-url URL  --<slot>-model ID  --<slot>-key-env ENV_NAME  --<slot>-command 'CLI'
./target/release/jarvis-live configure \
  --brain-url "<URL>" --brain-model "<MODEL_ID>" --brain-key-env "<ENV_OR_EMPTY>" \
  --stt-command '<CLI {wav}>' \
  --system1-url "<URL>" --system1-key-env "<ENV>" \
  --grounder-command '<CLI {image}>'
```

## 5. Automatically Register `jarvis-mcp` in the User's MCP Client
Generate the exact `mcpServers` JSON snippet:
```bash
./target/release/jarvis-live mcp-config
```
Automatically merge the `"jarvis-cua"` entry into whichever MCP client config exists on the machine (preserving all existing servers):
- **Antigravity:** `~/.gemini/config/mcp_config.json` (or workspace `.agents/mcp_config.json`)
- **Claude Desktop:** `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) / `%APPDATA%\Claude\claude_desktop_config.json` (Windows)
- **Cursor:** `~/.cursor/mcp.json`

## 6. Configure Interrupt Hotkey, Permission Gate & Verify End-to-End
1. Set the user's preferred global interrupt shortcut (any key or combo, e.g. `Escape`, `F12`, `Pause`, `Super+Escape`, `Ctrl+Shift+Space`) — pressing it (or moving the mouse) stops any running task/workflow and resets cleanly back to Listening:
   ```bash
   ./target/release/jarvis-live configure --hotkey "Escape"
   ```
   *(Users can also change this hotkey and grant/revoke Computer Use Permission live in the Control Panel UI at `http://127.0.0.1:8765`.)*
2. Run the slot & connectivity check:
   ```bash
   ./target/release/jarvis-live doctor
   ```
   Doctor sends one real request to every configured slot, in the format the live loop uses. Every configured slot must be `[OK]`; fix any `[FAIL]` before going on.
3. Run the isolated background regression suite (never touches the foreground desktop on Linux):
   ```bash
   ./target/release/jarvis-live eval --suite
   ```
4. Launch live duplex mode with HUD + Control Panel UI (pause ~1s on startup for the automatic ambient noise benchmark):
   ```bash
   ./target/release/jarvis-live duplex --live --hud
   ```
   Open `http://127.0.0.1:8765` to grant **Computer Use Permission**, customize the interrupt hotkey, and watch/keep the live command & action log.
