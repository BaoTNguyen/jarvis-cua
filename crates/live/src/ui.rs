//! Pure-Rust compact Control Panel & Live Log UI served on `127.0.0.1:<ui_port>`.
//!
//! Provides:
//! - Live command & action log with "Keep log" toggle and Clear button
//! - Customizable global interrupt hotkey capture (any key or modifier combo)
//! - Explicit "Allow Computer Use" permission gate (live-synced to duplex)
//! - Active model slot chips, mic/ambient-noise status, target window, and Interrupt button

use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::config::{JarvisConfig, load_config, save_config};
use crate::hotkey::parse_hotkey;
use crate::runs_store::{inspect_run, is_safe_segment, list_runs};

#[derive(Debug, Clone)]
pub struct UiLogEntry {
    pub ts: String,
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct UiModelChip {
    pub slot: String,
    pub label: String,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub status: String,
    pub current_task: String,
    pub pending_steps: Vec<String>,
    pub active_window: String,
    pub audio_status: String,
    pub interrupt_hotkey: String,
    pub allow_control: bool,
    pub keep_log: bool,
    pub models: Vec<UiModelChip>,
    pub logs: VecDeque<UiLogEntry>,
}

impl UiState {
    pub fn from_config(cfg: &JarvisConfig) -> Self {
        // Chip label: the model name if known, else how the slot is reached.
        let label = |sl: &crate::config::SlotConfig, off: &str| -> String {
            if !sl.is_set() {
                off.into()
            } else if !sl.command.trim().is_empty() {
                "Command".into()
            } else if !sl.model.trim().is_empty() {
                sl.model.trim().into()
            } else if sl.key().is_some() || !sl.api_key_env.trim().is_empty() {
                "API".into()
            } else {
                "Endpoint".into()
            }
        };
        let brain = crate::config::SlotConfig {
            url: cfg.brain.url.clone(),
            model: cfg.brain.model.clone(),
            api_key_env: cfg.brain.api_key_env.clone(),
            command: cfg.brain.command.clone(),
        };
        let brain_off = if cfg.is_seat() { "Seat (MCP Host)" } else { "Unassigned" };
        let mut brain_label = label(&brain, brain_off);
        if cfg.is_omni() && brain.is_set() {
            brain_label.push_str(" [omni]");
        }
        let models = vec![
            UiModelChip { slot: "Brain".into(), label: brain_label, active: cfg.is_seat() || brain.is_set() },
            UiModelChip {
                slot: "STT".into(),
                label: if cfg.is_omni() { "Skipped (Omni)".into() } else { label(&cfg.stt, "Off / --stdin") },
                active: !cfg.is_omni() && cfg.stt.is_set(),
            },
            UiModelChip { slot: "System 1".into(), label: label(&cfg.system1, "Off"), active: cfg.system1.is_set() },
            UiModelChip {
                slot: "Grounder".into(),
                label: if cfg.grounder_is_box_detector() { "Box detector".into() } else { label(&cfg.grounder, "Brain + OS SoM") },
                active: cfg.grounder.is_set(),
            },
        ];

        Self {
            status: if cfg.controls.allow_control {
                "LISTENING".into()
            } else {
                "LOCKED".into()
            },
            current_task: String::new(),
            pending_steps: Vec::new(),
            active_window: "Desktop".into(),
            audio_status: "Ready".into(),
            interrupt_hotkey: cfg.controls.interrupt_hotkey.clone(),
            allow_control: cfg.controls.allow_control,
            keep_log: cfg.controls.keep_log,
            models,
            logs: VecDeque::new(),
        }
    }

    pub fn push_log(&mut self, kind: &str, message: impl Into<String>) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        self.logs.push_back(UiLogEntry {
            ts: format!("{h:02}:{m:02}:{s:02}"),
            kind: kind.to_string(),
            message: message.into(),
        });
        while self.logs.len() > 250 {
            self.logs.pop_front();
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "current_task": self.current_task,
            "pending_steps": self.pending_steps,
            "active_window": self.active_window,
            "audio_status": self.audio_status,
            "interrupt_hotkey": self.interrupt_hotkey,
            "allow_control": self.allow_control,
            "keep_log": self.keep_log,
            "models": self.models.iter().map(|m| json!({
                "slot": m.slot,
                "label": m.label,
                "active": m.active
            })).collect::<Vec<_>>(),
            "logs": self.logs.iter().map(|l| json!({
                "ts": l.ts,
                "kind": l.kind,
                "message": l.message
            })).collect::<Vec<_>>(),
        })
    }
}

pub struct UiHandles {
    pub state: Arc<Mutex<UiState>>,
    pub allow_control: Arc<AtomicBool>,
    pub hotkey_spec: Arc<Mutex<String>>,
    /// Live mic/screen switches shared with the capture threads.
    pub inputs: Arc<crate::inputs::InputFlags>,
    pub config_path: Option<PathBuf>,
    pub on_interrupt: Arc<dyn Fn() + Send + Sync>,
}

/// Spawn the pure-Rust Control Panel HTTP server on `127.0.0.1:<port>`.
/// Returns the actual bound URL (e.g. `http://127.0.0.1:8765`).
pub fn spawn_ui_server(
    port: u16,
    handles: Arc<UiHandles>,
    stop: Arc<AtomicBool>,
) -> Option<String> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
        .ok()?;
    let actual_port = listener.local_addr().ok()?.port();
    let _ = listener.set_nonblocking(true);
    let url = format!("http://127.0.0.1:{actual_port}");

    std::thread::Builder::new()
        .name("jarvis-ui-server".into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        // One thread per request: a model "Test" can take a minute and must not
                        // freeze the panel's 1-second state polling.
                        let h = handles.clone();
                        std::thread::spawn(move || handle_http(&mut stream, &h));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        })
        .ok()?;

    Some(url)
}

fn write_http_bytes(
    stream: &mut std::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// Reads one HTTP request: headers, then exactly `Content-Length` body bytes. A client may send the
/// headers and the body in separate TCP packets (PowerShell's Invoke-RestMethod does), so a single
/// `read()` can return a request whose body has not arrived yet.
fn read_request(stream: &mut std::net::TcpStream) -> Option<Vec<u8>> {
    const MAX: usize = 256 * 1024;
    let mut data: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(head_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..head_end]).to_ascii_lowercase();
            let want = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                .unwrap_or(0)
                .min(MAX);
            if data.len() >= head_end + 4 + want {
                return Some(data);
            }
        }
        if data.len() > MAX {
            return Some(data);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return (!data.is_empty()).then_some(data),
            Ok(n) => data.extend_from_slice(&chunk[..n]),
            // Timed out waiting for more: handle what we have (e.g. a GET with no body).
            Err(_) => return (!data.is_empty()).then_some(data),
        }
    }
}

fn handle_http(stream: &mut std::net::TcpStream, handles: &UiHandles) {
    let raw = match read_request(stream) {
        Some(r) => r,
        None => return,
    };
    let req = String::from_utf8_lossy(&raw);
    let mut lines = req.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or(raw_path);
    let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

    // History & Artifact endpoints (`GET /api/runs`, `GET /api/runs/<id>`, `GET /runs/<id>/<file>`)
    if method == "GET" && path == "/api/runs" {
        let items = list_runs(Path::new("runs"), 60);
        let payload = json!({ "runs": items }).to_string();
        write_http_bytes(stream, "200 OK", "application/json", payload.as_bytes());
        return;
    }
    if method == "GET" && let Some(run_id) = path.strip_prefix("/api/runs/") {
        if let Some(detail) = inspect_run(Path::new("runs"), run_id) {
            let payload = detail.to_string();
            write_http_bytes(stream, "200 OK", "application/json", payload.as_bytes());
        } else {
            write_http_bytes(
                stream,
                "404 Not Found",
                "application/json",
                br#"{"error":"run not found"}"#,
            );
        }
        return;
    }
    if method == "GET" && let Some(rest) = path.strip_prefix("/runs/") {
        if let Some((run_id, file_name)) = rest.split_once('/')
            && is_safe_segment(run_id)
            && is_safe_segment(file_name)
        {
            let fp = Path::new("runs").join(run_id).join(file_name);
            let mime = match file_name {
                "flamegraph.html" => Some("text/html; charset=utf-8"),
                "flamegraph.svg" => Some("image/svg+xml"),
                "flamegraph.png" | "contact_sheet.png" => Some("image/png"),
                "task_replay.mp4" => Some("video/mp4"),
                "trace_perfetto.json" | "diagnosis.json" | "episode_summary.json" => {
                    Some("application/json")
                }
                _ => None,
            };
            if let Some(ct) = mime
                && let Ok(bytes) = fs::read(&fp)
            {
                write_http_bytes(stream, "200 OK", ct, &bytes);
                return;
            }
        }
        write_http_bytes(stream, "404 Not Found", "text/plain", b"artifact not found");
        return;
    }

    let (status, content_type, resp_body) = match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let init_json = handles
                .state
                .lock()
                .map(|s| s.to_json().to_string())
                .unwrap_or_else(|_| "{}".into());
            let html = CONTROL_PANEL_HTML.replace("__INITIAL_STATE_JSON__", &init_json);
            ("200 OK", "text/html; charset=utf-8", html)
        }
        ("GET", "/api/state") => {
            let payload = handles
                .state
                .lock()
                .map(|s| {
                    let mut v = s.to_json();
                    // Live truth comes from the shared switches (a capture thread may have
                    // switched an input off on its own, e.g. the microphone vanished).
                    v["inputs"] = json!({"mic": handles.inputs.mic_on(), "screen": handles.inputs.screen_on()});
                    v.to_string()
                })
                .unwrap_or_else(|_| "{}".into());
            ("200 OK", "application/json", payload)
        }
        ("POST", "/api/permission") => {
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let allowed = v.get("allow_control").and_then(|b| b.as_bool()).unwrap_or(false);
            handles.allow_control.store(allowed, Ordering::Relaxed);
            if let Ok(mut st) = handles.state.lock() {
                st.allow_control = allowed;
                if allowed && st.status == "LOCKED" {
                    st.status = "LISTENING".into();
                } else if !allowed {
                    st.status = "LOCKED".into();
                }
                st.push_log(
                    "SYS",
                    if allowed {
                        "Computer use permission GRANTED"
                    } else {
                        "Computer use permission REVOKED (read-only mode)"
                    },
                );
            }
            persist_controls(handles);
            ("200 OK", "application/json", json!({"ok": true, "allow_control": allowed}).to_string())
        }
        ("POST", "/api/inputs") => {
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let (mic, screen) = (v.get("mic").and_then(|b| b.as_bool()), v.get("screen").and_then(|b| b.as_bool()));
            if mic.is_none() && screen.is_none() {
                return write_http_bytes(stream, "400 Bad Request", "application/json", json!({"ok": false, "error": "send mic and/or screen as booleans"}).to_string().as_bytes());
            }
            handles.inputs.set(mic, screen);
            if let Ok(mut st) = handles.state.lock() {
                let f = |b: bool| if b { "ON" } else { "OFF" };
                if let Some(m) = mic {
                    st.push_log("SYS", format!("Hands-free voice {}", f(m)));
                }
                if let Some(sc) = screen {
                    st.push_log("SYS", format!("Screen input {}", f(sc)));
                }
            }
            persist_controls(handles);
            ("200 OK", "application/json", json!({"ok": true, "mic": handles.inputs.mic_on(), "screen": handles.inputs.screen_on()}).to_string())
        }
        ("GET", "/api/attach") => {
            let cfg = load_config(handles.config_path.as_deref());
            let cands: Vec<Value> = crate::attach::discover().iter().map(|c| c.to_json()).collect();
            let slot = |sl: &crate::config::SlotConfig| if sl.is_set() { json!(sl.model.trim().rsplit(['/', '\\']).next().filter(|m| !m.is_empty()).unwrap_or(if sl.command.trim().is_empty() { "endpoint" } else { "command" })) } else { Value::Null };
            let brain = crate::config::SlotConfig { url: cfg.brain.url.clone(), model: cfg.brain.model.clone(), api_key_env: cfg.brain.api_key_env.clone(), command: cfg.brain.command.clone() };
            ("200 OK", "application/json", json!({
                "candidates": cands,
                "current": {"brain": slot(&brain), "stt": slot(&cfg.stt), "system1": slot(&cfg.system1), "grounder": slot(&cfg.grounder)},
            }).to_string())
        }
        ("POST", "/api/attach") | ("POST", "/api/attach/test") => {
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let (slot, id) = (v["slot"].as_str().and_then(crate::attach::Slot::parse), v["id"].as_str());
            let (Some(slot), Some(id)) = (slot, id) else {
                return write_http_bytes(stream, "400 Bad Request", "application/json", json!({"ok": false, "error": "send slot (brain|stt|system1|grounder) and id"}).to_string().as_bytes());
            };
            if path.ends_with("/test") {
                let r = crate::attach::test_candidate(handles.config_path.as_deref(), slot, id);
                ("200 OK", "application/json", match r {
                    Ok(m) => json!({"ok": true, "result": m}),
                    Err(e) => json!({"ok": false, "error": e}),
                }.to_string())
            } else {
                match crate::attach::use_candidate(handles.config_path.as_deref(), slot, id) {
                    Ok(m) => {
                        if let Ok(mut st) = handles.state.lock() {
                            st.push_log("SYS", format!("Attached: {m} (applies next session)"));
                        }
                        ("200 OK", "application/json", json!({"ok": true, "message": m, "applies": "next session"}).to_string())
                    }
                    Err(e) => ("400 Bad Request", "application/json", json!({"ok": false, "error": e}).to_string()),
                }
            }
        }
        ("POST", "/api/hotkey") => {
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let raw = v.get("hotkey").and_then(|s| s.as_str()).unwrap_or("");
            if let Some(parsed) = parse_hotkey(raw) {
                if let Ok(mut hk) = handles.hotkey_spec.lock() {
                    *hk = parsed.raw.clone();
                }
                if let Ok(mut st) = handles.state.lock() {
                    st.interrupt_hotkey = parsed.raw.clone();
                    st.push_log("SYS", format!("Interrupt hotkey updated to {}", parsed.raw));
                }
                persist_controls(handles);
                ("200 OK", "application/json", json!({"ok": true, "hotkey": parsed.raw}).to_string())
            } else {
                ("400 Bad Request", "application/json", json!({"ok": false, "error": "invalid key"}).to_string())
            }
        }
        ("POST", "/api/keep-log") => {
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let keep = v.get("keep_log").and_then(|b| b.as_bool()).unwrap_or(true);
            if let Ok(mut st) = handles.state.lock() {
                st.keep_log = keep;
            }
            persist_controls(handles);
            ("200 OK", "application/json", json!({"ok": true, "keep_log": keep}).to_string())
        }
        ("POST", "/api/clear-log") => {
            if let Ok(mut st) = handles.state.lock() {
                st.logs.clear();
            }
            ("200 OK", "application/json", json!({"ok": true}).to_string())
        }
        ("POST", "/api/interrupt") => {
            (handles.on_interrupt)();
            ("200 OK", "application/json", json!({"ok": true}).to_string())
        }
        _ => ("404 Not Found", "text/plain", "not found".into()),
    };

    write_http_bytes(stream, status, content_type, resp_body.as_bytes());
}

fn persist_controls(handles: &UiHandles) {
    let mut cfg = load_config(handles.config_path.as_deref());
    cfg.controls.allow_control = handles.allow_control.load(Ordering::Relaxed);
    if let Ok(hk) = handles.hotkey_spec.lock() {
        cfg.controls.interrupt_hotkey = hk.clone();
    }
    if let Ok(st) = handles.state.lock() {
        cfg.controls.keep_log = st.keep_log;
    }
    cfg.inputs.mic = handles.inputs.mic_on();
    cfg.inputs.screen = handles.inputs.screen_on();
    let _ = save_config(&cfg, handles.config_path.as_deref());
}

const CONTROL_PANEL_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Jarvis CUA — Control Panel</title>
<style>
  :root {
    --bg: #0b0f17;
    --card: #121826;
    --card-2: #172033;
    --border: #243047;
    --text: #e6edf7;
    --muted: #8ea0bd;
    --green: #22c55e;
    --amber: #f59e0b;
    --red: #ef4444;
    --cyan: #38bdf8;
    --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
    --sans: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    background: var(--bg);
    color: var(--text);
    font-family: var(--sans);
    font-size: 13px;
    line-height: 1.45;
    padding: 16px;
  }
  .shell {
    max-width: 580px;
    margin: 0 auto;
    display: flex;
    flex-direction: column;
    gap: 12px;
    transition: max-width .18s ease;
  }
  .shell.wide { max-width: 1020px; }
  .tabs {
    display: inline-flex;
    background: #0d1320;
    border: 1px solid var(--border);
    border-radius: 9px;
    padding: 3px;
    gap: 3px;
  }
  .tab-btn {
    border: none;
    background: transparent;
    color: var(--muted);
    font-size: 12px;
    font-weight: 600;
    padding: 5px 12px;
    border-radius: 6px;
    cursor: pointer;
    transition: background .15s, color .15s;
  }
  .tab-btn.active { background: var(--card-2); color: var(--text); box-shadow: inset 0 0 0 1px #33415c; }
  .tab-btn:hover:not(.active) { color: var(--text); }
  .tab-badge {
    font-family: var(--mono);
    font-size: 10px;
    margin-left: 4px;
    padding: 1px 5px;
    border-radius: 999px;
    background: #1e293b;
    color: #93c5fd;
  }
  .hist-toolbar { display: flex; gap: 8px; align-items: center; margin-bottom: 10px; }
  .hist-search {
    flex: 1;
    background: #0d1320;
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 7px 11px;
    color: var(--text);
    font-size: 12px;
    outline: none;
  }
  .hist-search:focus { border-color: var(--cyan); }
  .hist-layout {
    display: grid;
    grid-template-columns: 310px 1fr;
    gap: 12px;
    align-items: start;
  }
  @media (max-width: 780px) { .hist-layout { grid-template-columns: 1fr; } }
  .run-list {
    display: flex;
    flex-direction: column;
    gap: 7px;
    max-height: 640px;
    overflow-y: auto;
    padding-right: 4px;
  }
  .run-item {
    background: #0d1320;
    border: 1px solid var(--border);
    border-radius: 9px;
    padding: 9px 11px;
    cursor: pointer;
    transition: border-color .15s, background .15s;
  }
  .run-item:hover { border-color: #3b527a; background: #131c2e; }
  .run-item.selected { border-color: var(--cyan); background: #132036; }
  .run-title { font-weight: 600; font-size: 12.5px; color: #f1f5f9; margin-bottom: 4px; display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; }
  .run-meta { display: flex; flex-wrap: wrap; gap: 5px; align-items: center; font-size: 10.5px; color: var(--muted); font-family: var(--mono); }
  .pill { padding: 1px 6px; border-radius: 999px; font-size: 10px; font-weight: 700; font-family: var(--mono); }
  .pill.passed, .pill.completed { background: rgba(34,197,94,0.16); color: #86efac; }
  .pill.failed, .pill.interrupted { background: rgba(239,68,68,0.16); color: #fca5a5; }
  .pill.saved, .pill.shutdown { background: rgba(148,163,184,0.16); color: #cbd5e1; }
  .pill.mod { background: rgba(56,189,248,0.14); color: #7dd3fc; }
  .detail-pane { display: flex; flex-direction: column; gap: 12px; min-width: 0; }
  .fg-frame {
    width: 100%;
    height: 410px;
    border: 1px solid var(--border);
    border-radius: 8px;
    background: #0d1117;
  }
  .proof-grid { display: grid; grid-template-columns: 1fr; gap: 10px; }
  .proof-img { width: 100%; border-radius: 8px; border: 1px solid var(--border); display: block; }
  .proof-video { width: 100%; border-radius: 8px; border: 1px solid var(--border); background: #000; }
  .turn-row {
    background: #0d1320;
    border: 1px solid var(--border);
    border-radius: 7px;
    padding: 7px 9px;
    font-size: 11.5px;
    margin-bottom: 6px;
  }
  .turn-head { display: flex; justify-content: space-between; font-family: var(--mono); font-size: 11px; color: var(--cyan); margin-bottom: 3px; }
  .turn-obs { color: #cbd5e1; margin-bottom: 3px; }
  .turn-cmd { font-family: var(--mono); font-size: 11px; color: #86efac; word-break: break-word; }
  .fail-box { background: rgba(239,68,68,0.1); border: 1px solid rgba(239,68,68,0.35); border-radius: 8px; padding: 8px 10px; font-size: 12px; color: #fecaca; }
  .header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 12px 14px;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .dot {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    background: var(--green);
    box-shadow: 0 0 10px var(--green);
  }
  .dot.locked { background: var(--amber); box-shadow: 0 0 10px var(--amber); }
  .dot.acting { background: var(--cyan); box-shadow: 0 0 10px var(--cyan); }
  .dot.stopped { background: var(--red); box-shadow: 0 0 10px var(--red); }
  .title { font-weight: 700; font-size: 15px; letter-spacing: -0.01em; }
  .status-pill {
    font-family: var(--mono);
    font-size: 11px;
    font-weight: 600;
    padding: 3px 9px;
    border-radius: 999px;
    background: rgba(34,197,94,0.14);
    color: var(--green);
    border: 1px solid rgba(34,197,94,0.35);
  }
  .status-pill.locked { background: rgba(245,158,11,0.14); color: var(--amber); border-color: rgba(245,158,11,0.35); }
  .status-pill.acting { background: rgba(56,189,248,0.14); color: var(--cyan); border-color: rgba(56,189,248,0.35); }
  .header-right { display: flex; align-items: center; gap: 8px; }
  .btn {
    border: 1px solid var(--border);
    background: var(--card-2);
    color: var(--text);
    border-radius: 8px;
    padding: 6px 11px;
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
    transition: background .15s, border-color .15s;
  }
  .btn:hover { background: #1e2a42; border-color: #36496b; }
  .btn.danger { background: rgba(239,68,68,0.14); border-color: rgba(239,68,68,0.45); color: #fca5a5; }
  .btn.danger:hover { background: rgba(239,68,68,0.24); }
  .btn.primary { background: rgba(56,189,248,0.16); border-color: rgba(56,189,248,0.45); color: #bae6fd; }
  .btn.recording { background: rgba(245,158,11,0.2); border-color: var(--amber); color: #fde68a; }
  .grid {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 12px;
  }
  @media (max-width: 520px) { .grid { grid-template-columns: 1fr; } }
  .card {
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 13px 14px;
  }
  .card-label {
    font-size: 11px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--muted);
    margin-bottom: 8px;
    display: flex;
    align-items: center;
    justify-content: space-between;
  }
  .perm-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }
  .perm-title { font-weight: 600; font-size: 13px; }
  .perm-sub { font-size: 11px; color: var(--muted); margin-top: 2px; }
  .switch {
    position: relative;
    width: 44px;
    height: 24px;
    flex-shrink: 0;
  }
  .switch input { opacity: 0; width: 0; height: 0; }
  .slider {
    position: absolute;
    inset: 0;
    border-radius: 999px;
    background: #2b364d;
    border: 1px solid #3c4c6b;
    cursor: pointer;
    transition: .2s;
  }
  .slider:before {
    content: "";
    position: absolute;
    height: 18px;
    width: 18px;
    left: 2px;
    top: 2px;
    border-radius: 50%;
    background: #e2e8f0;
    transition: .2s;
  }
  input:checked + .slider { background: rgba(34,197,94,0.35); border-color: var(--green); }
  input:checked + .slider:before { transform: translateX(20px); background: var(--green); }
  .hotkey-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  kbd {
    font-family: var(--mono);
    font-size: 12px;
    font-weight: 700;
    background: #0d1320;
    border: 1px solid #33415c;
    border-bottom-width: 2px;
    border-radius: 6px;
    padding: 4px 10px;
    color: #f8fafc;
  }
  .hint { font-size: 11px; color: var(--muted); margin-top: 8px; }
  .task-box {
    background: #0d1320;
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 9px 11px;
    font-weight: 500;
    color: #f1f5f9;
    min-height: 36px;
  }
  .task-box.idle { color: var(--muted); font-style: italic; }
  .queue {
    margin-top: 6px;
    font-size: 11px;
    color: var(--cyan);
  }
  .log-controls {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .keep-toggle {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 11px;
    color: var(--muted);
    text-transform: none;
    letter-spacing: 0;
    font-weight: 500;
    cursor: pointer;
  }
  .log-box {
    background: #090d15;
    border: 1px solid var(--border);
    border-radius: 8px;
    height: 195px;
    overflow-y: auto;
    padding: 8px 10px;
    font-family: var(--mono);
    font-size: 11.5px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .log-row { display: flex; gap: 8px; align-items: baseline; }
  .log-ts { color: #64748b; flex-shrink: 0; }
  .log-kind {
    font-weight: 700;
    font-size: 10px;
    padding: 1px 5px;
    border-radius: 4px;
    flex-shrink: 0;
    background: #1e293b;
    color: #cbd5e1;
  }
  .log-kind.VOICE { background: rgba(56,189,248,0.16); color: #7dd3fc; }
  .log-kind.ACT { background: rgba(34,197,94,0.16); color: #86efac; }
  .log-kind.STOP { background: rgba(239,68,68,0.18); color: #fca5a5; }
  .log-kind.SYS { background: rgba(245,158,11,0.16); color: #fde68a; }
  .log-msg { color: #dbe5f3; word-break: break-word; }
  .meta-strip {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .chip {
    font-size: 11px;
    padding: 3px 8px;
    border-radius: 6px;
    background: #0d1320;
    border: 1px solid var(--border);
    color: var(--muted);
  }
  .chip.on { border-color: rgba(34,197,94,0.4); color: #d1fae5; }
  .chip b { color: var(--text); font-weight: 600; }
</style>
</head>
<body>
<div class="shell" id="appShell">
  <div class="header">
    <div class="brand">
      <div id="statusDot" class="dot"></div>
      <div class="title">Jarvis CUA</div>
      <span id="statusPill" class="status-pill">LISTENING</span>
    </div>
    <div class="header-right">
      <div class="tabs">
        <button class="tab-btn active" id="tabLiveBtn">Live</button>
        <button class="tab-btn" id="tabHistoryBtn">History <span class="tab-badge" id="histCount">0</span></button>
      </div>
      <button class="btn danger" id="interruptBtn" title="Interrupt current task and reset to Listening">Interrupt &amp; Listen</button>
    </div>
  </div>

  <div id="liveView" style="display:flex;flex-direction:column;gap:12px;">

  <div class="grid">
    <div class="card">
      <div class="card-label"><span>Computer Use Permission</span></div>
      <div class="perm-row">
        <div>
          <div class="perm-title" id="permTitle">Locked (Read-Only)</div>
          <div class="perm-sub" id="permSub">Grant access before Jarvis drives mouse &amp; keyboard.</div>
        </div>
        <label class="switch">
          <input type="checkbox" id="permToggle" />
          <span class="slider"></span>
        </label>
      </div>
    </div>

    <div class="card">
      <div class="card-label"><span>Inputs</span></div>
      <div class="perm-row">
        <div>
          <div class="perm-title" id="micTitle">Hands-free voice: off</div>
          <div class="perm-sub" id="micSub">Microphone is closed. Type commands instead.</div>
        </div>
        <label class="switch">
          <input type="checkbox" id="micToggle" />
          <span class="slider"></span>
        </label>
      </div>
      <div class="perm-row" style="margin-top:10px">
        <div>
          <div class="perm-title" id="screenTitle">Screen: off</div>
          <div class="perm-sub" id="screenSub">No model can see the screen.</div>
        </div>
        <label class="switch">
          <input type="checkbox" id="screenToggle" />
          <span class="slider"></span>
        </label>
      </div>
    </div>

    <div class="card">
      <div class="card-label"><span>Attach models</span><button id="scanBtn" class="btn" style="margin-left:auto">Scan</button></div>
      <div class="perm-sub" id="attachHint">Finds models and agents already running on this machine. Changes apply the next time a session starts.</div>
      <div id="attachList" style="margin-top:8px"></div>
      <div class="perm-sub" id="attachMsg" style="margin-top:6px"></div>
    </div>

    <div class="card">
      <div class="card-label"><span>Interrupt Shortcut</span></div>
      <div class="hotkey-row">
        <kbd id="hotkeyBadge">Escape</kbd>
        <button class="btn primary" id="setHotkeyBtn">Change Hotkey</button>
      </div>
      <div class="hint" id="hotkeyHint">Press shortcut or move mouse to stop &amp; return to Listening.</div>
    </div>
  </div>

  <div class="card">
    <div class="card-label">
      <span>Current Command</span>
      <span id="windowTarget" style="text-transform:none;letter-spacing:0;font-weight:500;">Desktop</span>
    </div>
    <div id="currentTask" class="task-box idle">Waiting for voice or typed command...</div>
    <div id="queueBox" class="queue" style="display:none;"></div>
  </div>

  <div class="card">
    <div class="card-label">
      <span>Action Log</span>
      <div class="log-controls">
        <label class="keep-toggle">
          <input type="checkbox" id="keepLogToggle" checked /> Keep log
        </label>
        <button class="btn" id="clearLogBtn" style="padding:3px 8px;font-size:11px;">Clear</button>
      </div>
    </div>
    <div id="logBox" class="log-box"></div>
  </div>

  <div class="card">
    <div class="card-label">
      <span>Active Models &amp; Audio</span>
      <span id="audioStatus" style="text-transform:none;letter-spacing:0;font-weight:500;color:#7dd3fc;">Mic: Ready</span>
    </div>
    <div id="modelChips" class="meta-strip"></div>
  </div>
  </div><!-- /liveView -->

  <div id="historyView" style="display:none;">
    <div class="card">
      <div class="card-label">
        <span>Saved Episodes &amp; Flame Graphs (Finalized Runs Only)</span>
        <span style="text-transform:none;letter-spacing:0;font-weight:500;color:var(--muted);">Active live sessions commit after 15s idle or on stop/shutdown</span>
      </div>
      <div class="hist-toolbar">
        <input id="histSearch" class="hist-search" placeholder="Filter by task, transcript, modality, or status..." />
        <button class="btn primary" id="refreshHistBtn">Refresh</button>
      </div>
      <div class="hist-layout">
        <div id="runList" class="run-list">
          <div style="color:var(--muted);font-style:italic;padding:12px;">Loading saved runs...</div>
        </div>
        <div id="runDetail" class="detail-pane">
          <div class="card" style="color:var(--muted);font-style:italic;">Select a saved episode on the left to inspect its interactive flame graph, transcripts, turns, and visual proof.</div>
        </div>
      </div>
    </div>
  </div>
</div>

<script>
let capturingHotkey = false;
let lastLogCount = -1;
let activeTab = "live";
let cachedRuns = [];
let selectedRunId = null;

const $ = (id) => document.getElementById(id);

function escHtml(s) {
  return String(s || "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
}

function fmtTs(unixSec) {
  if (!unixSec) return "";
  try {
    const d = new Date(unixSec * 1000);
    return d.toLocaleString(undefined, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
  } catch (_) { return ""; }
}

function switchTab(tab) {
  activeTab = tab;
  $("liveView").style.display = tab === "live" ? "flex" : "none";
  $("historyView").style.display = tab === "history" ? "block" : "none";
  $("tabLiveBtn").classList.toggle("active", tab === "live");
  $("tabHistoryBtn").classList.toggle("active", tab === "history");
  $("appShell").classList.toggle("wide", tab === "history");
  if (tab === "history") loadRuns();
}

$("tabLiveBtn").addEventListener("click", () => switchTab("live"));
$("tabHistoryBtn").addEventListener("click", () => switchTab("history"));
$("refreshHistBtn").addEventListener("click", () => loadRuns());
$("histSearch").addEventListener("input", () => renderRunList());

async function loadRuns() {
  try {
    const r = await fetch("/api/runs");
    const d = await r.json();
    cachedRuns = d.runs || [];
    $("histCount").textContent = String(cachedRuns.length);
    renderRunList();
    if (!selectedRunId && cachedRuns.length > 0) {
      selectRun(cachedRuns[0].id);
    }
  } catch (_) {}
}

function renderRunList() {
  const q = ($("histSearch").value || "").trim().toLowerCase();
  const filtered = cachedRuns.filter((r) => {
    if (!q) return true;
    const hay = `${r.task} ${(r.transcripts || []).join(" ")} ${r.modality} ${r.status} ${r.id}`.toLowerCase();
    return hay.includes(q);
  });
  const box = $("runList");
  if (filtered.length === 0) {
    box.innerHTML = `<div style="color:var(--muted);font-style:italic;padding:12px;">No saved episodes match.</div>`;
    return;
  }
  box.innerHTML = filtered.map((r) => `
    <div class="run-item ${r.id === selectedRunId ? "selected" : ""}" data-id="${escHtml(r.id)}">
      <div class="run-title">${escHtml(r.task)}</div>
      <div class="run-meta">
        <span class="pill ${escHtml(r.status)}">${escHtml(r.status)}</span>
        <span class="pill mod">${escHtml(r.modality)}</span>
        <span>${r.turns || 0}t</span>
        <span>${r.wall_ms ? (r.wall_ms / 1000).toFixed(1) + "s" : ""}</span>
        <span>${escHtml(fmtTs(r.ts))}</span>
      </div>
    </div>
  `).join("");
  box.querySelectorAll(".run-item").forEach((el) => {
    el.addEventListener("click", () => selectRun(el.getAttribute("data-id")));
  });
}

async function selectRun(id) {
  selectedRunId = id;
  renderRunList();
  const pane = $("runDetail");
  pane.innerHTML = `<div class="card" style="color:var(--muted);">Loading ${escHtml(id)}...</div>`;
  try {
    const r = await fetch("/api/runs/" + encodeURIComponent(id));
    const d = await r.json();
    const arts = d.artifacts || {};
    let html = `<div class="card">
      <div class="card-label">
        <span>Episode Summary</span>
        <span style="font-family:var(--mono);font-size:11px;color:var(--muted);text-transform:none;">${escHtml(d.id)}</span>
      </div>
      <div style="font-size:14px;font-weight:700;margin-bottom:6px;">${escHtml(d.task)}</div>
      <div class="run-meta" style="margin-bottom:8px;">
        <span class="pill ${escHtml(d.status)}">${escHtml(d.status)}</span>
        <span class="pill mod">${escHtml(d.modality)}</span>
        <span>Turns: ${d.turns || 0}</span>
        <span>Wall: ${d.wall_ms ? (d.wall_ms / 1000).toFixed(2) + "s" : "n/a"}</span>
        ${d.voice && d.voice.wer_vs_spoken != null ? `<span>WER: ${(d.voice.wer_vs_spoken * 100).toFixed(1)}%</span>` : ""}
      </div>
      <div style="display:flex;gap:8px;flex-wrap:wrap;">
        ${arts.flamegraph_html ? `<a class="btn primary" href="${arts.flamegraph_html}" target="_blank" style="text-decoration:none;">Open Full Flame Graph</a>` : ""}
        ${arts.flamegraph_png ? `<a class="btn" href="${arts.flamegraph_png}" target="_blank" style="text-decoration:none;">Flame Graph PNG</a>` : ""}
        ${arts.trace_perfetto ? `<a class="btn" href="${arts.trace_perfetto}" download style="text-decoration:none;">Download Perfetto JSON</a>` : ""}
      </div>
    </div>`;

    if (d.failures && d.failures.length > 0) {
      html += `<div class="fail-box"><b>Failures (${d.failures.length}):</b><br/>` +
        d.failures.map((f) => `• <code>${escHtml(f.code)}</code>: ${escHtml(f.summary)}`).join("<br/>") +
        `</div>`;
    }

    if (arts.flamegraph_html) {
      html += `<div class="card">
        <div class="card-label"><span>Interactive Flame Graph</span></div>
        <iframe class="fg-frame" src="${arts.flamegraph_html}"></iframe>
      </div>`;
    } else if (arts.flamegraph_png) {
      html += `<div class="card">
        <div class="card-label"><span>Flame Graph</span></div>
        <img class="proof-img" src="${arts.flamegraph_png}" />
      </div>`;
    }

    if (d.transcripts && d.transcripts.length > 0) {
      html += `<div class="card">
        <div class="card-label"><span>Voice Transcripts</span></div>
        ${d.transcripts.map((t) => `<div class="turn-row" style="font-family:var(--mono);">"${escHtml(t)}"</div>`).join("")}
      </div>`;
    }

    if (arts.contact_sheet_png || arts.task_replay_mp4) {
      html += `<div class="card"><div class="card-label"><span>Visual Proof</span></div><div class="proof-grid">`;
      if (arts.task_replay_mp4) {
        html += `<video class="proof-video" controls src="${arts.task_replay_mp4}"></video>`;
      }
      if (arts.contact_sheet_png) {
        html += `<img class="proof-img" src="${arts.contact_sheet_png}" />`;
      }
      html += `</div></div>`;
    }

    if (d.turn_log && d.turn_log.length > 0) {
      html += `<div class="card"><div class="card-label"><span>Turn-by-Turn Execution (${d.turn_log.length})</span></div>` +
        d.turn_log.map((t) => `<div class="turn-row">
          <div class="turn-head"><span>Turn ${t.turn || "?"} · ${escHtml(t.tool || "")}</span><span>${t.inference_ms ? Math.round(t.inference_ms) + " ms" : ""}</span></div>
          ${t.observation ? `<div class="turn-obs">${escHtml(t.observation)}</div>` : ""}
          ${t.commands && t.commands.length ? `<div class="turn-cmd">${escHtml(JSON.stringify(t.commands))}</div>` : ""}
          ${t.act_summary ? `<div style="color:var(--muted);font-size:10.5px;margin-top:2px;">${escHtml(t.act_summary)}</div>` : ""}
        </div>`).join("") + `</div>`;
    }

    pane.innerHTML = html;
  } catch (e) {
    pane.innerHTML = `<div class="fail-box">Failed to load run details: ${escHtml(e)}</div>`;
  }
}

// Shortcut recorder: hold any combination, saved when every key is released.
let hkMods = new Set(), hkKeys = [], hkHeld = new Set();
const HK_MODS = { Control: "Ctrl", Alt: "Alt", Shift: "Shift", Meta: "Super" };

function hkName(e) {
  if (e.key === " ") return "Space";
  if (e.key === "+") return "Plus";
  // e.code keeps Shift+1 as "1", not "!"
  if (/^Key[A-Z]$/.test(e.code)) return e.code.slice(3);
  if (/^Digit\d$/.test(e.code)) return e.code.slice(5);
  return e.key;
}

function hkCombo() {
  const mods = ["Ctrl", "Alt", "Shift", "Super"].filter(m => hkMods.has(m));
  return [...mods, ...hkKeys].join("+");
}

function setCapturing(on) {
  capturingHotkey = on;
  hkMods = new Set(); hkKeys = []; hkHeld = new Set();
  $("setHotkeyBtn").textContent = on ? "Hold keys, then release..." : "Change Hotkey";
  $("setHotkeyBtn").classList.toggle("recording", on);
  $("hotkeyHint").textContent = on
    ? "Hold any combination (e.g. Escape, F12, Ctrl+Shift+Space, Ctrl+J+K), then release."
    : "Press shortcut or move mouse to stop & return to Listening.";
}

$("setHotkeyBtn").addEventListener("click", (e) => {
  setCapturing(!capturingHotkey);
  e.currentTarget.blur(); // keep Space/Enter from re-clicking it
});

window.addEventListener("keydown", (e) => {
  if (!capturingHotkey) return;
  e.preventDefault();
  e.stopPropagation();
  hkHeld.add(e.code);
  if (HK_MODS[e.key]) hkMods.add(HK_MODS[e.key]);
  else if (!hkKeys.includes(hkName(e))) hkKeys.push(hkName(e));
  $("setHotkeyBtn").textContent = hkCombo();
}, true);

window.addEventListener("keyup", async (e) => {
  if (!capturingHotkey) return;
  e.preventDefault();
  e.stopPropagation();
  hkHeld.delete(e.code);
  if (hkHeld.size) return;
  const combo = hkCombo();
  setCapturing(false);
  if (!combo) return;
  $("hotkeyHint").textContent = "Saved! Press shortcut or move mouse to stop & return to Listening.";
  await fetch("/api/hotkey", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ hotkey: combo })
  });
  poll();
}, true);

$("permToggle").addEventListener("change", async (e) => {
  await fetch("/api/permission", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ allow_control: e.target.checked })
  });
  poll();
});

const SLOTS = [["brain", "Brain"], ["stt", "STT"], ["system1", "System 1"], ["grounder", "Grounder"]];
function esc(t) { return String(t).replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;","'":"&#39;"}[c])); }
async function attachCall(path, slot, id) {
  const r = await fetch(path, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ slot, id }) });
  return r.json();
}
async function scanModels() {
  $("attachMsg").textContent = "Scanning...";
  const d = await (await fetch("/api/attach")).json();
  const cur = d.current || {};
  $("attachHint").textContent = "In use: " + SLOTS.map(([k, n]) => n + " = " + (cur[k] || "off")).join(" | ");
  const box = $("attachList");
  box.innerHTML = "";
  if (!d.candidates.length) box.textContent = "Nothing found. Start a model server (Ollama, LM Studio, ...), set an API key, or install an agent CLI.";
  for (const c of d.candidates) {
    const row = document.createElement("div");
    row.style.cssText = "border-top:1px solid var(--border,#2a3350);padding:8px 0";
    const caps = ["vision:" + c.vision, c.stt === "yes" ? "speech" : "", c.note].filter(Boolean).join(" · ");
    row.innerHTML = "<div class='perm-title'>" + esc(c.label) + " <span class='perm-sub'>" + esc(c.source) + "</span></div><div class='perm-sub'>" + esc(caps) + "</div>";
    const btns = document.createElement("div");
    btns.style.cssText = "display:flex;flex-wrap:wrap;gap:6px;margin-top:6px";
    for (const [slot, name] of SLOTS) {
      const why = c.slots[slot];
      const use = document.createElement("button");
      use.className = "btn"; use.textContent = "Use as " + name; use.disabled = !!why; use.title = why || "";
      use.onclick = async () => { const r = await attachCall("/api/attach", slot, c.id); $("attachMsg").textContent = r.ok ? "Saved: " + r.message + " (applies next session)" : r.error; if (r.ok) scanModels(); };
      const test = document.createElement("button");
      test.className = "btn"; test.textContent = "Test"; test.disabled = !!why; test.title = why || "Runs a real request, saves nothing";
      test.onclick = async () => { test.textContent = "..."; const r = await attachCall("/api/attach/test", slot, c.id); test.textContent = "Test"; $("attachMsg").textContent = (r.ok ? "[OK] " + name + ": " + r.result : "[FAIL] " + name + ": " + r.error); };
      const wrap = document.createElement("span"); wrap.append(use, test); btns.append(wrap);
    }
    row.append(btns); box.append(row);
  }
  $("attachMsg").textContent = d.candidates.length + " found";
}
$("scanBtn").addEventListener("click", scanModels);

for (const [id, key] of [["micToggle", "mic"], ["screenToggle", "screen"]]) {
  $(id).addEventListener("change", async (e) => {
    await fetch("/api/inputs", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ [key]: e.target.checked })
    });
    poll();
  });
}

$("keepLogToggle").addEventListener("change", async (e) => {
  await fetch("/api/keep-log", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ keep_log: e.target.checked })
  });
});

$("clearLogBtn").addEventListener("click", async () => {
  await fetch("/api/clear-log", { method: "POST" });
  poll();
});

$("interruptBtn").addEventListener("click", async () => {
  await fetch("/api/interrupt", { method: "POST" });
  poll();
});

function renderState(s) {
  const st = (s.status || "LISTENING").toUpperCase();
  $("statusPill").textContent = st;
  $("statusPill").className = "status-pill" + (st === "LOCKED" ? " locked" : (st === "ACTING" || st === "THINKING" ? " acting" : ""));
  $("statusDot").className = "dot" + (st === "LOCKED" ? " locked" : (st === "ACTING" || st === "THINKING" ? " acting" : (st === "INTERRUPTED" ? " stopped" : "")));

  $("permToggle").checked = !!s.allow_control;
  $("permTitle").textContent = s.allow_control ? "Allowed (Active Control)" : "Locked (Read-Only)";
  $("permSub").textContent = s.allow_control
    ? "Jarvis can click, type, and navigate for you."
    : "Grant access before Jarvis drives mouse & keyboard.";

  const inp = s.inputs || { mic: false, screen: false };
  $("micToggle").checked = !!inp.mic;
  $("micTitle").textContent = inp.mic ? "Hands-free voice: on" : "Hands-free voice: off";
  $("micSub").textContent = inp.mic ? "Listening on the microphone. Just speak." : "Microphone is closed. Type commands instead.";
  $("screenToggle").checked = !!inp.screen;
  $("screenTitle").textContent = inp.screen ? "Screen: on" : "Screen: off";
  $("screenSub").textContent = inp.screen ? "Jarvis can see the screen." : "No model can see the screen.";

  if (!capturingHotkey) {
    $("hotkeyBadge").textContent = s.interrupt_hotkey || "Escape";
  }
  $("keepLogToggle").checked = !!s.keep_log;
  $("windowTarget").textContent = "Target: " + (s.active_window || "Desktop");
  $("audioStatus").textContent = "Audio: " + (s.audio_status || "Ready");

  if (s.current_task && s.current_task.trim()) {
    $("currentTask").textContent = s.current_task;
    $("currentTask").classList.remove("idle");
  } else {
    $("currentTask").textContent = s.allow_control
      ? "Listening for voice or typed command..."
      : "Permission locked — toggle Computer Use Permission above to start.";
    $("currentTask").classList.add("idle");
  }

  if (s.pending_steps && s.pending_steps.length > 0) {
    $("queueBox").style.display = "block";
    $("queueBox").textContent = "Queued next: " + s.pending_steps.join(" -> ");
  } else {
    $("queueBox").style.display = "none";
  }

  const chips = (s.models || []).map((m) =>
    `<span class="chip ${m.active ? "on" : ""}"><b>${m.slot}:</b> ${m.label}</span>`
  ).join("");
  $("modelChips").innerHTML = chips;

  const logs = s.logs || [];
  if (logs.length !== lastLogCount) {
    lastLogCount = logs.length;
    const box = $("logBox");
    box.innerHTML = logs.length === 0
      ? `<div style="color:#64748b;font-style:italic;">No actions logged yet.</div>`
      : logs.map((l) =>
          `<div class="log-row"><span class="log-ts">${l.ts}</span><span class="log-kind ${l.kind}">${l.kind}</span><span class="log-msg"></span></div>`
        ).join("");
    const msgs = box.querySelectorAll(".log-msg");
    logs.forEach((l, i) => { if (msgs[i]) msgs[i].textContent = l.message; });
    box.scrollTop = box.scrollHeight;
  }
}

async function poll() {
  try {
    const r = await fetch("/api/state");
    renderState(await r.json());
  } catch (_) {}
}

try { renderState(__INITIAL_STATE_JSON__); } catch (_) {}
poll();
loadRuns();
if (new URLSearchParams(window.location.search).get("tab") === "history") {
  switchTab("history");
}
setInterval(poll, 450);
</script>
</body>
</html>
"#;

#[cfg(test)]
mod inputs_api_tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    fn request(url: &str, method: &str, path: &str, body: &str) -> (u16, String) {
        let addr = url.trim_start_matches("http://");
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        let code = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        (code, out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
    }

    #[test]
    fn inputs_endpoint_toggles_flags_reports_truth_and_persists_to_the_given_config_only() {
        let dir = std::env::temp_dir().join(format!("jarvis-ui-inputs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let cfg = JarvisConfig::default();
        let inputs = crate::inputs::InputFlags::new(cfg.inputs.mic, cfg.inputs.screen);
        let handles = Arc::new(UiHandles {
            state: Arc::new(Mutex::new(UiState::from_config(&cfg))),
            allow_control: Arc::new(AtomicBool::new(false)),
            hotkey_spec: Arc::new(Mutex::new("Escape".into())),
            inputs: inputs.clone(),
            config_path: Some(cfg_path.clone()),
            on_interrupt: Arc::new(|| {}),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let url = spawn_ui_server(0, handles, stop.clone()).expect("ui server");

        let (c, b) = request(&url, "GET", "/api/state", "");
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["inputs"], json!({"mic": true, "screen": true}));

        let (c, _) = request(&url, "POST", "/api/inputs", r#"{"mic":false}"#);
        assert_eq!(c, 200);
        assert!(!inputs.mic_on() && inputs.screen_on(), "only the named input changes");

        let (c, _) = request(&url, "POST", "/api/inputs", r#"{"screen":false,"mic":true}"#);
        assert_eq!(c, 200);
        assert!(inputs.mic_on() && !inputs.screen_on());

        // The state endpoint reports the live flags, even when something else flipped them
        // (a capture thread switching the mic off after a device error).
        inputs.set(Some(false), None);
        let (_, b) = request(&url, "GET", "/api/state", "");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["inputs"], json!({"mic": false, "screen": false}));

        // A client may send headers and body in separate packets (PowerShell does).
        {
            use std::io::Write as _;
            let mut sck = std::net::TcpStream::connect(url.trim_start_matches("http://")).unwrap();
            sck.set_nodelay(true).unwrap();
            sck.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let body = r#"{"mic":false}"#;
            write!(sck, "POST /api/inputs HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            sck.flush().unwrap();
            std::thread::sleep(Duration::from_millis(150)); // body arrives in a later packet
            sck.write_all(body.as_bytes()).unwrap();
            let mut out = String::new();
            let _ = std::io::Read::read_to_string(&mut sck, &mut out);
            assert!(out.contains("200 OK"), "split-packet POST failed: {out}");
            inputs.set(Some(true), Some(false));
        }

        // Nothing to change is a client error, and must not alter anything.
        let (c, _) = request(&url, "POST", "/api/inputs", "{}");
        assert_eq!(c, 400);
        let (c, _) = request(&url, "POST", "/api/inputs", r#"{"mic":"yes"}"#);
        assert_eq!(c, 400);

        // Saved to the config file we passed, and reloadable.
        // The last persisted change was the split-packet POST {mic:false} while screen was off;
        // the direct flag flips in this test are deliberately not saved.
        let saved = crate::config::load_config(Some(&cfg_path));
        assert!(!saved.inputs.mic && !saved.inputs.screen, "{saved:?}");
        stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod attach_api_tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    fn call(url: &str, method: &str, path: &str, body: &str) -> (u16, Value) {
        let mut s = std::net::TcpStream::connect(url.trim_start_matches("http://")).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(s, "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        let code = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        let b = out.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        (code, serde_json::from_str(b).unwrap_or(Value::Null))
    }

    #[test]
    fn attach_endpoints_list_validate_and_never_touch_config_on_errors() {
        let dir = std::env::temp_dir().join(format!("jarvis-ui-attach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let cfg = JarvisConfig::default();
        let handles = Arc::new(UiHandles {
            state: Arc::new(Mutex::new(UiState::from_config(&cfg))),
            allow_control: Arc::new(AtomicBool::new(false)),
            hotkey_spec: Arc::new(Mutex::new("Escape".into())),
            inputs: crate::inputs::InputFlags::new(true, true),
            config_path: Some(cfg_path.clone()),
            on_interrupt: Arc::new(|| {}),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let url = spawn_ui_server(0, handles, stop.clone()).expect("ui server");

        // Listing works on any machine (possibly with zero candidates) and reports slots.
        let (c, v) = call(&url, "GET", "/api/attach", "");
        assert_eq!(c, 200);
        assert!(v["candidates"].is_array(), "{v}");
        for k in ["brain", "stt", "system1", "grounder"] {
            assert!(v["current"].get(k).is_some(), "current.{k} missing: {v}");
        }
        for cand in v["candidates"].as_array().unwrap() {
            assert!(cand["slots"].is_object() && cand["id"].is_string(), "{cand}");
        }

        // Bad requests are 400s and leave no config behind.
        assert_eq!(call(&url, "POST", "/api/attach", "{}").0, 400);
        assert_eq!(call(&url, "POST", "/api/attach", r#"{"slot":"eyes","id":"x"}"#).0, 400);
        let (c, v) = call(&url, "POST", "/api/attach", r#"{"slot":"brain","id":"no-such-model-anywhere"}"#);
        assert_eq!(c, 400);
        assert!(v["error"].as_str().unwrap().contains("nothing attachable"), "{v}");
        assert!(!cfg_path.exists(), "a rejected attach must not write the config");

        // A slow request must not block the panel: state still answers while a test runs.
        let (c, _) = call(&url, "GET", "/api/state", "");
        assert_eq!(c, 200);
        stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
