//! Attach: find models and agents that are ALREADY running on this machine (local servers, cloud
//! API keys in the environment, agent CLIs on PATH, speech models on disk), tell what each one can
//! actually do, and plug it into a Jarvis slot (brain, stt, system1, grounder).
//!
//! Capabilities come from the software itself where it reports them (Ollama `capabilities`,
//! LM Studio model `type`); otherwise they are name heuristics and marked `Unknown`, which the
//! user can settle with a real probe (`probe_slot`).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{JarvisConfig, SlotConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    Yes,
    No,
    /// Not reported by the software; guessed from the name or untested.
    Unknown,
}

impl Cap {
    fn as_str(self) -> &'static str {
        match self {
            Cap::Yes => "yes",
            Cap::No => "no",
            Cap::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// A server on this machine speaking OpenAI-compatible chat completions.
    Local,
    /// A cloud API whose key is in the environment.
    Api,
    /// An agent CLI on PATH, driven as a command.
    Seat,
    /// A speech model file run through transcribe.cpp.
    LocalAsr,
}

impl Via {
    fn as_str(self) -> &'static str {
        match self {
            Via::Local => "local",
            Via::Api => "api",
            Via::Seat => "seat",
            Via::LocalAsr => "local-asr",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: String,
    /// The software that has it loaded: "Ollama", "LM Studio", "Claude Code", "OpenAI API", ...
    pub source: String,
    pub label: String,
    pub via: Via,
    pub slot: SlotConfig,
    pub vision: Cap,
    /// Takes raw audio (omni models).
    pub audio: Cap,
    /// A chat/completions text model.
    pub text: Cap,
    /// A speech-to-text model.
    pub stt: Cap,
    /// False when it cannot be used yet (e.g. a speech model whose runtime is not installed).
    pub ready: bool,
    pub note: String,
}

impl Candidate {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "source": self.source, "label": self.label, "via": self.via.as_str(),
            "vision": self.vision.as_str(), "audio": self.audio.as_str(),
            "text": self.text.as_str(), "stt": self.stt.as_str(),
            "ready": self.ready, "note": self.note,
            "fits": Slot::ALL.iter().filter(|s| fits(**s, self).is_ok()).map(|s| s.name()).collect::<Vec<_>>(),
            // null = usable for that slot, else the reason it is not.
            "slots": Slot::ALL.iter().map(|s| (s.name().to_string(), match fits(*s, self) { Ok(()) => Value::Null, Err(e) => Value::String(e) })).collect::<serde_json::Map<_, _>>(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Brain,
    Stt,
    System1,
    Grounder,
}

impl Slot {
    pub const ALL: [Slot; 4] = [Slot::Brain, Slot::Stt, Slot::System1, Slot::Grounder];
    pub fn name(self) -> &'static str {
        match self {
            Slot::Brain => "brain",
            Slot::Stt => "stt",
            Slot::System1 => "system1",
            Slot::Grounder => "grounder",
        }
    }
    pub fn parse(s: &str) -> Option<Slot> {
        Slot::ALL.into_iter().find(|x| x.name().eq_ignore_ascii_case(s.trim()))
    }
}

// ───────────────────────────── capability heuristics ─────────────────────────────

fn has_any(name: &str, needles: &[&str]) -> bool {
    let l = name.to_ascii_lowercase();
    needles.iter().any(|n| l.contains(n))
}

pub fn name_looks_vision(name: &str) -> bool {
    has_any(
        name,
        &[
            "-vl", "vl-", "vl:", "vision", "llava", "pixtral", "minicpm-v", "internvl", "gemma3", "gemma-3",
            "gemma4", "gemma-4", "moondream", "qwen2.5vl", "qwen3-vl", "mllama", "smolvlm", "ui-tars",
            "uground", "omni", "claude", "gpt-4o", "gpt-5", "gemini",
        ],
    )
}
pub fn name_looks_audio_in(name: &str) -> bool {
    has_any(name, &["omni", "minicpm-o", "qwen2-audio", "voxtral"])
}
pub fn name_looks_asr(name: &str) -> bool {
    has_any(name, &["whisper", "asr", "parakeet", "canary", "sensevoice", "wav2vec", "moonshine"])
}
pub fn name_looks_embedding(name: &str) -> bool {
    has_any(name, &["embed", "bge-", "e5-", "nomic", "gte-", "rerank"])
}

/// Can `c` fill `slot`? `Err` carries the human reason (shown in the UI / CLI).
pub fn fits(slot: Slot, c: &Candidate) -> Result<(), String> {
    if !c.ready {
        return Err(format!("not ready: {}", c.note));
    }
    match slot {
        Slot::Brain => {
            if c.stt == Cap::Yes && c.text != Cap::Yes {
                return Err("a speech model cannot be the brain".into());
            }
            if c.text == Cap::No {
                return Err("not a chat model".into());
            }
            if c.vision == Cap::No {
                return Err("no vision: the brain must see the screen".into());
            }
            Ok(())
        }
        Slot::Grounder => {
            if c.text == Cap::No || c.stt == Cap::Yes {
                return Err("not a vision model".into());
            }
            if c.vision == Cap::No {
                return Err("no vision: the grounder points at things on screen".into());
            }
            Ok(())
        }
        Slot::System1 => {
            if c.text == Cap::No || c.stt == Cap::Yes {
                return Err("not a chat model".into());
            }
            Ok(())
        }
        Slot::Stt => {
            if c.stt == Cap::Yes || (c.stt == Cap::Unknown && c.via != Via::Seat) {
                Ok(())
            } else {
                Err("not a speech-to-text model".into())
            }
        }
    }
}

/// Writes `c` into `slot` of `cfg` after checking it fits. Brain mode becomes `omni` for models
/// that take audio directly (which skips the STT slot).
pub fn assign(cfg: &mut JarvisConfig, slot: Slot, c: &Candidate) -> Result<(), String> {
    fits(slot, c)?;
    let s = &c.slot;
    match slot {
        Slot::Brain => {
            cfg.brain.url = s.url.clone();
            cfg.brain.model = s.model.clone();
            cfg.brain.api_key_env = s.api_key_env.clone();
            cfg.brain.command = s.command.clone();
            cfg.brain.mode = if c.audio == Cap::Yes && c.via == Via::Local { "omni".into() } else { "standard".into() };
        }
        Slot::Stt => cfg.stt = s.clone(),
        Slot::System1 => cfg.system1 = s.clone(),
        Slot::Grounder => cfg.grounder = s.clone(),
    }
    Ok(())
}

// ─────────────────────────────────── discovery ───────────────────────────────────

fn http_get_json(host_port: &str, path: &str) -> Option<Value> {
    let sock = host_port.to_socket_addrs().ok()?.next()?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_millis(400)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n").ok()?;
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let body = raw.split_once("\r\n\r\n")?.1;
    let start = body.find(['{', '['])?;
    serde_json::from_str(body[start..].trim()).ok()
}

/// (display name, host:port) of local servers that speak OpenAI-compatible chat.
pub const LOCAL_SERVERS: [(&str, &str); 6] = [
    ("Ollama", "127.0.0.1:11434"),
    ("LM Studio", "127.0.0.1:1234"),
    ("vLLM", "127.0.0.1:8000"),
    ("llama.cpp server", "127.0.0.1:8080"),
    ("Jan", "127.0.0.1:1337"),
    ("text-generation-webui", "127.0.0.1:5000"),
];

fn local_candidate(source: &str, hp: &str, model: &str, vision: Cap, text: Cap, stt: Cap, note: &str) -> Candidate {
    Candidate {
        id: format!("local:{source}:{model}"),
        source: source.into(),
        label: model.into(),
        via: Via::Local,
        slot: SlotConfig {
            url: format!("http://{hp}/v1/chat/completions"),
            model: model.into(),
            api_key_env: String::new(),
            command: String::new(),
        },
        vision,
        audio: if name_looks_audio_in(model) { Cap::Unknown } else { Cap::No },
        text,
        stt,
        ready: true,
        note: note.into(),
    }
}

fn guess(name: &str) -> (Cap, Cap, Cap) {
    // (vision, text, stt)
    if name_looks_asr(name) {
        return (Cap::No, Cap::No, Cap::Unknown);
    }
    if name_looks_embedding(name) {
        return (Cap::No, Cap::No, Cap::No);
    }
    // Servers that do not report capabilities leave vision unsettled either way: `Test` decides.
    (Cap::Unknown, Cap::Yes, Cap::No)
}

/// Parses an Ollama `/api/tags` body into candidates. Pure, so it is unit tested.
pub fn parse_ollama_tags(hp: &str, v: &Value) -> Vec<Candidate> {
    v["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let name = m["name"].as_str()?;
                    let caps: Vec<&str> = m["capabilities"]
                        .as_array()
                        .map(|c| c.iter().filter_map(|x| x.as_str()).collect())
                        .unwrap_or_default();
                    if caps.is_empty() {
                        let (v, t, s) = guess(name);
                        return Some(local_candidate("Ollama", hp, name, v, t, s, "capabilities not reported; guessed from the name"));
                    }
                    let embeds = caps.contains(&"embedding") && !caps.contains(&"completion");
                    let vision = if caps.contains(&"vision") { Cap::Yes } else { Cap::No };
                    let text = if embeds { Cap::No } else { Cap::Yes };
                    let note = if vision == Cap::No && !embeds {
                        "text-only: cannot be the brain or grounder"
                    } else {
                        ""
                    };
                    Some(local_candidate("Ollama", hp, name, vision, text, Cap::No, note))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Parses LM Studio's `/api/v0/models` (`type`: llm | vlm | embeddings).
pub fn parse_lmstudio_models(hp: &str, v: &Value) -> Vec<Candidate> {
    v["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let id = m["id"].as_str()?;
                    let (vision, text) = match m["type"].as_str() {
                        Some("vlm") => (Cap::Yes, Cap::Yes),
                        Some("llm") => (Cap::No, Cap::Yes),
                        Some("embeddings") => (Cap::No, Cap::No),
                        _ => {
                            let (v, t, _) = guess(id);
                            (v, t)
                        }
                    };
                    let note = if vision == Cap::No && text == Cap::Yes { "text-only: cannot be the brain or grounder" } else { "" };
                    Some(local_candidate("LM Studio", hp, id, vision, text, Cap::No, note))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn scan_local_servers() -> Vec<Candidate> {
    let mut out = Vec::new();
    for (name, hp) in LOCAL_SERVERS {
        let found = match name {
            "Ollama" => http_get_json(hp, "/api/tags").map(|v| parse_ollama_tags(hp, &v)),
            "LM Studio" => http_get_json(hp, "/api/v0/models").map(|v| parse_lmstudio_models(hp, &v)),
            _ => None,
        };
        let cands = match found {
            Some(c) if !c.is_empty() => c,
            _ => {
                // Generic OpenAI-compatible server: only model ids, so capabilities are guesses.
                let ids = crate::config::query_openai_models(hp);
                ids.iter()
                    .map(|id| {
                        let (v, t, s) = guess(id);
                        local_candidate(name, hp, id, v, t, s, "capabilities guessed from the name; use Test")
                    })
                    .collect()
            }
        };
        out.extend(cands);
    }
    out
}

fn on_path(exe: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or(".EXE;.CMD;.BAT".into()).split(';').map(|s| s.to_ascii_lowercase()).collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&paths).find_map(|dir| {
        exts.iter().find_map(|e| {
            let p = dir.join(format!("{exe}{e}"));
            p.is_file().then_some(p)
        })
    })
}

fn scan_seats() -> Vec<Candidate> {
    let mut out = Vec::new();
    if on_path("claude").is_some() {
        out.push(Candidate {
            id: "seat:claude".into(),
            source: "Claude Code".into(),
            label: "Claude (via the signed-in Claude Code CLI)".into(),
            via: Via::Seat,
            slot: SlotConfig {
                url: String::new(),
                model: String::new(),
                api_key_env: String::new(),
                command: "claude -p --model sonnet --allowedTools Read --add-dir {image_dir}".into(),
            },
            vision: Cap::Yes,
            audio: Cap::No,
            text: Cap::Yes,
            stt: Cap::No,
            ready: true,
            note: "uses your Claude Code login (counts against your usage)".into(),
        });
    }
    out
}

fn scan_cloud_keys() -> Vec<Candidate> {
    crate::config::CLOUD_PROVIDERS
        .iter()
        .filter(|(env, _, _)| JarvisConfig::resolve_api_key(env).is_some())
        .map(|(env, url, model)| Candidate {
            id: format!("api:{env}:{model}"),
            source: format!("{} API", env.trim_end_matches("_API_KEY")),
            label: (*model).into(),
            via: Via::Api,
            slot: SlotConfig { url: (*url).into(), model: (*model).into(), api_key_env: (*env).into(), command: String::new() },
            vision: Cap::Yes,
            audio: Cap::No,
            text: Cap::Yes,
            stt: Cap::No,
            ready: true,
            note: format!("key found in ${env}"),
        })
        .collect()
}

pub fn jarvis_home() -> PathBuf {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".jarvis-cua")
}

fn venv_python() -> PathBuf {
    let v = jarvis_home().join("venv");
    if cfg!(windows) { v.join("Scripts").join("python.exe") } else { v.join("bin").join("python") }
}

/// Speech-to-text helper script, shipped inside the binary so an installed copy needs no repo.
const STT_SCRIPT: &str = include_str!("../../../scripts/stt_transcribe.py");

/// Writes the STT helper next to the config and returns its path.
pub fn install_stt_script() -> Result<PathBuf, String> {
    let dir = jarvis_home();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let p = dir.join("stt_transcribe.py");
    std::fs::write(&p, STT_SCRIPT).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
    Ok(p)
}

/// Speech models (GGUF) already on disk, e.g. the Nemotron ASR model the Handy app downloads.
pub fn find_asr_models() -> Vec<PathBuf> {
    let hub = std::env::var_os("HF_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
            PathBuf::from(home).join(".cache").join("huggingface")
        })
        .join("hub");
    let mut out = Vec::new();
    let Ok(repos) = std::fs::read_dir(&hub) else { return out };
    for repo in repos.flatten() {
        let snaps = repo.path().join("snapshots");
        let Ok(rev_dirs) = std::fs::read_dir(&snaps) else { continue };
        for rev in rev_dirs.flatten() {
            let Ok(files) = std::fs::read_dir(rev.path()) else { continue };
            for f in files.flatten() {
                let p = f.path();
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.ends_with(".gguf") && name_looks_asr(name) && !name.to_ascii_lowercase().contains("silero") {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn scan_local_asr() -> Vec<Candidate> {
    let py = venv_python();
    let runtime_ok = py.is_file();
    find_asr_models()
        .into_iter()
        .map(|model| {
            let fname = model.file_name().and_then(|n| n.to_str()).unwrap_or("model").to_string();
            let script = jarvis_home().join("stt_transcribe.py");
            Candidate {
                id: format!("asr:{fname}"),
                source: "Local speech model".into(),
                label: fname,
                via: Via::LocalAsr,
                slot: SlotConfig {
                    url: String::new(),
                    model: model.to_string_lossy().into_owned(),
                    api_key_env: String::new(),
                    command: format!(
                        "\"{}\" \"{}\" --model \"{}\" {{wav}}",
                        py.display(),
                        script.display(),
                        model.display()
                    ),
                },
                vision: Cap::No,
                audio: Cap::No,
                text: Cap::No,
                stt: Cap::Yes,
                ready: runtime_ok,
                note: if runtime_ok {
                    "runs through transcribe.cpp".into()
                } else {
                    format!("needs the runtime: python -m venv \"{}\" && \"{}\" -m pip install transcribe-cpp", jarvis_home().join("venv").display(), py.display())
                },
            }
        })
        .collect()
}

/// Everything attachable right now. Local servers are probed with short timeouts, so this takes
/// well under a second when nothing is running.
pub fn discover() -> Vec<Candidate> {
    let mut all = Vec::new();
    all.extend(scan_local_servers());
    all.extend(scan_seats());
    all.extend(scan_cloud_keys());
    all.extend(scan_local_asr());
    all
}

/// Must run before a candidate is used: installs the bundled STT helper for speech models.
pub fn prepare_for_use(c: &Candidate) -> Result<(), String> {
    if c.via == Via::LocalAsr {
        install_stt_script()?;
    }
    Ok(())
}

// ─────────────────────────────────────── CLI ───────────────────────────────────────

/// Finds one candidate by exact id, or by a unique case-insensitive match on id/label.
pub fn find<'a>(all: &'a [Candidate], key: &str) -> Result<&'a Candidate, String> {
    if let Some(c) = all.iter().find(|c| c.id == key) {
        return Ok(c);
    }
    let k = key.to_ascii_lowercase();
    let hits: Vec<&Candidate> = all.iter().filter(|c| c.id.to_ascii_lowercase().contains(&k) || c.label.to_ascii_lowercase().contains(&k)).collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("nothing attachable matches '{key}' (run `jarvis-live attach list`)")),
        many => Err(format!("'{key}' matches {} candidates; use a full id:
  {}", many.len(), many.iter().map(|c| c.id.as_str()).collect::<Vec<_>>().join("
  "))),
    }
}

/// Assigns `key` to `slot` in the config at `path` and saves it. Used by the CLI and both UIs.
pub fn use_candidate(path: Option<&std::path::Path>, slot: Slot, key: &str) -> Result<String, String> {
    let all = discover();
    let c = find(&all, key)?;
    prepare_for_use(c)?;
    let mut cfg = crate::config::load_config(path);
    assign(&mut cfg, slot, c)?;
    crate::config::save_config(&cfg, path)?;
    Ok(format!("{} <- {} ({})", slot.name(), c.label, c.source))
}

/// Runs the real slot check against `key` WITHOUT saving anything.
pub fn test_candidate(path: Option<&std::path::Path>, slot: Slot, key: &str) -> Result<String, String> {
    let all = discover();
    let c = find(&all, key)?;
    prepare_for_use(c)?;
    let mut cfg = crate::config::load_config(path);
    assign(&mut cfg, slot, c)?;
    let first = crate::config::probe_slot(&cfg, slot.name());
    // A local server that had unloaded the model spends the first request reloading it (and the
    // client times out); the second request is the honest measurement.
    if first.is_err() && c.via == Via::Local {
        return crate::config::probe_slot(&cfg, slot.name());
    }
    first
}

/// `jarvis-live attach [list [--json] | use <slot> <id> | test <slot> <id>] [--config PATH]`
pub fn cli(args: Vec<String>) -> i32 {
    let mut cfg_path: Option<PathBuf> = None;
    let mut json_out = false;
    let mut pos: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => cfg_path = it.next().map(PathBuf::from),
            "--json" => json_out = true,
            _ => pos.push(a),
        }
    }
    let cmd = pos.first().map(String::as_str).unwrap_or("list");
    let slot_and_key = |pos: &[String]| -> Result<(Slot, String), String> {
        let slot = pos.get(1).and_then(|s| Slot::parse(s)).ok_or("usage: attach use|test <brain|stt|system1|grounder> <id>")?;
        Ok((slot, pos.get(2).cloned().ok_or("missing model id")?))
    };
    let result = match cmd {
        "list" => {
            let all = discover();
            if json_out {
                println!("{}", serde_json::to_string_pretty(&all.iter().map(Candidate::to_json).collect::<Vec<_>>()).unwrap_or_default());
            } else if all.is_empty() {
                println!("Nothing attachable found. Start a model server (Ollama, LM Studio, ...), set an API key, or install an agent CLI.");
            } else {
                for c in &all {
                    let fit: Vec<&str> = Slot::ALL.iter().filter(|s| fits(**s, c).is_ok()).map(|s| s.name()).collect();
                    println!(
                        "{:<10} {:<34} vision={:<7} fits: {}{}
           id: {}",
                        c.source,
                        c.label,
                        c.vision.as_str(),
                        if fit.is_empty() { "-".into() } else { fit.join(", ") },
                        if c.note.is_empty() { String::new() } else { format!("   ({})", c.note) },
                        c.id
                    );
                }
            }
            Ok(())
        }
        "use" => slot_and_key(&pos).and_then(|(s, k)| use_candidate(cfg_path.as_deref(), s, &k)).map(|m| {
            println!("{m}
Saved. It applies the next time a session starts.");
        }),
        "test" => slot_and_key(&pos).and_then(|(s, k)| test_candidate(cfg_path.as_deref(), s, &k)).map(|m| println!("[OK] {m}")),
        other => Err(format!("unknown attach command '{other}' (list | use | test)")),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("attach: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ollama() -> Value {
        json!({"models": [
            {"name": "qwen2.5vl:3b", "capabilities": ["completion", "vision"]},
            {"name": "elephant-1", "capabilities": ["completion", "tools", "thinking"]},
            {"name": "nomic-embed-text", "capabilities": ["embedding"]},
            {"name": "mystery-model"}
        ]})
    }

    fn by<'a>(c: &'a [Candidate], name: &str) -> &'a Candidate {
        c.iter().find(|x| x.label == name).unwrap_or_else(|| panic!("{name} missing"))
    }

    #[test]
    fn ollama_capabilities_decide_which_slots_a_model_can_fill() {
        let c = parse_ollama_tags("127.0.0.1:11434", &ollama());
        let vl = by(&c, "qwen2.5vl:3b");
        for s in [Slot::Brain, Slot::Grounder, Slot::System1] {
            assert!(fits(s, vl).is_ok(), "{s:?}");
        }
        assert!(fits(Slot::Stt, vl).is_err(), "a chat model is not a speech model");

        let text_only = by(&c, "elephant-1");
        assert_eq!(text_only.vision, Cap::No);
        assert!(fits(Slot::System1, text_only).is_ok(), "text-only is fine for the router");
        assert!(fits(Slot::Brain, text_only).unwrap_err().contains("vision"));
        assert!(fits(Slot::Grounder, text_only).is_err());

        let emb = by(&c, "nomic-embed-text");
        for s in Slot::ALL {
            assert!(fits(s, emb).is_err(), "embedding models fill no slot: {s:?}");
        }
    }

    #[test]
    fn unreported_capabilities_are_unknown_not_assumed() {
        let c = parse_ollama_tags("h:1", &ollama());
        let m = by(&c, "mystery-model");
        assert_eq!(m.vision, Cap::Unknown);
        assert!(fits(Slot::Brain, m).is_ok(), "unknown vision is allowed (and can be probed)");
    }

    #[test]
    fn lm_studio_types_map_to_capabilities() {
        let v = json!({"data": [
            {"id": "qwen2-vl-7b", "type": "vlm"}, {"id": "llama-3-8b", "type": "llm"},
            {"id": "text-embedding-x", "type": "embeddings"}
        ]});
        let c = parse_lmstudio_models("h:1", &v);
        assert!(fits(Slot::Brain, by(&c, "qwen2-vl-7b")).is_ok());
        assert!(fits(Slot::Brain, by(&c, "llama-3-8b")).is_err());
        assert!(fits(Slot::System1, by(&c, "llama-3-8b")).is_ok());
        assert!(fits(Slot::System1, by(&c, "text-embedding-x")).is_err());
    }

    #[test]
    fn name_heuristics() {
        assert!(name_looks_vision("Qwen2.5-VL-7B") && name_looks_vision("llava:13b") && name_looks_vision("gemma3:4b"));
        assert!(!name_looks_vision("llama3.1:8b"));
        assert!(name_looks_asr("nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf") && name_looks_asr("whisper-large-v3"));
        assert!(name_looks_embedding("bge-m3") && !name_looks_embedding("gemma3"));
        let (v, t, s) = guess("whisper-small");
        assert_eq!((v, t, s), (Cap::No, Cap::No, Cap::Unknown), "an ASR model is not a chat model");
    }

    #[test]
    fn speech_candidates_fill_only_the_stt_slot_and_need_a_runtime() {
        let mut asr = Candidate {
            id: "asr:x".into(), source: "Local speech model".into(), label: "x.gguf".into(), via: Via::LocalAsr,
            slot: SlotConfig::default(), vision: Cap::No, audio: Cap::No, text: Cap::No, stt: Cap::Yes,
            ready: true, note: String::new(),
        };
        assert!(fits(Slot::Stt, &asr).is_ok());
        for s in [Slot::Brain, Slot::Grounder, Slot::System1] {
            assert!(fits(s, &asr).is_err(), "{s:?}");
        }
        asr.ready = false;
        asr.note = "needs the runtime".into();
        assert!(fits(Slot::Stt, &asr).unwrap_err().contains("not ready"));
    }

    #[test]
    fn assign_writes_the_right_slot_and_sets_omni_only_for_audio_models() {
        let c = parse_ollama_tags("127.0.0.1:11434", &ollama());
        let mut cfg = JarvisConfig::default();
        assign(&mut cfg, Slot::Brain, by(&c, "qwen2.5vl:3b")).unwrap();
        assert_eq!(cfg.brain.model, "qwen2.5vl:3b");
        assert!(cfg.brain.url.ends_with("/v1/chat/completions"));
        assert_eq!(cfg.brain.mode, "standard");
        assert!(assign(&mut cfg, Slot::Brain, by(&c, "elephant-1")).is_err());
        assert_eq!(cfg.brain.model, "qwen2.5vl:3b", "a rejected assignment changes nothing");

        assign(&mut cfg, Slot::System1, by(&c, "elephant-1")).unwrap();
        assert_eq!(cfg.system1.model, "elephant-1");

        let mut omni = by(&c, "qwen2.5vl:3b").clone();
        omni.audio = Cap::Yes;
        assign(&mut cfg, Slot::Brain, &omni).unwrap();
        assert_eq!(cfg.brain.mode, "omni");
    }

    #[test]
    fn seat_and_api_candidates_are_brain_capable_but_never_stt() {
        let seat = Candidate {
            id: "seat:claude".into(), source: "Claude Code".into(), label: "c".into(), via: Via::Seat,
            slot: SlotConfig { command: "claude -p {image}".into(), ..Default::default() },
            vision: Cap::Yes, audio: Cap::No, text: Cap::Yes, stt: Cap::No, ready: true, note: String::new(),
        };
        for s in [Slot::Brain, Slot::Grounder, Slot::System1] {
            assert!(fits(s, &seat).is_ok(), "{s:?}");
        }
        assert!(fits(Slot::Stt, &seat).is_err());
        let mut cfg = JarvisConfig::default();
        assign(&mut cfg, Slot::Brain, &seat).unwrap();
        assert_eq!(cfg.brain.command, "claude -p {image}");
    }

    #[test]
    fn the_bundled_stt_script_is_the_real_one_and_takes_a_model_flag() {
        assert!(STT_SCRIPT.contains("transcribe_cpp") && STT_SCRIPT.contains("--model"));
    }

    #[test]
    fn discovery_never_panics_on_a_machine_with_nothing_running() {
        // Just exercises every scanner; results depend on the machine.
        let all = discover();
        for c in &all {
            assert!(!c.id.is_empty() && !c.label.is_empty());
            let _ = c.to_json();
        }
    }
}
