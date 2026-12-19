//! Pure-Rust pluggable model slot configuration (`~/.config/jarvis-cua/config.toml`).
//!
//! Supports standard multi-slot pipelines (`brain` + optional `stt`, `system1`, `som`, `grounder`)
//! as well as 1-model native Omni mode (`[brain] mode = "omni"`, sending raw WAV audio + screenshot
//! directly to an OpenAI-compatible omni endpoint such as `Qwen3-Omni`, `Qwen2.5-Omni`, or `MiniCPM-o`).

use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrainConfig {
    pub url: String,
    pub model: String,
    pub api_key_env: String,
    /// `"standard"` (image + text), `"omni"` (image + raw WAV `input_audio`, skipping separate STT),
    /// or `"seat"` / `"mcp-host"` (the user's subscribed MCP agent acts as the Brain through `jarvis-mcp`).
    pub mode: String,
    /// Seat or any program: a CLI that reads the prompt on stdin (screenshot path in `{image}`)
    /// and prints the reply. Drives the voice loop and harness in place of `url`.
    pub command: String,
}

impl BrainConfig {
    pub fn target(&self) -> String {
        pick_target(&self.url, &self.command)
    }
    pub fn key(&self) -> Option<String> {
        JarvisConfig::resolve_api_key(&self.api_key_env)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotConfig {
    pub url: String,
    pub model: String,
    pub api_key_env: String,
    /// Seat or any program, used in place of `url`: reads the prompt on stdin (`{image}` /
    /// `{wav}` become file paths) and prints the reply (STT: the transcript, plain or JSON).
    pub command: String,
}

impl SlotConfig {
    pub fn is_set(&self) -> bool {
        !self.url.trim().is_empty() || !self.command.trim().is_empty()
    }
    /// What to call: the command if set, else the URL (see `jarvis_core::slot`).
    pub fn target(&self) -> String {
        pick_target(&self.url, &self.command)
    }
    pub fn key(&self) -> Option<String> {
        JarvisConfig::resolve_api_key(&self.api_key_env)
    }
}

fn pick_target(url: &str, command: &str) -> String {
    if command.trim().is_empty() { url.trim().to_string() } else { command.trim().to_string() }
}

/// Which sensors are on. Mic and screen are the only inputs Jarvis has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputsConfig {
    /// Hands-free voice (microphone + VAD + STT).
    pub mic: bool,
    /// Continuous screen capture, and every tool that reads the screen.
    pub screen: bool,
}

impl Default for InputsConfig {
    fn default() -> Self {
        Self { mic: true, screen: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlsConfig {
    /// Any key or modifier+key combo (e.g. "Escape", "F12", "Pause", "Super+Escape", "Ctrl+Shift+Space").
    pub interrupt_hotkey: String,
    /// Explicit permission gate before Jarvis drives mouse/keyboard input.
    pub allow_control: bool,
    /// Keep command/action log history across tasks instead of clearing each run.
    pub keep_log: bool,
    /// Local port for the compact Control Panel & Live Log UI.
    pub ui_port: u16,
}

impl Default for ControlsConfig {
    fn default() -> Self {
        Self {
            interrupt_hotkey: "Escape".into(),
            allow_control: false,
            keep_log: true,
            ui_port: 8765,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JarvisConfig {
    pub brain: BrainConfig,
    pub stt: SlotConfig,
    pub system1: SlotConfig,
    /// Optional 4th slot: any visual grounding model (box-based like OmniParser V2 `/parse`
    /// OR point-based like UI-TARS-1.5-7B / UGround `/v1/chat/completions`).
    pub grounder: SlotConfig,
    pub controls: ControlsConfig,
    pub inputs: InputsConfig,
}

impl Default for JarvisConfig {
    fn default() -> Self {
        Self {
            brain: BrainConfig {
                // Unassigned until `init` discovers the user's models (or they set [brain]).
                url: String::new(),
                model: String::new(),
                api_key_env: String::new(),
                mode: "standard".into(),
                command: String::new(),
            },
            stt: SlotConfig::default(),
            system1: SlotConfig::default(),
            grounder: SlotConfig::default(),
            controls: ControlsConfig::default(),
            inputs: InputsConfig::default(),
        }
    }
}

impl JarvisConfig {
    pub fn is_omni(&self) -> bool {
        self.brain.mode.eq_ignore_ascii_case("omni")
    }

    pub fn is_seat(&self) -> bool {
        self.brain.mode.eq_ignore_ascii_case("seat")
            || self.brain.mode.eq_ignore_ascii_case("mcp-host")
    }

    /// True when `[grounder]` points to a box-based Set-of-Mark detector (e.g. OmniParser `/parse`)
    /// rather than a query-based OpenAI chat grounder (e.g. UI-TARS / UGround).
    pub fn grounder_is_box_detector(&self) -> bool {
        let u = self.grounder.url.trim().to_ascii_lowercase();
        !u.is_empty() && (u.ends_with("/parse") || u.contains("omniparser"))
    }

    /// The point grounder for `click "label"`: `[grounder]` when it is one, else the brain
    /// (any vision brain can point at a described target), whether endpoint, API or command.
    pub fn point_grounder(&self) -> SlotConfig {
        if self.grounder.is_set() && !self.grounder_is_box_detector() {
            return self.grounder.clone();
        }
        SlotConfig {
            url: self.brain.url.clone(),
            model: self.brain.model.clone(),
            api_key_env: self.brain.api_key_env.clone(),
            command: self.brain.command.clone(),
        }
    }

    /// Counts active model slots (1..=4).
    pub fn active_model_count(&self) -> usize {
        let mut n = usize::from(self.is_seat() || !self.brain.target().is_empty());
        if !self.is_omni() && self.stt.is_set() {
            n += 1;
        }
        if self.system1.is_set() {
            n += 1;
        }
        if self.grounder.is_set() {
            n += 1;
        }
        n
    }

    pub fn resolve_api_key(env_name: &str) -> Option<String> {
        let k = env_name.trim();
        if k.is_empty() {
            return None;
        }
        std::env::var(k).ok().filter(|v| !v.trim().is_empty())
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("JARVIS_CONFIG")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("jarvis-cua").join("config.toml");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home)
        .join(".config")
        .join("jarvis-cua")
        .join("config.toml")
}

pub fn load_config(path_override: Option<&Path>) -> JarvisConfig {
    let path = path_override
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    let mut cfg = fs::read_to_string(&path)
        .map(|raw| parse_toml(&raw))
        .unwrap_or_default();

    // Environment variables always override config file defaults.
    if let Ok(v) = std::env::var("JARVIS_VLM_URL") && !v.trim().is_empty() {
        cfg.brain.url = v;
    }
    if let Ok(v) = std::env::var("JARVIS_VLM_MODEL") && !v.trim().is_empty() {
        cfg.brain.model = v;
    }
    if let Ok(v) = std::env::var("JARVIS_BRAIN_MODE") && !v.trim().is_empty() {
        cfg.brain.mode = v;
    }
    if let Ok(v) = std::env::var("JARVIS_GLINER_URL") && !v.trim().is_empty() {
        cfg.system1.url = v;
    }
    if let Ok(v) = std::env::var("JARVIS_OMNIPARSER_URL") && !v.trim().is_empty() {
        cfg.grounder.url = v;
    }
    if let Ok(v) = std::env::var("JARVIS_GROUNDER_URL") && !v.trim().is_empty() {
        cfg.grounder.url = v;
    }
    if let Ok(v) = std::env::var("JARVIS_GROUNDER_MODEL") && !v.trim().is_empty() {
        cfg.grounder.model = v;
    }
    if let Ok(v) = std::env::var("JARVIS_STT_URL") && !v.trim().is_empty() {
        cfg.stt.url = v;
    }
    if let Ok(v) = std::env::var("JARVIS_INTERRUPT_HOTKEY") && !v.trim().is_empty() {
        cfg.controls.interrupt_hotkey = v;
    }
    if let Ok(v) = std::env::var("JARVIS_ALLOW_CONTROL") {
        let l = v.trim().to_ascii_lowercase();
        if l == "1" || l == "true" || l == "yes" {
            cfg.controls.allow_control = true;
        } else if l == "0" || l == "false" || l == "no" {
            cfg.controls.allow_control = false;
        }
    }
    cfg
}

pub fn parse_toml(raw: &str) -> JarvisConfig {
    let mut cfg = JarvisConfig::default();
    let mut section = String::new();
    for line in raw.lines() {
        let stripped = strip_comment(line).trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') && stripped.ends_with(']') {
            section = stripped[1..stripped.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        let Some((k, v)) = stripped.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = unquote(v.trim());
        match (section.as_str(), key.as_str()) {
            ("brain", "url") => cfg.brain.url = val,
            ("brain", "model") => cfg.brain.model = val,
            ("brain", "api_key_env") => cfg.brain.api_key_env = val,
            ("brain", "mode") => cfg.brain.mode = val,
            ("brain", "command") => cfg.brain.command = val,
            ("system1", "command") => cfg.system1.command = val,
            ("grounder", "command") => cfg.grounder.command = val,
            ("system1", "url") => cfg.system1.url = val,
            ("system1", "model") => cfg.system1.model = val,
            ("system1", "api_key_env") => cfg.system1.api_key_env = val,
            ("grounder", "url") | ("som", "url") => cfg.grounder.url = val,
            ("grounder", "model") => cfg.grounder.model = val,
            ("grounder", "api_key_env") => cfg.grounder.api_key_env = val,
            ("stt", "url") => cfg.stt.url = val,
            ("stt", "model") => cfg.stt.model = val,
            ("stt", "api_key_env") => cfg.stt.api_key_env = val,
            ("stt", "command") => cfg.stt.command = val,
            ("controls", "interrupt_hotkey") => {
                if !val.trim().is_empty() {
                    cfg.controls.interrupt_hotkey = val;
                }
            }
            ("controls", "allow_control") => {
                cfg.controls.allow_control = val.eq_ignore_ascii_case("true") || val == "1";
            }
            ("controls", "keep_log") => {
                cfg.controls.keep_log = val.eq_ignore_ascii_case("true") || val == "1";
            }
            ("inputs", "mic") => cfg.inputs.mic = val.eq_ignore_ascii_case("true") || val == "1",
            ("inputs", "screen") => cfg.inputs.screen = val.eq_ignore_ascii_case("true") || val == "1",
            ("controls", "ui_port") => {
                if let Ok(p) = val.parse::<u16>() {
                    cfg.controls.ui_port = p;
                }
            }
            _ => {}
        }
    }
    cfg
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut quote_ch = '"';
    for (idx, ch) in line.char_indices() {
        if in_quotes {
            if ch == quote_ch {
                in_quotes = false;
            }
        } else if ch == '"' || ch == '\'' {
            in_quotes = true;
            quote_ch = ch;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn unquote(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Query `GET /v1/models` on a local host:port and return served model IDs (empty if unreachable).
pub fn query_openai_models(host_port: &str) -> Vec<String> {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;

    let Ok(mut addrs) = host_port.to_socket_addrs() else {
        return Vec::new();
    };
    let Some(sock) = addrs.next() else {
        return Vec::new();
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&sock, Duration::from_millis(350)) else {
        return Vec::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let req = format!(
        "GET /v1/models HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return Vec::new();
    }
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or(&raw);
    let body = body.trim();
    let json_start = body.find('{').unwrap_or(0);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body[json_start..]) else {
        return Vec::new();
    };
    v.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|s| s.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn pick_best_brain_model(models: &[String]) -> Option<String> {
    if models.is_empty() {
        return None;
    }
    let is_grounder_only = |id: &str| {
        let l = id.to_ascii_lowercase();
        l.contains("uground") || l.contains("omniparser") || l.contains("gliner")
    };
    let is_vision_or_omni = |id: &str| {
        let l = id.to_ascii_lowercase();
        l.contains("omni")
            || l.contains("minicpm-o")
            || l.contains("-vl")
            || l.contains("vl-")
            || l.contains("vision")
            || l.contains("pixtral")
            || l.contains("llava")
            || l.contains("internvl")
            || l.contains("gemma-3")
            || l.contains("gemma3")
            || l.contains("gemma-4")
            || l.contains("gemma4")
    };
    models
        .iter()
        .find(|m| !is_grounder_only(m) && is_vision_or_omni(m))
        .or_else(|| models.iter().find(|m| !is_grounder_only(m)))
        .cloned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainDiscovery {
    LocalServer,
    CloudEnv(&'static str),
    ActiveSeat(&'static str),
    NoneDetected,
}

fn detect_active_agent_seat() -> Option<&'static str> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    let h = PathBuf::from(home);
    let checks: [(&str, PathBuf); 5] = [
        ("Antigravity", h.join(".gemini")),
        ("Cursor", h.join(".cursor")),
        ("Claude Code", h.join(".claude")),
        ("Claude Desktop", h.join(".config").join("Claude")),
        ("Codex", h.join(".codex")),
    ];
    for (name, p) in checks {
        if p.exists() {
            return Some(name);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mac_claude = h.join("Library/Application Support/Claude");
        if mac_claude.exists() {
            return Some("Claude Desktop");
        }
    }
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = std::env::var("APPDATA") {
        if PathBuf::from(appdata).join("Claude").exists() {
            return Some("Claude Desktop");
        }
    }
    None
}

/// OpenAI-compatible vision endpoints for the major cloud providers: (key env var, URL, model).
pub const CLOUD_PROVIDERS: [(&str, &str, &str); 7] = [
        (
            "ANTHROPIC_API_KEY",
            "https://api.anthropic.com/v1/chat/completions",
            "claude-sonnet-5-5",
        ),
        (
            "OPENROUTER_API_KEY",
            "https://openrouter.ai/api/v1/chat/completions",
            "google/gemini-2.5-flash",
        ),
        (
            "OPENAI_API_KEY",
            "https://api.openai.com/v1/chat/completions",
            "gpt-4o",
        ),
        (
            "GEMINI_API_KEY",
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            "gemini-2.5-flash",
        ),
        (
            "GROQ_API_KEY",
            "https://api.groq.com/openai/v1/chat/completions",
            "meta-llama/llama-4-scout-17b-16e-instruct",
        ),
        (
            "TOGETHER_API_KEY",
            "https://api.together.xyz/v1/chat/completions",
            "Qwen/Qwen2.5-VL-72B-Instruct",
        ),
        (
            "FIREWORKS_API_KEY",
            "https://api.fireworks.ai/inference/v1/chat/completions",
            "accounts/fireworks/models/qwen2p5-vl-32b-instruct",
        ),
];

fn detect_cloud_brain_from_env() -> Option<(BrainConfig, &'static str)> {
    for (env_name, url, model) in CLOUD_PROVIDERS {
        if JarvisConfig::resolve_api_key(env_name).is_some() {
            return Some((
                BrainConfig {
                    url: url.into(),
                    model: model.into(),
                    api_key_env: env_name.into(),
                    mode: "standard".into(),
                    command: String::new(),
                },
                env_name,
            ));
        }
    }
    None
}

/// Auto-discover active Brain (local running server, cloud API key in env, OR active agent seat),
/// plus warm local STT, System 1, and Grounder servers.
/// If nothing is detected, leaves `[brain]` unassigned (`NoneDetected`) so another user agent
/// can determine and plug in whichever models the user wants.
pub fn discover_running_config() -> (JarvisConfig, BrainDiscovery) {
    let mut cfg = JarvisConfig {
        brain: BrainConfig::default(),
        stt: SlotConfig::default(),
        system1: SlotConfig::default(),
        grounder: SlotConfig::default(),
        controls: ControlsConfig::default(),
        inputs: InputsConfig::default(),
    };

    // 1. Brain (Slot 1): probe common local OpenAI-compatible servers in priority order.
    let brain_ports = [
        "127.0.0.1:11434", // Ollama
        "127.0.0.1:1234",  // LM Studio
        "127.0.0.1:8000",  // vLLM / vLLM-Omni
        "127.0.0.1:8080",  // llama.cpp server
    ];
    let mut discovery = BrainDiscovery::NoneDetected;
    let mut discovered_brain = false;
    for hp in brain_ports {
        let models = query_openai_models(hp);
        if let Some(best) = pick_best_brain_model(&models) {
            cfg.brain.url = format!("http://{hp}/v1/chat/completions");
            let lower = best.to_ascii_lowercase();
            if lower.contains("omni") || lower.contains("minicpm-o") {
                cfg.brain.mode = "omni".into();
            } else {
                cfg.brain.mode = "standard".into();
            }
            cfg.brain.model = best;
            discovered_brain = true;
            discovery = BrainDiscovery::LocalServer;
            // Also check if a point grounder (UI-TARS / UGround) is served on the same host.
            if let Some(g) = models.iter().find(|m| {
                let l = m.to_ascii_lowercase();
                l.contains("ui-tars") || l.contains("uground")
            }) && cfg.grounder.url.is_empty()
                && *g != cfg.brain.model
            {
                cfg.grounder.url = format!("http://{hp}/v1/chat/completions");
                cfg.grounder.model = g.clone();
            }
            break;
        }
    }
    if !discovered_brain {
        // Check if any local OpenAI port is open even without /v1/models JSON.
        for hp in brain_ports {
            let url = format!("http://{hp}/v1/chat/completions");
            if probe_url(&url).is_ok() {
                cfg.brain.url = url;
                cfg.brain.mode = "standard".into();
                discovered_brain = true;
                discovery = BrainDiscovery::LocalServer;
                break;
            }
        }
    }
    if !discovered_brain {
        if let Some((cloud_brain, env_name)) = detect_cloud_brain_from_env() {
            cfg.brain = cloud_brain;
            discovery = BrainDiscovery::CloudEnv(env_name);
        } else if let Some(seat_name) = detect_active_agent_seat() {
            cfg.brain.mode = "seat".into();
            discovery = BrainDiscovery::ActiveSeat(seat_name);
        } else {
            // Nothing detected -> leave brain unassigned so another agent can plug in user-chosen models.
            cfg.brain.mode = "standard".into();
            discovery = BrainDiscovery::NoneDetected;
        }
    }

    // Slots 2-4 (STT, System 1, grounder) have no standard ports, so they are never guessed:
    // a point grounder served next to the brain is picked up above; otherwise set them in config.

    (cfg, discovery)
}

pub fn save_config(cfg: &JarvisConfig, path_override: Option<&Path>) -> Result<PathBuf, String> {
    let path = path_override
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    fs::write(&path, render_toml(cfg))
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok(path)
}

pub fn render_toml(cfg: &JarvisConfig) -> String {
    format!(
        r#"# Jarvis CUA pluggable model configuration (1 to 4 models max)
# Location: ~/.config/jarvis-cua/config.toml (override with --config or JARVIS_CONFIG)
#
# Every slot is reached one of three ways. Set the fields for the one you use:
#   local/custom endpoint: url (+ model)
#   cloud API:             url + model + api_key_env (the NAME of the env var holding your key)
#   seat or any program:   command, e.g. your agent CLI. It gets the prompt on stdin ({{image}} is the
#                          screenshot path, {{image_dir}} a private folder holding only that file;
#                          {{wav}} the audio for [stt]) and prints the reply.
# LLM slots (brain, system1, grounder) speak OpenAI-compatible /v1/chat/completions, which local
# servers and the major cloud APIs all serve.
#
# Brain modes:
#   - "standard": vision model (image + text)
#   - "omni":     audio+vision model, skips [stt] (the endpoint must accept input_audio)
#   - "seat":     your MCP agent drives `jarvis-mcp`; set command too so voice and the harness work

[brain]
# Slot 1 (required)
url = "{brain_url}"
model = "{brain_model}"
api_key_env = "{brain_key}"
command = '{brain_command}'
mode = "{brain_mode}"

[stt]
# Slot 2 (optional; skipped when mode = "omni"). url: multipart `file` -> JSON {{"text": ...}}
# (e.g. /v1/audio/transcriptions + model). command: {{wav}} -> transcript on stdout.
# Leave empty to type, or feed text from your own dictation app via `--stdin`.
url = "{stt_url}"
model = "{stt_model}"
api_key_env = "{stt_key}"
command = '{stt_command}'

[system1]
# Slot 3 (optional): fast intent & mid-task voice router. Either a custom server exposing
# /entities, /decide, /route_midtask (e.g. a GLiNER classifier), or any LLM: a /chat/completions
# url, or a command.
url = "{sys1_url}"
model = "{sys1_model}"
api_key_env = "{sys1_key}"
command = '{sys1_command}'

[grounder]
# Slot 4 (optional): visual grounding. A box detector (url ending in "/parse", e.g. OmniParser),
# or any vision LLM that points at a described target: a /chat/completions url, or a command.
# Empty: the brain grounds targets itself, plus OS accessibility Set-of-Mark.
url = "{grounder_url}"
model = "{grounder_model}"
api_key_env = "{grounder_key}"
command = '{grounder_command}'

[controls]
# Global interrupt shortcut (any key or combo, e.g. "Escape", "F12", "Pause", "Super+Escape", "Ctrl+Shift+Space").
# Pressing this key or moving the mouse interrupts the active task and resets cleanly to Listening.
interrupt_hotkey = "{interrupt_hotkey}"
# Explicit permission to drive mouse/keyboard input (toggleable live in the Control Panel UI).
allow_control = {allow_control}
# Keep live command/action log entries across tasks until cleared.
keep_log = {keep_log}
# Local port for the compact Control Panel & Live Log UI.
ui_port = {ui_port}

[inputs]
# The only two sensors Jarvis has. Both are toggleable live in the Control Panel / native UI.
# mic: hands-free voice (microphone capture + voice detection + STT). false = the mic is closed.
mic = {inputs_mic}
# screen: continuous frames and every tool that reads the screen. false = no model sees the screen.
screen = {inputs_screen}
"#,
        inputs_mic = cfg.inputs.mic,
        inputs_screen = cfg.inputs.screen,
        brain_url = cfg.brain.url,
        brain_model = cfg.brain.model,
        brain_key = cfg.brain.api_key_env,
        brain_command = cfg.brain.command,
        sys1_key = cfg.system1.api_key_env,
        sys1_command = cfg.system1.command,
        grounder_key = cfg.grounder.api_key_env,
        grounder_command = cfg.grounder.command,
        brain_mode = if cfg.brain.mode.is_empty() { "standard" } else { &cfg.brain.mode },
        stt_url = cfg.stt.url,
        stt_key = cfg.stt.api_key_env,
        stt_model = cfg.stt.model,
        stt_command = cfg.stt.command,
        sys1_url = cfg.system1.url,
        sys1_model = cfg.system1.model,
        grounder_url = cfg.grounder.url,
        grounder_model = cfg.grounder.model,
        interrupt_hotkey = cfg.controls.interrupt_hotkey,
        allow_control = cfg.controls.allow_control,
        keep_log = cfg.controls.keep_log,
        ui_port = cfg.controls.ui_port,
    )
}

pub fn init_config(force: bool) -> Result<(PathBuf, JarvisConfig, BrainDiscovery), String> {
    let path = default_config_path();
    if path.exists() && !force {
        let existing = load_config(Some(&path));
        let disc = if existing.is_seat() {
            BrainDiscovery::ActiveSeat("configured")
        } else if !existing.brain.api_key_env.is_empty() {
            BrainDiscovery::CloudEnv("configured")
        } else if !existing.brain.url.trim().is_empty() {
            BrainDiscovery::LocalServer
        } else {
            BrainDiscovery::NoneDetected
        };
        return Ok((path, existing, disc));
    }
    let (discovered, disc) = discover_running_config();
    let written = save_config(&discovered, Some(&path))?;
    Ok((written, discovered, disc))
}

fn probe_url(url: &str) -> Result<f64, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("disabled".into());
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| format!("unsupported scheme: {trimmed}"))?;
    let host_port = rest.split('/').next().unwrap_or(rest);
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else if trimmed.starts_with("https://") {
        format!("{host_port}:443")
    } else {
        format!("{host_port}:80")
    };
    let t0 = Instant::now();
    use std::net::ToSocketAddrs;
    let mut addrs = addr
        .to_socket_addrs()
        .map_err(|e| format!("DNS/addr error for {addr}: {e}"))?;
    let sock = addrs.next().ok_or_else(|| format!("no address for {addr}"))?;
    TcpStream::connect_timeout(&sock, Duration::from_millis(800))
        .map_err(|e| format!("unreachable ({e})"))?;
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

/// One-line brain status for the UI: Ok(label) when usable, Err(reason + next step) otherwise.
pub fn brain_health(cfg: &JarvisConfig) -> Result<String, String> {
    if !cfg.brain.command.trim().is_empty() {
        return Ok(format!("command `{}`", cfg.brain.command.trim()));
    }
    if cfg.is_seat() {
        return Ok("MCP host agent (seat; set [brain] command for voice)".into());
    }
    if cfg.brain.url.trim().is_empty() {
        return Err("no brain model configured. Start a local model server or set an API key, then run `jarvis-live init --force`".into());
    }
    let ms = probe_url(&cfg.brain.url)
        .map_err(|e| format!("{} is {e}. Start that server or run `jarvis-live init --force` to re-detect", cfg.brain.url))?;
    let key = cfg.brain.api_key_env.trim();
    if !key.is_empty() && JarvisConfig::resolve_api_key(key).is_none() {
        return Err(format!("{} needs ${key}, which is not set", cfg.brain.url));
    }
    Ok(format!("{} reachable ({ms:.0} ms)", cfg.brain.model))
}

/// Where the global interrupt hotkey can't work, so the UI can say so instead of silently ignoring it.
pub fn hotkey_platform_warning() -> Option<&'static str> {
    if !cfg!(target_os = "linux") {
        return Some("Global interrupt hotkey isn't supported on this OS yet. Use Interrupt & Listen, or move the mouse.");
    }
    if std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v.eq_ignore_ascii_case("wayland")) {
        return Some("Wayland session: the global hotkey is only seen while an X11/XWayland window has focus. Moving the mouse always interrupts.");
    }
    None
}

pub fn run_doctor(cfg: &JarvisConfig) -> bool {
    let path = default_config_path();
    println!("Jarvis CUA Doctor");
    println!(
        "  config : {} ({})",
        path.display(),
        if path.exists() { "found" } else { "using defaults; run `jarvis-live init`" }
    );
    let mode_label = if cfg.is_seat() {
        "seat (MCP host agent acts as Brain)"
    } else if cfg.is_omni() {
        "omni (direct audio+vision)"
    } else {
        "standard (STT + VLM)"
    };
    println!("  mode   : {mode_label}");
    println!("  models : {}/4 active slots", cfg.active_model_count());

    // One real request per configured slot, in the same format the live loop sends.
    let jpeg = test_screenshot();
    let brain_ok = match doctor_brain(cfg, &jpeg) {
        Ok(msg) => {
            println!("  [OK]   brain     -> {msg}");
            true
        }
        Err(e) => {
            println!("  [FAIL] brain     -> {e}");
            false
        }
    };

    let mut stt_ok = true;
    if cfg.is_omni() {
        println!("  [--]   stt       -> skipped (omni mode active)");
    } else if !cfg.stt.is_set() {
        println!("  [--]   stt       -> off (optional)");
    } else {
        let target = if cfg.stt.command.trim().is_empty() { cfg.stt.url.clone() } else { format!("command `{}`", cfg.stt.command) };
        match crate::duplex::stt_self_test(&cfg.stt) {
            Ok(ms) => println!("  [OK]   stt       -> {target} (transcribed a test clip in {ms:.0} ms)"),
            Err(e) => {
                stt_ok = false;
                println!("  [FAIL] stt       -> {e}");
            }
        }
    }

    let mut sys1_ok = true;
    if !cfg.system1.is_set() {
        println!("  [--]   system1   -> off (optional)");
    } else {
        match crate::llm::decide_with_gliner(&cfg.system1, "scroll down") {
            Some((intent, _, ms)) => println!("  [OK]   system1   -> {} (routed \"scroll down\" as {intent} in {ms:.0} ms)", describe(&cfg.system1)),
            None => {
                sys1_ok = false;
                println!("  [FAIL] system1   -> {} gave no routing decision for \"scroll down\"", describe(&cfg.system1));
            }
        }
    }

    let mut grounder_ok = true;
    if cfg.grounder_is_box_detector() {
        match probe_url(&cfg.grounder.url) {
            Ok(ms) => println!("  [OK]   grounder  -> {} box detector reachable ({ms:.0} ms)", cfg.grounder.url),
            Err(e) => {
                grounder_ok = false;
                println!("  [FAIL] grounder  -> {} ({e})", cfg.grounder.url);
            }
        }
    } else if !cfg.grounder.is_set() {
        println!("  [--]   grounder  -> off (optional; the brain grounds click targets)");
    } else {
        let t0 = Instant::now();
        match jarvis_core::slot::ground_point(&cfg.grounder.target(), &cfg.grounder.model, cfg.grounder.key().as_deref(), "the black square", &jpeg, [320, 200]) {
            Ok(hit) => println!(
                "  [OK]   grounder  -> {} ({} in {:.0} ms)",
                describe(&cfg.grounder),
                hit.map_or("answered: not found".into(), |(x, y)| format!("pointed at {x},{y}; square spans 200-260,60-120")),
                t0.elapsed().as_secs_f64() * 1000.0
            ),
            Err(e) => {
                grounder_ok = false;
                println!("  [FAIL] grounder  -> {e}");
            }
        }
    }
    brain_ok && stt_ok && sys1_ok && grounder_ok
}

/// One real request against a single configured slot, in the format the live loop uses. This is
/// the same check `doctor` runs, exposed so the UI's "Test" button does exactly the same thing.
pub fn probe_slot(cfg: &JarvisConfig, slot: &str) -> Result<String, String> {
    let jpeg = test_screenshot();
    match slot {
        "brain" => doctor_brain(cfg, &jpeg),
        "stt" => crate::duplex::stt_self_test(&cfg.stt)
            .map(|ms| format!("transcribed a test clip in {ms:.0} ms")),
        "system1" => crate::llm::decide_with_gliner(&cfg.system1, "scroll down")
            .map(|(intent, _, ms)| format!("routed \"scroll down\" as {intent} in {ms:.0} ms"))
            .ok_or_else(|| "gave no routing decision for \"scroll down\"".to_string()),
        "grounder" => {
            if cfg.grounder_is_box_detector() {
                return probe_url(&cfg.grounder.url).map(|ms| format!("box detector reachable ({ms:.0} ms)"));
            }
            let t0 = Instant::now();
            jarvis_core::slot::ground_point(&cfg.grounder.target(), &cfg.grounder.model, cfg.grounder.key().as_deref(), "the black square", &jpeg, [320, 200])
                .map(|hit| format!("{} in {:.0} ms", hit.map_or("answered: not found".into(), |(x, y)| format!("pointed at {x},{y}; square spans 200-260,60-120")), t0.elapsed().as_secs_f64() * 1000.0))
        }
        other => Err(format!("unknown slot '{other}'")),
    }
}

fn describe(s: &SlotConfig) -> String {
    let t = s.target();
    let how = if !jarvis_core::slot::is_url(&t) {
        format!("command `{t}`")
    } else if s.key().is_some() {
        format!("{t} (API key ${})", s.api_key_env.trim())
    } else {
        t
    };
    if s.model.trim().is_empty() { how } else { format!("{how} [{}]", s.model.trim()) }
}

/// A small white "screen" with a black square at x 200-260, y 60-120.
fn test_screenshot() -> Vec<u8> {
    let img = image::RgbImage::from_fn(320, 200, |x, y| {
        if (200..260).contains(&x) && (60..120).contains(&y) { image::Rgb([0, 0, 0]) } else { image::Rgb([255, 255, 255]) }
    });
    let mut out = std::io::Cursor::new(Vec::new());
    let _ = image::DynamicImage::ImageRgb8(img).write_to(&mut out, image::ImageFormat::Jpeg);
    out.into_inner()
}

fn doctor_brain(cfg: &JarvisConfig, jpeg: &[u8]) -> Result<String, String> {
    let b = &cfg.brain;
    let target = b.target();
    if target.is_empty() {
        return Err(if cfg.is_seat() {
            "seat mode: your MCP agent can drive `jarvis-mcp`, but the voice loop and harness need [brain] command = '<your agent CLI>'".into()
        } else {
            "no brain configured. Start a model server, set an API key, or set [brain] command, then `jarvis-live init --force`".into()
        });
    }
    if !b.api_key_env.trim().is_empty() && b.key().is_none() {
        return Err(format!("{target} needs ${}, which is not set", b.api_key_env.trim()));
    }
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let slot = SlotConfig { url: b.url.clone(), model: b.model.clone(), api_key_env: b.api_key_env.clone(), command: b.command.clone() };
    let turn = crate::llm::ask_vlm_turn(
        &target,
        &b.model,
        "Connectivity check: describe the screenshot in a few words and finish with tool \"done\".",
        &b64,
        "",
        &[],
        None,
        None,
        0,
        None,
        b.key().as_deref(),
    )?;
    Ok(format!("{} (answered a test turn in {:.0} ms: tool={})", describe(&slot), turn.inference_ms, turn.tool))
}


/// `jarvis-mcp` flags for a point grounder. Keys travel as env var names, never values.
pub fn grounder_mcp_args(g: &SlotConfig) -> Vec<String> {
    let target = g.target();
    if target.is_empty() {
        return Vec::new();
    }
    let flag = if jarvis_core::slot::is_url(&target) { "--grounder-url" } else { "--grounder-command" };
    let mut a = vec![flag.to_string(), target];
    for (f, v) in [("--grounder-model", &g.model), ("--grounder-key-env", &g.api_key_env)] {
        if !v.trim().is_empty() {
            a.push(f.into());
            a.push(v.trim().to_string());
        }
    }
    a
}

pub fn print_mcp_setup_json(cfg: &JarvisConfig) {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(if cfg!(windows) { "jarvis-mcp.exe" } else { "jarvis-mcp" })))
        .filter(|p| p.exists())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "jarvis-mcp".into());

    let mut mcp_args = vec!["--live".to_string()];
    if cfg.grounder_is_box_detector() {
        mcp_args.push("--omniparser-url".into());
        mcp_args.push(cfg.grounder.url.clone());
    }
    mcp_args.extend(grounder_mcp_args(&cfg.point_grounder()));
    if !cfg.system1.url.trim().is_empty() {
        mcp_args.push("--gliner-url".into());
        mcp_args.push(cfg.system1.url.clone());
    }
    let snippet = serde_json::json!({
        "mcpServers": {
            "jarvis-cua": {
                "command": exe,
                "args": mcp_args
            }
        }
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&snippet).unwrap_or_default()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_default_on_parse_and_round_trip() {
        assert!(JarvisConfig::default().inputs.mic && JarvisConfig::default().inputs.screen);
        let mut c = parse_toml("[inputs]
mic = false
screen = true
");
        assert!(!c.inputs.mic && c.inputs.screen);
        c.inputs.screen = false;
        let back = parse_toml(&render_toml(&c));
        assert_eq!(back.inputs, c.inputs);
        // Old config files without [inputs] keep both sensors on.
        assert!(parse_toml("[brain]
mode = \"standard\"
").inputs.mic);
    }

    #[test]
    fn parses_omni_and_grounder_slots_from_toml() {
        let raw = r#"
            [brain]
            url = "http://127.0.0.1:9100/v1/chat/completions" # vLLM-Omni
            model = "Qwen/Qwen3-Omni-30B-A3B-Instruct"
            api_key_env = "OMNI_API_KEY"
            mode = "omni"

            [grounder]
            url = "http://127.0.0.1:9101/v1/chat/completions"
            model = "UI-TARS-1.5-7B"

            [stt]
            url = ""
        "#;
        let cfg = parse_toml(raw);
        assert!(cfg.is_omni());
        assert_eq!(cfg.brain.url, "http://127.0.0.1:9100/v1/chat/completions");
        assert_eq!(cfg.brain.model, "Qwen/Qwen3-Omni-30B-A3B-Instruct");
        assert_eq!(cfg.brain.api_key_env, "OMNI_API_KEY");
        assert_eq!(cfg.grounder.url, "http://127.0.0.1:9101/v1/chat/completions");
        assert_eq!(cfg.grounder.model, "UI-TARS-1.5-7B");
        assert!(cfg.stt.url.is_empty());
        assert_eq!(cfg.active_model_count(), 2); // omni brain + grounder
    }

    #[test]
    fn picks_vision_brain_over_grounder_and_roundtrips_toml() {
        let models = vec![
            "uground-v1-7b".to_string(),
            "qwen2.5-vl-7b-instruct".to_string(),
            "llama-3.2-3b".to_string(),
        ];
        assert_eq!(
            pick_best_brain_model(&models).as_deref(),
            Some("qwen2.5-vl-7b-instruct")
        );

        let mut cfg = JarvisConfig::default();
        cfg.brain.url = "http://127.0.0.1:11434/v1/chat/completions".into();
        cfg.brain.model = "qwen2.5-vl-7b-instruct".into();
        cfg.system1.url = "http://127.0.0.1:9102/entities".into();
        let reparsed = parse_toml(&render_toml(&cfg));
        assert_eq!(reparsed.brain.url, cfg.brain.url);
        assert_eq!(reparsed.brain.model, cfg.brain.model);
        assert_eq!(reparsed.system1.url, cfg.system1.url);

        let seat_cfg = parse_toml("[brain]\nmode = \"seat\"\n");
        assert!(seat_cfg.is_seat());
        assert_eq!(seat_cfg.active_model_count(), 1);
    }

    #[test]
    fn stt_command_round_trips_with_quotes_and_hash() {
        let mut cfg = JarvisConfig::default();
        cfg.stt.command = r#"my-stt --lang "en" --tag #1 {wav}"#.into();
        cfg.stt.model = "any-model".into();
        let back = parse_toml(&render_toml(&cfg));
        assert_eq!(back.stt.command, cfg.stt.command);
        assert_eq!(back.stt.model, "any-model");
        assert!(back.stt.is_set());

        // Every slot keeps all three access types across save/load.
        cfg.brain.command = r#"agent -p --flag "x" {image}"#.into();
        cfg.system1 = SlotConfig { url: "https://api.example/v1/chat/completions".into(), model: "m".into(), api_key_env: "K1".into(), ..Default::default() };
        cfg.grounder = SlotConfig { command: "ground {image}".into(), api_key_env: "K2".into(), ..Default::default() };
        let back = parse_toml(&render_toml(&cfg));
        assert_eq!(back.brain.command, cfg.brain.command);
        assert_eq!(back.system1, cfg.system1);
        assert_eq!(back.grounder, cfg.grounder);
        assert_eq!(back.grounder.target(), "ground {image}");
    }
}
