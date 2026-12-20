//! Clean event-driven State-Machine Coordinator for `jarvis-live`.
//!
//! Eliminates cross-thread mutex & KillSwitch races by funneling all inputs
//! (mic VAD, STT transcripts, stdin, background job completions) through a single
//! `mpsc::Receiver<Event>` owned by the Coordinator loop:
//!
//!   - **Foreground Lane:** Interactive voice + HUD on `:1`. Strictly pauses during
//!     `Listening` / `Transcribing` / `PausedUserTakeover`, so the brain VLM never fires
//!     doomed turns into a latched `KillSwitch`.
//!   - **Background Lane:** Saying `"in the background ..."` or `"background: ..."`
//!     spawns an isolated `jarvis-mcp --background` (`Xephyr`) worker that runs in
//!     parallel without touching the user's physical cursor or window focus.
//!   - **L0 Deterministic Reflex (<10 ms):** Handles `stop`, `cancel`, `new tab`,
//!     `previous tab`, `next tab`, `scroll up/down`, `focus <app>`, `open <target>`
//!     directly without VLM guesswork.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::flamegraph::{SpanRecorder, parse_timing_field};
use crate::runs_store::LiveEpisode;
use base64::Engine as _;
use crate::config::{JarvisConfig, SlotConfig};
use crate::hotkey::spawn_hotkey_watcher;
use crate::hud::{HudState, spawn_hud};
use crate::ui::{UiHandles, UiState, spawn_ui_server};
use crate::llm::{
    ask_vlm, ask_vlm_turn, decide_with_gliner, query_gliner, route_midtask_with_gliner,
};
use crate::mcp_client::McpClient;

use crate::stream_conn::StreamConn;

pub struct DuplexArgs {
    pub live: bool,
    pub background: bool,
    pub hud: bool,
    pub stdin_mode: bool,
    /// Initial state of the hands-free voice input (toggleable live).
    pub mic_on: bool,
    /// Initial state of the screen input (toggleable live).
    pub screen_on: bool,
    pub vad_rms: u32,
    pub vad_silence_ms: u64,
    pub stream_socket: String,
    pub smoke_seconds: f64,
    pub task: String,
    pub endpoint: String,
    pub model: String,
    pub api_key: String,
    pub omni_mode: bool,
    pub system1: SlotConfig,
    pub omniparser_url: String,
    /// Point grounder (already resolved: `[grounder]` or the brain).
    pub grounder: SlotConfig,
    pub stt: SlotConfig,
    pub max_turns: usize,
    pub interrupt_hotkey: String,
    pub allow_control: bool,
    pub keep_log: bool,
    pub ui_port: u16,
    pub config_path: Option<std::path::PathBuf>,
    pub config: Option<JarvisConfig>,
    /// Optional PulseAudio/PipeWire/ALSA source device name (e.g. `jarvis_silent_eval.monitor`)
    /// so silent virtual-voice harness tests exercise the exact live audio+VAD+STT pipeline.
    pub audio_device: String,
    /// Optional explicit output directory for traces, spans, flamegraphs, and turn frames.
    pub run_dir: Option<PathBuf>,
    /// Save each turn's JPEG screenshot into `<run_dir>/frames/turn_NNN.jpg` for video/contact-sheet proof.
    pub save_frames: bool,
    /// Exit cleanly as soon as the active task finishes (used by automated harness runs).
    pub exit_on_done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Listening,
    Transcribing,
    Running,
}

#[derive(Debug)]
enum Event {
    VoiceStart { rms: u32 },
    VoiceUtteranceEnded,
    VoiceTranscript { text: String, stt_ms: f64 },
    VoiceAudioOmni { wav_b64: String, duration_ms: f64 },
    VoiceNoSpeech,
    StdinLine(String),
    PhysicalMouseStop { dist_px: i32 },
    HotkeyStop { hotkey: String },
    BgJobDone { id: u64, task: String, summary: String },
    BgJobError { id: u64, task: String, err: String },
}

fn pcm_s16le_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

#[derive(Default)]
struct DuplexStats {
    frames_rx: AtomicU64,
    frames_changed: AtomicU64,
    audio_chunks: AtomicU64,
}

pub fn rms_s16le(bytes: &[u8]) -> u32 {
    if bytes.len() < 2 {
        return 0;
    }
    let mut sum_sq: u128 = 0;
    let mut count: u128 = 0;
    for chunk in bytes.chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as i64;
        sum_sq += (sample * sample) as u128;
        count += 1;
    }
    if count == 0 {
        return 0;
    }
    ((sum_sq / count) as f64).sqrt() as u32
}

/// 1st-order 120 Hz RC high-pass filter for 16 kHz mono s16le PCM.
/// Strips DC offset, AC/fan hum, and desk thumps before VAD and STT/Omni.
struct HighPass120Hz {
    prev_x: f32,
    prev_y: f32,
}

impl HighPass120Hz {
    fn new() -> Self {
        Self {
            prev_x: 0.0,
            prev_y: 0.0,
        }
    }

    fn process_in_place(&mut self, pcm: &mut [u8]) {
        // alpha = 1 / (1 + 2*pi*120/16000) ≈ 0.955
        const ALPHA: f32 = 0.955;
        for chunk in pcm.chunks_exact_mut(2) {
            let x = i16::from_le_bytes([chunk[0], chunk[1]]) as f32;
            let y = ALPHA * (self.prev_y + x - self.prev_x);
            self.prev_x = x;
            self.prev_y = y;
            let out = y.clamp(i16::MIN as f32, i16::MAX as f32).round() as i16;
            chunk.copy_from_slice(&out.to_le_bytes());
        }
    }
}

/// Computes `(noise_floor_median, noise_p90, start_threshold, keep_threshold)` from
/// startup room-noise RMS samples (40 ms chunks).
fn compute_acoustic_thresholds(samples: &[u32], min_vad: u32) -> (f64, f64, u32, u32) {
    if samples.is_empty() {
        let s = min_vad.max(70);
        return (20.0, 30.0, s, ((s as f64) * 0.65) as u32);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2] as f64;
    let p90_idx = ((sorted.len() - 1) * 90) / 100;
    let p90 = sorted[p90_idx] as f64;
    let start = (median * 3.5)
        .max(p90 * 2.2)
        .max(min_vad.max(70) as f64)
        .clamp(70.0, 1400.0);
    let keep = (start * 0.65).max(median * 2.0).min(start);
    (median, p90, start.round() as u32, keep.round() as u32)
}

/// Soft ambient noise gate for 16 kHz s16le PCM (20 ms sub-frames = 640 bytes):
/// attenuates sub-frames near the room noise floor by -18 dB while keeping speech at 1.0 gain.
fn suppress_ambient_pcm(pcm: &mut [u8], noise_floor: f64) {
    let low = (noise_floor * 1.4).max(15.0);
    let high = (noise_floor * 2.3).max(low + 15.0);
    for frame in pcm.chunks_mut(640) {
        let rms = rms_s16le(frame) as f64;
        let gain = if rms >= high {
            1.0
        } else if rms <= low {
            0.125 // -18 dB suppression of steady room noise
        } else {
            0.125 + 0.875 * ((rms - low) / (high - low))
        };
        if (gain - 1.0).abs() > 1e-3 {
            for s in frame.chunks_exact_mut(2) {
                let v = i16::from_le_bytes([s[0], s[1]]) as f64 * gain;
                let out = v.clamp(i16::MIN as f64, i16::MAX as f64).round() as i16;
                s.copy_from_slice(&out.to_le_bytes());
            }
        }
    }
}

/// Filters short noise/filler utterances (e.g. "Mm-", "uh", "okay") when idle.
pub fn is_filler_utterance(text: &str) -> bool {
    let alnum: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .trim()
        .to_ascii_lowercase();
    if alnum.len() < 4 {
        return true;
    }
    matches!(
        alnum.as_str(),
        "mm" | "mmm" | "mhm" | "uh" | "uhh" | "um" | "umm" | "hm" | "hmm" | "ah" | "oh" | "ok" | "okay" | "yeah" | "yep" | "yup" | "huh"
    )
}

/// Checks if the user explicitly requested a background task (isolated `Xephyr`).
pub fn extract_background_task(utterance: &str) -> Option<String> {
    let trimmed = utterance.trim();
    let low = trimmed.to_ascii_lowercase();
    for prefix in [
        "in the background,",
        "in the background ",
        "background:",
        "background ",
        "run in background:",
        "run in background ",
    ] {
        if low.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim();
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Zero-LLM L0 instant reflex (<10 ms) for deterministic navigation/tab/scroll commands.
pub fn match_l0_reflex(utterance: &str) -> Option<Vec<String>> {
    let clean = utterance
        .trim()
        .trim_matches(|c: char| c == '.' || c == '!' || c == '?')
        .trim();
    let low = clean.to_ascii_lowercase();
    if low.contains(" and ") || low.contains(" then ") {
        return None;
    }
    match low.as_str() {
        "scroll down" | "page down" => return Some(vec!["scroll 500 500 0 -420".into()]),
        "scroll up" | "page up" => return Some(vec!["scroll 500 500 0 420".into()]),
        "new tab" | "open a new tab" | "open new tab" => return Some(vec!["press ctrl+t".into()]),
        "close tab" | "close this tab" => return Some(vec!["press ctrl+w".into()]),
        "next tab" => return Some(vec!["press ctrl+tab".into()]),
        "previous tab"
        | "last tab"
        | "go back to the tab you were in before"
        | "go back to the previous tab" => return Some(vec!["press ctrl+shift+tab".into()]),
        "go back" | "page back" => return Some(vec!["press alt+left".into()]),
        _ => {}
    }
    if let Some(rest) = low
        .strip_prefix("focus ")
        .or_else(|| low.strip_prefix("switch to "))
    {
        let target = rest.trim();
        if !target.is_empty() && target.split_whitespace().count() <= 3 {
            return Some(vec![format!("focus \"{target}\"")]);
        }
    }
    if let Some(rest) = low.strip_prefix("open ") {
        let target = rest.trim();
        if !target.is_empty() && target.split_whitespace().count() == 1 {
            return Some(vec![format!("open \"{target}\"")]);
        }
    }
    if let Some(rest) = low
        .strip_prefix("click on ")
        .or_else(|| low.strip_prefix("click "))
    {
        let label = rest
            .trim()
            .trim_start_matches("the ")
            .trim_end_matches(" button")
            .trim();
        if !label.is_empty() && label.split_whitespace().count() <= 4 {
            return Some(vec![format!("click \"{label}\"")]);
        }
    }
    None
}

fn is_stop_word(utterance: &str) -> bool {
    let low = utterance
        .trim_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
        .to_ascii_lowercase();
    matches!(
        low.as_str(),
        "stop" | "cancel" | "abort" | "never mind" | "nevermind"
    )
}

/// Detects CAPTCHA / anti-bot / human-verification gates so the agent immediately pauses
/// and hands control back to the user instead of clicking a CAPTCHA in a loop.
pub fn is_captcha_observation(obs: &str) -> bool {
    let low = obs.to_ascii_lowercase();
    [
        "captcha",
        "i am human",
        "verify you are human",
        "check the box to continue",
        "bot verification",
        "robot check",
        "cloudflare",
        "turnstile",
    ]
    .iter()
    .any(|k| low.contains(k))
}

/// Detects sensitive payment / auth screens from the model's visual observation
/// so the agent hands control back to the user instead of inventing fake data.
pub fn is_sensitive_handoff_observation(obs: &str) -> bool {
    let low = obs.to_ascii_lowercase();
    [
        "payment details",
        "card number",
        "credit card",
        "debit card",
        "expiration date",
        "security code",
        "cvv",
        "billing address",
        "enter your password",
        "two-factor",
        "verification code",
    ]
    .iter()
    .any(|k| low.contains(k))
}

/// Detects single-step voice commands ("Continue", "Agree", "Click ...") that should
/// stop immediately after 1 verified screen change instead of advancing through subsequent forms.
pub fn is_single_step_command(task: &str) -> bool {
    let low = task
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
        .to_ascii_lowercase();
    matches!(low.as_str(), "continue" | "agree" | "next" | "submit" | "save" | "confirm")
        || (low.starts_with("click ") && !low.contains(" and ") && !low.contains(" then "))
}

/// Parses `[D<n> · <app>] "<title>"` entries from `desktop_context` output.
fn parse_context_windows(os_ctx: &str) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    for line in os_ctx.lines() {
        let trimmed = line.trim();
        let is_active = trimmed.starts_with("ACTIVE_WINDOW:");
        let body = if let Some(rest) = trimmed.strip_prefix("ACTIVE_WINDOW:") {
            rest.trim()
        } else if let Some(rest) = trimmed.strip_prefix("- ") {
            rest.trim()
        } else {
            continue;
        };
        let Some(after_open) = body.strip_prefix('[') else {
            continue;
        };
        let Some((meta, rest)) = after_open.split_once(']') else {
            continue;
        };
        let app = meta
            .split('·')
            .nth(1)
            .unwrap_or(meta)
            .trim()
            .to_ascii_lowercase();
        if app.is_empty() {
            continue;
        }
        let title = rest
            .trim()
            .trim_start_matches('"')
            .split('"')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        out.push((app, title, is_active));
    }
    out
}

/// Parses the primary display geometry `(x, y, width, height)` from `DISPLAYS:` in `desktop_context`.
fn parse_primary_display_rect(os_ctx: &str) -> Option<(f64, f64, f64, f64)> {
    // Format: `DISPLAYS: D1: DP-0 (1920x1080 at 0,206) | D2: ...`
    let line = os_ctx.lines().find(|l| l.starts_with("DISPLAYS:"))?;
    let first = line
        .strip_prefix("DISPLAYS:")?
        .split('|')
        .next()?
        .trim();
    let paren = first.split_once('(')?.1.split_once(')')?.0;
    let (dims, pos) = paren.split_once(" at ")?;
    let (ws, hs) = dims.trim().split_once('x')?;
    let (xs, ys) = pos.trim().split_once(',')?;
    let w = ws.trim().parse::<f64>().ok()?;
    let h = hs.trim().parse::<f64>().ok()?;
    let x = xs.trim().parse::<f64>().ok()?;
    let y = ys.trim().parse::<f64>().ok()?;
    (w > 0.0 && h > 0.0).then_some((x, y, w, h))
}

/// Dynamically infers a focus-lock window substring from the live `BACKGROUND_WINDOWS` list
/// when the task mentions a single running app, or when a browser tab/address shortcut is sent while a shell is active.
/// Returns `None` when the command batch already starts with an explicit `focus`/`open`/`launch`,
/// or when a multi-app task references more than one running window.
fn infer_target_window(task: &str, os_ctx: &str, cmds: &[String]) -> Option<String> {
    if let Some(first) = cmds.first() {
        let fl = first.trim().to_ascii_lowercase();
        if fl.starts_with("focus ") || fl.starts_with("open ") || fl.starts_with("launch ") {
            return None;
        }
    }
    let low_task = task.to_ascii_lowercase();
    let windows = parse_context_windows(os_ctx);

    let has_browser_shortcut = cmds.iter().any(|c| {
        let cl = c.trim().to_ascii_lowercase();
        matches!(
            cl.as_str(),
            "press ctrl+t" | "press ctrl+l" | "press ctrl+tab" | "press ctrl+shift+tab"
        )
    });
    let active_is_browser = active_window_is_browser(os_ctx);
    let task_mentions_browser_step = [
        "new tab",
        "browser",
        "search it up",
        "search for",
        "google",
        "wikipedia",
        "youtube",
        "github",
        "amazon",
        "ebay",
    ]
    .iter()
    .any(|k| low_task.contains(k));

    // Never yank focus away from an already-focused browser back to a non-browser app
    // mentioned earlier in a multi-app task (e.g. "Spotify ... then open a new tab and search").
    if active_is_browser && (has_browser_shortcut || task_mentions_browser_step) {
        return None;
    }

    let mut matched_apps: Vec<String> = Vec::new();
    for (app, title, _) in &windows {
        let app_tok = app.split(['-', '_']).next().unwrap_or(app);
        let hit = if app.len() >= 3 && low_task.contains(app.as_str()) {
            Some(app.clone())
        } else if app_tok.len() >= 4 && low_task.contains(app_tok) {
            Some(app_tok.to_string())
        } else if !title.is_empty()
            && title
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w.len() >= 5 && low_task.contains(w))
        {
            Some(app_tok.to_string())
        } else {
            None
        };
        if let Some(m) = hit && !matched_apps.iter().any(|x| x == &m) {
            matched_apps.push(m);
        }
    }
    if matched_apps.len() == 1 {
        return matched_apps.into_iter().next();
    }

    let active_is_shell = os_ctx
        .lines()
        .find(|l| l.starts_with("ACTIVE_WINDOW:"))
        .is_some_and(|l| {
            let ll = l.to_ascii_lowercase();
            ll.contains("(cwd=") || ll.contains("terminal")
        });
    if has_browser_shortcut && active_is_shell {
        if let Some((app, _, _)) = windows.iter().find(|(a, t, is_act)| {
            !is_act && (a.contains("browser") || t.contains("browser") || a.contains("fox") || a.contains("chrom"))
        }) {
            return Some(app.split(['-', '_']).next().unwrap_or(app).to_string());
        }
    }
    None
}

fn active_window_is_browser(os_ctx: &str) -> bool {
    os_ctx
        .lines()
        .find(|l| l.starts_with("ACTIVE_WINDOW:"))
        .is_some_and(|l| {
            let ll = l.to_ascii_lowercase();
            ll.contains("brave")
                || ll.contains("firefox")
                || ll.contains("chrom")
                || ll.contains("zen")
                || ll.contains("vivaldi")
                || ll.contains("edge")
                || ll.contains("opera")
                || ll.contains("browser")
        })
}

/// Rewrites `open "<url>"` into in-browser address-bar navigation (`ctrl+l`, `type`, `enter`)
/// whenever a browser is already focused, so `xdg-open` never hijacks the session to another browser.
fn rewrite_url_open_for_browser(cmds: Vec<String>, in_browser: bool) -> Vec<String> {
    if !in_browser {
        return cmds;
    }
    let mut out = Vec::with_capacity(cmds.len());
    for c in cmds {
        let trimmed = c.trim();
        let low = trimmed.to_ascii_lowercase();
        if low.starts_with("open ") {
            let arg = trimmed[5..].trim().trim_matches('"').trim_matches('\'');
            let is_url = arg.starts_with("http://")
                || arg.starts_with("https://")
                || (arg.contains('.') && !arg.contains(' ') && !arg.starts_with('/'));
            if is_url {
                out.push("press ctrl+l".into());
                out.push(format!("type \"{arg}\""));
                out.push("press enter".into());
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// Detects incomplete voice fragments so the coordinator holds briefly (up to 2.5s) for the
/// rest of the sentence instead of firing the brain VLM prematurely:
/// - Any utterance ending in a dangling preposition/article ("for", "to", "about", "the", ...)
/// - Short (<= 3 words) utterances ending in a standalone verb ("Now search", "Open", "Click")
fn is_incomplete_fragment(text: &str) -> bool {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect();
    let words: Vec<String> = cleaned
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    let Some(last) = words.last().map(String::as_str) else {
        return false;
    };
    if matches!(
        last,
        "to" | "for" | "on" | "in" | "into" | "at" | "about" | "with" | "called" | "named"
            | "the" | "a" | "an" | "and" | "or" | "then"
    ) {
        return true;
    }
    words.len() <= 3
        && matches!(
            last,
            "search" | "find" | "open" | "click" | "type" | "enter" | "go" | "switch"
        )
}

/// Maps a System 1 router intent + extracted entities into a fast-path command
/// for single-step utterances (returns `None` to escalate to System 2 VLM for compound/visual tasks).
fn gliner_intent_to_cmds(
    utterance: &str,
    intent: &str,
    entities: &Value,
    in_browser: bool,
) -> Option<Vec<String>> {
    let low = utterance.to_ascii_lowercase();
    if low.contains(" and ") || low.contains(" then ") {
        return None;
    }
    let first_ent = |k: &str| -> Option<String> {
        entities[k]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let raw = match intent {
        "scroll_down" => Some(vec!["scroll 500 500 0 -420".into()]),
        "scroll_up" => Some(vec!["scroll 500 500 0 420".into()]),
        "new_tab" => Some(vec!["press ctrl+t".into()]),
        "close_tab" => Some(vec!["press ctrl+w".into()]),
        "prev_tab" => Some(vec!["press ctrl+shift+tab".into()]),
        "next_tab" => Some(vec!["press ctrl+tab".into()]),
        "open_app" => first_ent("app").map(|a| vec![format!("open \"{a}\"")]),
        "focus_window" => first_ent("app").map(|a| vec![format!("focus \"{a}\"")]),
        "navigate_url" => first_ent("url").map(|u| vec![format!("open \"{u}\"")]),
        _ => None,
    };
    raw.map(|cmds| rewrite_url_open_for_browser(cmds, in_browser))
}

/// Checks whether an L0 `desktop_act` response failed so the coordinator can fall back to the VLM.
fn l0_error_reason(res: &Result<Value, String>) -> Option<String> {
    match res {
        Err(e) => Some(e.clone()),
        Ok(val) => {
            let txt = val["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .trim();
            let is_err = val["result"]["isError"].as_bool().unwrap_or(false)
                || txt.contains("DENIED:")
                || txt.contains("FAILED")
                || txt.contains("no installed desktop application")
                || txt.contains("no open window matching")
                || txt.contains("could not locate");
            if is_err {
                Some(txt.lines().next().unwrap_or("L0 action failed").to_string())
            } else {
                None
            }
        }
    }
}

fn parse_frame_dims(header: &str) -> [u32; 2] {
    // Header format: `FRAME: 1280x720 JPEG (...)`
    if let Some(rest) = header.strip_prefix("FRAME: ")
        && let Some(dims) = rest.split_whitespace().next()
        && let Some((ws, hs)) = dims.split_once('x')
        && let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>())
        && w > 0
        && h > 0
    {
        return [w, h];
    }
    [1280, 720]
}

/// Compacts verbose multi-point `stroke` waypoint lists before pushing into VLM `history`
/// so autoregressive decoding reasons from the fresh screenshot instead of copy-pasting
/// previous stroke coordinates.
fn summarize_commands_for_history(cmds: &[String]) -> String {
    let mut parts = Vec::with_capacity(cmds.len());
    for c in cmds {
        let toks: Vec<&str> = c.split_whitespace().collect();
        if let Some(verb) = toks.first()
            && matches!(verb.to_ascii_lowercase().as_str(), "stroke" | "path" | "curve")
            && toks.len() >= 5
        {
            let nums: Vec<i64> = toks[1..]
                .iter()
                .filter_map(|p| {
                    p.trim_matches(|ch: char| matches!(ch, ',' | '(' | ')' | '[' | ']'))
                        .parse::<i64>()
                        .ok()
                })
                .collect();
            if nums.len() >= 4 && nums.len() % 2 == 0 {
                let mut min_x = i64::MAX;
                let mut max_x = i64::MIN;
                let mut min_y = i64::MAX;
                let mut max_y = i64::MIN;
                for pair in nums.chunks_exact(2) {
                    min_x = min_x.min(pair[0]);
                    max_x = max_x.max(pair[0]);
                    min_y = min_y.min(pair[1]);
                    max_y = max_y.max(pair[1]);
                }
                parts.push(format!(
                    "stroke({}pts, x={min_x}..{max_x}, y={min_y}..{max_y})",
                    nums.len() / 2
                ));
                continue;
            }
        }
        parts.push(c.clone());
    }
    format!("[{}]", parts.join(", "))
}

fn sanitize_commands(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut prev_esc = false;
    for c in raw {
        let trimmed = c
            .trim()
            .trim_start_matches(|ch: char| ch == '>' || ch == '-' || ch == '*')
            .trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_esc = trimmed.eq_ignore_ascii_case("press escape")
            || trimmed.eq_ignore_ascii_case("press esc");
        if is_esc && prev_esc {
            continue;
        }
        // Drop degenerate zero-length drags (`drag X Y X Y`)
        let toks: Vec<&str> = trimmed.split_whitespace().collect();
        if toks.len() == 5
            && toks[0].eq_ignore_ascii_case("drag")
            && toks[1] == toks[3]
            && toks[2] == toks[4]
        {
            continue;
        }
        prev_esc = is_esc;
        out.push(trimmed.to_string());
        if out.len() >= 12 {
            break;
        }
    }
    out
}

fn parse_click_xy(cmd: &str) -> Option<(i64, i64)> {
    let mut toks = cmd.split_whitespace();
    let verb = toks.next()?.to_ascii_lowercase();
    if verb != "click" && verb != "double" {
        return None;
    }
    let x = toks.next()?.trim_end_matches(',').parse::<i64>().ok()?;
    let y = toks.next()?.trim_end_matches(',').parse::<i64>().ok()?;
    Some((x, y))
}

/// Detects oscillating/clustered clicks (>= 3 clicks within a 220x220 px area in the last 5 turns)
/// and returns a normalized `[nx1, ny1, nx2, ny2]` crop around that widget for auto-zoom.
pub fn detect_click_cluster(recent: &VecDeque<(i64, i64)>, frame_dims: [u32; 2]) -> Option<[f64; 4]> {
    if recent.len() < 3 {
        return None;
    }
    let fw = (frame_dims[0].max(1)) as f64;
    let fh = (frame_dims[1].max(1)) as f64;
    let slice: Vec<(i64, i64)> = recent.iter().rev().take(5).copied().collect();
    let (cx, cy) = slice[0];
    let clustered: Vec<(i64, i64)> = slice
        .into_iter()
        .filter(|(x, y)| (x - cx).abs() <= 220 && (y - cy).abs() <= 220)
        .collect();
    if clustered.len() < 3 {
        return None;
    }
    let min_x = clustered.iter().map(|p| p.0).min().unwrap_or(cx) as f64;
    let max_x = clustered.iter().map(|p| p.0).max().unwrap_or(cx) as f64;
    let min_y = clustered.iter().map(|p| p.1).min().unwrap_or(cy) as f64;
    let max_y = clustered.iter().map(|p| p.1).max().unwrap_or(cy) as f64;
    let mid_x = (min_x + max_x) / 2.0;
    let mid_y = (min_y + max_y) / 2.0;
    let half_w = ((max_x - min_x) / 2.0 + 160.0).max(200.0);
    let half_h = ((max_y - min_y) / 2.0 + 120.0).max(140.0);

    let nx1 = ((mid_x - half_w) / fw).clamp(0.0, 0.70);
    let ny1 = ((mid_y - half_h) / fh).clamp(0.0, 0.70);
    let nx2 = ((mid_x + half_w) / fw).clamp(nx1 + 0.25, 1.0);
    let ny2 = ((mid_y + half_h) / fh).clamp(ny1 + 0.25, 1.0);
    Some([nx1, ny1, nx2, ny2])
}

/// Remaps `click`, `double`, or `drag` coordinates produced on a zoomed `zw x zh` crop
/// back into full-frame `frame_dims` coordinates.
pub fn remap_zoomed_command(
    cmd: &str,
    rect: [f64; 4],
    zoom_dims: [u32; 2],
    frame_dims: [u32; 2],
) -> String {
    let [nx1, ny1, nx2, ny2] = rect;
    let zw = (zoom_dims[0].max(1)) as f64;
    let zh = (zoom_dims[1].max(1)) as f64;
    let fw = (frame_dims[0].max(1)) as f64;
    let fh = (frame_dims[1].max(1)) as f64;
    let map_x = |zx: i64| -> i64 {
        let u = (zx as f64 / zw).clamp(0.0, 1.0);
        ((nx1 + u * (nx2 - nx1)) * fw).round() as i64
    };
    let map_y = |zy: i64| -> i64 {
        let v = (zy as f64 / zh).clamp(0.0, 1.0);
        ((ny1 + v * (ny2 - ny1)) * fh).round() as i64
    };

    let parts: Vec<&str> = cmd.split_whitespace().collect();
    if parts.is_empty() {
        return cmd.to_string();
    }
    let verb = parts[0].to_ascii_lowercase();
    if (verb == "click" || verb == "double")
        && parts.len() >= 3
        && let (Ok(zx), Ok(zy)) = (
            parts[1].trim_end_matches(',').parse::<i64>(),
            parts[2].trim_end_matches(',').parse::<i64>(),
        )
    {
        let mut rebuilt = format!("{} {} {}", parts[0], map_x(zx), map_y(zy));
        if parts.len() > 3 {
            rebuilt.push(' ');
            rebuilt.push_str(&parts[3..].join(" "));
        }
        return rebuilt;
    }
    if verb == "drag"
        && parts.len() >= 5
        && let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
            parts[1].trim_end_matches(',').parse::<i64>(),
            parts[2].trim_end_matches(',').parse::<i64>(),
            parts[3].trim_end_matches(',').parse::<i64>(),
            parts[4].trim_end_matches(',').parse::<i64>(),
        )
    {
        return format!(
            "drag {} {} {} {}",
            map_x(x1),
            map_y(y1),
            map_x(x2),
            map_y(y2)
        );
    }
    if matches!(verb.as_str(), "stroke" | "path" | "curve") && parts.len() >= 5 {
        let nums: Vec<i64> = parts[1..]
            .iter()
            .filter_map(|p| p.trim_matches(|c: char| matches!(c, ',' | '(' | ')' | '[' | ']')).parse::<i64>().ok())
            .collect();
        if nums.len() >= 4 && nums.len() % 2 == 0 {
            let mut out = String::from(parts[0]);
            for pair in nums.chunks_exact(2) {
                out.push_str(&format!(" {} {}", map_x(pair[0]), map_y(pair[1])));
            }
            return out;
        }
    }
    cmd.to_string()
}

fn write_wav_16k_mono(path: &PathBuf, pcm: &[u8]) -> std::io::Result<()> {
    let data_len = pcm.len() as u32;
    let file_len = data_len + 36;
    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&file_len.to_le_bytes());
    hdr[8..16].copy_from_slice(b"WAVEfmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes());
    hdr[22..24].copy_from_slice(&1u16.to_le_bytes());
    hdr[24..28].copy_from_slice(&16000u32.to_le_bytes());
    hdr[28..32].copy_from_slice(&32000u32.to_le_bytes());
    hdr[32..34].copy_from_slice(&2u16.to_le_bytes());
    hdr[34..36].copy_from_slice(&16u16.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_len.to_le_bytes());

    let mut f = fs::File::create(path)?;
    f.write_all(&hdr)?;
    f.write_all(pcm)?;
    Ok(())
}

fn transcribe_audio(pcm: &[u8], stt: &SlotConfig) -> Option<String> {
    if pcm.len() < 9600 {
        return None;
    }
    let wav = std::env::temp_dir().join(format!("jarvis-utt-{}.wav", std::process::id()));
    write_wav_16k_mono(&wav, pcm).ok()?;
    let res = run_stt(&wav, stt);
    let _ = fs::remove_file(&wav);
    match res {
        Ok(t) => (!t.is_empty()).then_some(t),
        Err(e) => {
            eprintln!("[duplex/stt] {e}");
            None
        }
    }
}

/// Model- and app-agnostic STT: `stt.command` (any CLI, `{wav}` -> path, stdout = transcript)
/// or `stt.url` (multipart `file` [+ `model`] [+ bearer key] -> JSON `{"text"}`). Ok("") means the
/// service works but heard nothing; Err says why it failed.
/// Sends a 1 s tone through the configured STT. A crashed server can still accept TCP connections,
/// so this, not a port check, is what tells `doctor` and the harness that voice input works.
pub fn stt_self_test(stt: &SlotConfig) -> Result<f64, String> {
    let pcm: Vec<u8> = (0..16000)
        .flat_map(|i| ((3000.0 * (i as f64 / 10.0).sin()) as i16).to_le_bytes())
        .collect();
    let wav = std::env::temp_dir().join(format!("jarvis-stt-selftest-{}.wav", std::process::id()));
    write_wav_16k_mono(&wav, &pcm).map_err(|e| format!("cannot write test clip: {e}"))?;
    let t0 = Instant::now();
    let res = run_stt(&wav, stt);
    let _ = fs::remove_file(&wav);
    res.map(|_| t0.elapsed().as_secs_f64() * 1000.0)
}

pub fn run_stt(wav: &Path, stt: &SlotConfig) -> Result<String, String> {
    let cmd = stt.command.trim();
    if !cmd.is_empty() {
        let txt = jarvis_core::slot::run_command(cmd, &[("wav", wav)], "", Duration::from_secs(60), None)
            .map_err(|e| format!("stt.command: {e}"))?;
        return Ok(serde_json::from_str::<Value>(&txt)
            .ok()
            .and_then(|v| v["text"].as_str().map(|t| t.trim().to_string()))
            .unwrap_or(txt));
    }
    let url = stt.url.trim();
    if url.is_empty() {
        return Err("no [stt] url or command configured".into());
    }
    let mut c = Command::new("curl");
    c.args(["-sS", "--fail-with-body", "--max-time", "30", "-F"])
        .arg(format!("file=@{}", wav.display()));
    if !stt.model.trim().is_empty() {
        c.args(["-F", &format!("model={}", stt.model.trim())]);
    }
    if let Some(key) = crate::config::JarvisConfig::resolve_api_key(&stt.api_key_env) {
        c.args(["-H", &format!("Authorization: Bearer {key}")]);
    }
    let out = c.arg(url).output().map_err(|e| format!("curl failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "STT {url} failed: {} {}",
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).chars().take(200).collect::<String>()
        ));
    }
    let body = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<Value>(body.trim())
        .ok()
        .and_then(|v| v["text"].as_str().map(|t| t.trim().to_string()))
        .ok_or_else(|| format!("STT {url} returned no JSON \"text\": {}", body.chars().take(200).collect::<String>()))
}

/// Picks the microphone capture command: returns `(program, args)` producing raw 16 kHz mono
/// s16le on stdout. Windows/macOS use this binary's own `mic-stream` (WASAPI/CoreAudio);
/// Linux uses parecord, then arecord, then pw-record.
fn pick_audio_cmd(device: &str) -> Option<(String, Vec<String>)> {
    let dev = device.trim();
    #[cfg(not(target_os = "linux"))]
    {
        let exe = std::env::current_exe().ok()?;
        let mut args = vec!["mic-stream".to_string()];
        if !dev.is_empty() {
            args.push("--device".into());
            args.push(dev.into());
        }
        Some((exe.to_string_lossy().into_owned(), args))
    }
    #[cfg(target_os = "linux")]
    {
        pick_linux_audio_cmd(dev).map(|(b, a)| (b.to_string(), a))
    }
}

#[cfg(target_os = "linux")]
fn pick_linux_audio_cmd(device: &str) -> Option<(&'static str, Vec<String>)> {
    let dev = device.trim();
    let candidates: [(&'static str, Vec<String>); 3] = [
        (
            "parecord",
            {
                let mut a = vec![
                    "--rate=16000".into(),
                    "--channels=1".into(),
                    "--format=s16le".into(),
                    "--raw".into(),
                    "--latency-msec=40".into(),
                ];
                if !dev.is_empty() {
                    a.push(format!("--device={dev}"));
                }
                a
            },
        ),
        (
            "arecord",
            {
                let mut a = vec![
                    "-q".into(),
                    "-f".into(),
                    "S16_LE".into(),
                    "-r".into(),
                    "16000".into(),
                    "-c".into(),
                    "1".into(),
                    "-t".into(),
                    "raw".into(),
                ];
                if !dev.is_empty() {
                    a.push("-D".into());
                    a.push(dev.into());
                }
                a
            },
        ),
        (
            "pw-record",
            {
                let mut a = vec![
                    "--rate=16000".into(),
                    "--channels=1".into(),
                    "--format=s16".into(),
                ];
                if !dev.is_empty() {
                    a.push(format!("--target={dev}"));
                }
                a.push("-".into());
                a
            },
        ),
    ];
    for (bin, args) in candidates {
        if Command::new("which")
            .arg(bin)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some((bin, args));
        }
    }
    None
}

fn send_stream_control(writer: &Mutex<Option<StreamConn>>, kind: &str) {
    if let Ok(mut guard) = writer.lock()
        && let Some(ref mut stream) = *guard
    {
        let msg = format!("{{\"type\":\"{kind}\"}}\n");
        let _ = stream.write_all(msg.as_bytes());
        let _ = stream.flush();
    }
}

/// Spawns an isolated `jarvis-mcp --background` (`Xephyr`) worker for a background task
/// so it executes in parallel without touching the user's cursor or foreground windows.
/// Stop retrying after this many consecutive brain failures.
const MAX_BRAIN_ERRORS: usize = 3;

/// Failures a retry can never fix: usage/spend limits, rate limits that name a reset time, and
/// authentication or login problems. These stop the task on the first occurrence.
pub fn brain_error_is_fatal(err: &str) -> bool {
    let l = err.to_ascii_lowercase();
    [
        "spend limit",
        "usage limit",
        "rate limit",
        "limit resets",
        "usage-credits",
        "quota",
        "insufficient credit",
        "credit balance",
        "not logged in",
        "please run /login",
        "invalid api key",
        "invalid x-api-key",
        "authentication",
        "unauthorized",
        "401",
    ]
    .iter()
    .any(|p| l.contains(p))
}

fn spawn_background_job(
    job_id: u64,
    task: String,
    endpoint: String,
    model: String,
    api_key: String,
    system1: SlotConfig,
    ev_tx: mpsc::Sender<Event>,
    inputs: Arc<crate::inputs::InputFlags>,
) {
    thread::Builder::new()
        .name(format!("jarvis-bg-job-{job_id}"))
        .spawn(move || {
            let run = (|| -> Result<String, String> {
                let bg_mcp = McpClient::spawn(&["--background".into()])?;
                bg_mcp.set_input_gate(inputs);
                bg_mcp.call("initialize", json!({}))?;
                let mut history = Vec::new();
                let gliner_hint = query_gliner(&system1, &task);
                for turn in 1..=12 {
                    let look = bg_mcp.tool("desktop_look", json!({}))?;
                    let b64 = look["result"]["content"][1]["data"].as_str().unwrap_or("");
                    let ctx = bg_mcp
                        .tool("desktop_context", json!({}))
                        .ok()
                        .and_then(|c| c["result"]["content"][0]["text"].as_str().map(str::to_string))
                        .unwrap_or_default();
                    let vlm = ask_vlm(
                        &endpoint,
                        &model,
                        &task,
                        b64,
                        &ctx,
                        &history,
                        gliner_hint.as_ref(),
                        Some(api_key.as_str()).filter(|k| !k.is_empty()),
                    )?;
                    eprintln!(
                        "[bg-job #{job_id} turn {turn}] ({:.0} ms) tool={} cmds={:?}",
                        vlm.inference_ms, vlm.tool, vlm.commands
                    );
                    if vlm.tool == "done" {
                        return Ok(vlm.done.unwrap_or_else(|| "background task completed".into()));
                    }
                    if !vlm.commands.is_empty() {
                        let cmds = sanitize_commands(&vlm.commands);
                        let res = bg_mcp.tool("desktop_act", json!({ "commands": cmds }))?;
                        let txt = res["result"]["content"][0]["text"].as_str().unwrap_or("");
                        let first = txt.lines().next().unwrap_or("");
                        history.push(format!("turn {turn}: {cmds:?} -> {first}"));
                    }
                    if let Some(summary) = vlm.done {
                        return Ok(summary);
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                Ok("background job reached 12 turns".into())
            })();

            match run {
                Ok(summary) => {
                    let _ = ev_tx.send(Event::BgJobDone {
                        id: job_id,
                        task,
                        summary,
                    });
                }
                Err(err) => {
                    let _ = ev_tx.send(Event::BgJobError {
                        id: job_id,
                        task,
                        err,
                    });
                }
            }
        })
        .ok();
}

/// Unified trace/span sink for `run_duplex`:
/// - In pinned mode (`--run-dir`), writes directly to the harness directory.
/// - In live interactive mode, lazily opens a `LiveEpisode` only when real user engagement starts,
///   hides it from History while live via `.in_progress`, and commits it on done+grace/interrupt/shutdown.
struct RunSink {
    session_id: String,
    save_frames: bool,
    pinned: Option<(PathBuf, SpanRecorder)>,
    live_ep: Option<LiveEpisode>,
}

impl RunSink {
    fn new(session_id: String, pinned_dir: Option<PathBuf>, save_frames: bool, ts: u64) -> Self {
        let pinned = pinned_dir.map(|d| {
            let _ = fs::create_dir_all(&d);
            if save_frames {
                let _ = fs::create_dir_all(d.join("frames"));
            }
            let rec = SpanRecorder::new(format!("duplex-{ts}"), d.clone());
            (d, rec)
        });
        Self {
            session_id,
            save_frames,
            pinned,
            live_ep: None,
        }
    }

    fn ensure_live_episode(&mut self, task: &str) {
        if self.pinned.is_some() {
            return;
        }
        if let Some(ref mut ep) = self.live_ep {
            ep.grace_since = None;
        } else if !task.trim().is_empty() {
            self.live_ep = Some(LiveEpisode::start(&self.session_id, task, self.save_frames));
        }
    }

    fn record_transcript(&mut self, text: &str) {
        if let Some(ref mut ep) = self.live_ep {
            ep.transcripts.push(text.to_string());
        }
    }

    fn inc_turn(&mut self) {
        if let Some(ref mut ep) = self.live_ep {
            ep.turns += 1;
        }
    }

    fn mark_grace(&mut self) {
        if let Some(ref mut ep) = self.live_ep {
            ep.grace_since = Some(Instant::now());
        }
    }

    fn maybe_commit_grace(&mut self, grace_secs: u64) {
        let expired = self
            .live_ep
            .as_ref()
            .and_then(|ep| ep.grace_since)
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(grace_secs));
        if expired {
            self.commit_live("completed");
        }
    }

    fn commit_live(&mut self, reason: &str) {
        if let Some(ep) = self.live_ep.take() {
            ep.finalize(reason);
        }
    }

    fn now_ms(&self) -> f64 {
        if let Some((_, ref rec)) = self.pinned {
            rec.now_ms()
        } else if let Some(ref ep) = self.live_ep {
            ep.span_rec.now_ms()
        } else {
            0.0
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_span(
        &mut self,
        lane: impl Into<String>,
        process: impl Into<String>,
        name: impl Into<String>,
        start_ms: f64,
        duration_ms: f64,
        detail: impl Into<String>,
        ok: bool,
    ) {
        if let Some((_, ref mut rec)) = self.pinned {
            rec.record(lane, process, name, start_ms, duration_ms, detail, ok);
        } else if let Some(ref mut ep) = self.live_ep {
            ep.span_rec.record(lane, process, name, start_ms, duration_ms, detail, ok);
        }
    }

    fn voice_log_path(&self) -> Option<PathBuf> {
        if let Some((ref d, _)) = self.pinned {
            Some(d.join("voice_events.jsonl"))
        } else {
            self.live_ep.as_ref().map(|e| e.voice_log_path())
        }
    }

    fn trace_path(&self) -> Option<PathBuf> {
        if let Some((ref d, _)) = self.pinned {
            Some(d.join("attempt_1.jsonl"))
        } else {
            self.live_ep.as_ref().map(|e| e.trace_path())
        }
    }

    fn frames_dir(&self) -> Option<PathBuf> {
        if let Some((ref d, _)) = self.pinned {
            Some(d.join("frames"))
        } else {
            self.live_ep.as_ref().map(|e| e.frames_dir())
        }
    }

    fn flush_if_pinned(&self) {
        if let Some((_, ref rec)) = self.pinned {
            let _ = rec.flush_artifacts();
        }
    }
}

pub fn run_duplex(args: DuplexArgs) -> Result<(), String> {
    // Model slots come only from config/flags; nothing is guessed from local ports.
    if !args.omni_mode && !args.stt.is_set() && !args.stdin_mode {
        eprintln!("[duplex/stt] no [stt] url or command configured: voice input is off");
    }
    eprintln!(
        "[duplex/stack] VLM={} (mode={}) | STT={} | System1(GLiNER)={} | SoM={} | Grounder={}",
        args.model,
        if args.omni_mode { "omni" } else { "standard" },
        if args.omni_mode {
            "direct-omni-audio"
        } else if !args.stt.command.trim().is_empty() {
            "command"
        } else if args.stt.url.is_empty() {
            "OFF"
        } else {
            &args.stt.url
        },
        if args.system1.is_set() { if jarvis_core::slot::is_url(&args.system1.target()) { args.system1.url.as_str() } else { "command" } } else { "OFF" },
        if args.omniparser_url.is_empty() { "OFF" } else { &args.omniparser_url },
        if !args.grounder.is_set() { "OFF" } else if jarvis_core::slot::is_url(&args.grounder.target()) { args.grounder.url.as_str() } else { "command" },
    );

    let mut mcp_args = vec!["--stream-socket".to_string(), args.stream_socket.clone()];
    if args.live {
        mcp_args.push("--live".into());
    }
    if args.background {
        mcp_args.push("--background".into());
    }
    if !args.omniparser_url.trim().is_empty() {
        mcp_args.push("--omniparser-url".into());
        mcp_args.push(args.omniparser_url.clone());
    }
    mcp_args.extend(crate::config::grounder_mcp_args(&args.grounder));

    let mcp = Arc::new(McpClient::spawn(&mcp_args)?);
    // Typed-only sessions (`--stdin`) start with the mic off; either input can be toggled later.
    let inputs = crate::inputs::InputFlags::new(args.mic_on && !args.stdin_mode, args.screen_on);
    mcp.set_input_gate(inputs.clone());
    let _ = mcp.call("initialize", json!({}))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(DuplexStats::default());
    let hud_state = Arc::new(Mutex::new(HudState::default()));
    let ui_cfg = args.config.clone().unwrap_or_default();
    let ui_state = Arc::new(Mutex::new({
        let mut s = UiState::from_config(&ui_cfg);
        s.interrupt_hotkey = if args.interrupt_hotkey.is_empty() {
            "Escape".into()
        } else {
            args.interrupt_hotkey.clone()
        };
        s.allow_control = args.allow_control;
        s.keep_log = args.keep_log;
        s.status = if args.allow_control { "LISTENING".into() } else { "LOCKED".into() };
        s.audio_status = if args.stdin_mode { "Stdin / Resident Dictation".into() } else { "Mic Active".into() };
        s.push_log("SYS", format!("Jarvis duplex ready (interrupt hotkey: {})", s.interrupt_hotkey));
        s
    }));
    let allow_control_flag = Arc::new(AtomicBool::new(args.allow_control));
    let hotkey_spec = Arc::new(Mutex::new(if args.interrupt_hotkey.is_empty() {
        "Escape".into()
    } else {
        args.interrupt_hotkey.clone()
    }));
    let latest_frame: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let generation_id = Arc::new(AtomicU64::new(1));
    let task_running = Arc::new(AtomicBool::new(!args.task.is_empty()));
    let agent_acting = Arc::new(AtomicBool::new(false));
    // True while the VAD is inside an utterance, so a held sentence fragment never times out
    // while the rest of the sentence is still being spoken.
    let user_speaking = Arc::new(AtomicBool::new(false));
    let (ev_tx, ev_rx) = mpsc::channel::<Event>();

    if args.hud {
        spawn_hud(hud_state.clone(), stop.clone());
    }

    // Track 0a: Compact Control Panel & Live Log UI server
    if !args.background && (args.hud || args.ui_port > 0) {
        let gen_ui = generation_id.clone();
        let ev_ui = ev_tx.clone();
        let handles = Arc::new(UiHandles {
            state: ui_state.clone(),
            allow_control: allow_control_flag.clone(),
            hotkey_spec: hotkey_spec.clone(),
            inputs: inputs.clone(),
            config_path: args.config_path.clone(),
            on_interrupt: Arc::new(move || {
                gen_ui.fetch_add(1, Ordering::Relaxed);
                let _ = ev_ui.send(Event::HotkeyStop {
                    hotkey: "UI Button".into(),
                });
            }),
        });
        if let Some(url) = spawn_ui_server(args.ui_port, handles, stop.clone()) {
            eprintln!("[duplex/ui] Control Panel & Live Log -> {url}");
        }
    }

    // Track 0b: Customizable Global Interrupt Hotkey Guard (any key/combo, resets to Listening)
    if args.live && !args.background {
        let gen_hk = generation_id.clone();
        let ev_hk = ev_tx.clone();
        spawn_hotkey_watcher(hotkey_spec.clone(), stop.clone(), move |hk| {
            gen_hk.fetch_add(1, Ordering::Relaxed);
            let _ = ev_hk.send(Event::HotkeyStop { hotkey: hk });
        });
    }

    // Track 0: Dedicated Physical Mouse Emergency-Stop Guard (works even mid-CoT!)
    #[cfg(target_os = "linux")]
    if args.live && !args.background {
        let stop_m = stop.clone();
        let gen_m = generation_id.clone();
        let running_m = task_running.clone();
        let acting_m = agent_acting.clone();
        let ev_m = ev_tx.clone();
        thread::Builder::new()
            .name("jarvis-mouse-guard".into())
            .spawn(move || {
                use x11rb::connection::Connection as _;
                use x11rb::protocol::xproto::ConnectionExt as _;
                let Ok((conn, screen_num)) = x11rb::connect(None) else {
                    return;
                };
                let root = conn.setup().roots[screen_num].root;
                let mut anchor: Option<(i32, i32)> = None;
                let mut cooldown_until = Instant::now();
                while !stop_m.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(40));
                    if !running_m.load(Ordering::Relaxed) || acting_m.load(Ordering::Relaxed) {
                        anchor = None;
                        continue;
                    }
                    if Instant::now() < cooldown_until {
                        anchor = None;
                        continue;
                    }
                    if let Ok(cookie) = conn.query_pointer(root)
                        && let Ok(reply) = cookie.reply()
                    {
                        let cur = (reply.root_x as i32, reply.root_y as i32);
                        if let Some((ax, ay)) = anchor {
                            let dx = cur.0 - ax;
                            let dy = cur.1 - ay;
                            let dist = ((dx * dx + dy * dy) as f64).sqrt() as i32;
                            if dist >= 120 {
                                gen_m.fetch_add(1, Ordering::Relaxed);
                                let _ = ev_m.send(Event::PhysicalMouseStop { dist_px: dist });
                                anchor = None;
                                cooldown_until = Instant::now() + Duration::from_millis(600);
                                continue;
                            }
                        } else {
                            anchor = Some(cur);
                        }
                    }
                }
            })
            .ok();
    }

    let stream_writer: Arc<Mutex<Option<StreamConn>>> = Arc::new(Mutex::new(None));

    // Track 1: Change-gated video receiver
    {
        let sock = args.stream_socket.clone();
        let stop_v = stop.clone();
        let stats_v = stats.clone();
        let frame_v = latest_frame.clone();
        let writer_v = stream_writer.clone();
        let inputs_v = inputs.clone();

        thread::Builder::new()
            .name("jarvis-duplex-video".into())
            .spawn(move || {
                while !stop_v.load(Ordering::Relaxed) {
                    // Screen off: hold no connection (the server stops capturing when it closes).
                    if !inputs_v.screen_on() {
                        if let Ok(mut g) = writer_v.lock() {
                            *g = None;
                        }
                        if let Ok(mut f) = frame_v.lock() {
                            *f = None;
                        }
                        thread::sleep(Duration::from_millis(150));
                        continue;
                    }
                    let Ok(stream) = StreamConn::connect(&sock) else {
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    };
                    if let Ok(w) = stream.try_clone()
                        && let Ok(mut g) = writer_v.lock()
                    {
                        *g = Some(w);
                    }
                    let reader = BufReader::new(stream);
                    for line in reader.lines() {
                        if stop_v.load(Ordering::Relaxed) || !inputs_v.screen_on() {
                            break;
                        }
                        let Ok(raw) = line else { break };
                        let Ok(msg) = serde_json::from_str::<Value>(&raw) else { continue };
                        if msg["type"] == "frame" {
                            stats_v.frames_rx.fetch_add(1, Ordering::Relaxed);
                            if msg["changed"].as_bool().unwrap_or(false) {
                                stats_v.frames_changed.fetch_add(1, Ordering::Relaxed);
                            }
                            if let Ok(mut f) = frame_v.lock() {
                                *f = Some(msg);
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("video thread spawn failed: {e}"))?;
    }

    // Track 2A: Continuous Mic (or Silent Virtual Source) -> mpsc -> Dedicated STT Worker (0ms deaf gap)
    let audio_dev = if !args.audio_device.trim().is_empty() {
        args.audio_device.clone()
    } else {
        std::env::var("JARVIS_AUDIO_DEVICE").unwrap_or_default()
    };
    if let Some((bin, cmd_args)) = pick_audio_cmd(&audio_dev) {
        let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<u8>>();
        let ev_stt = ev_tx.clone();
        let stt_cfg = args.stt.clone();
        let omni_mode = args.omni_mode;

        thread::Builder::new()
            .name("jarvis-stt-worker".into())
            .spawn(move || {
                while let Ok(pcm) = pcm_rx.recv() {
                    if omni_mode {
                        let dur_ms = (pcm.len() as f64 / 32.0).max(1.0); // 16kHz * 2 bytes/sample = 32 B/ms
                        let wav = pcm_s16le_to_wav(&pcm, 16_000);
                        let wav_b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
                        let _ = ev_stt.send(Event::VoiceAudioOmni {
                            wav_b64,
                            duration_ms: dur_ms,
                        });
                    } else {
                        let t0 = Instant::now();
                        if let Some(heard) = transcribe_audio(&pcm, &stt_cfg) {
                            let _ = ev_stt.send(Event::VoiceTranscript {
                                text: heard,
                                stt_ms: t0.elapsed().as_secs_f64() * 1000.0,
                            });
                        } else {
                            let _ = ev_stt.send(Event::VoiceNoSpeech);
                        }
                    }
                }
            })
            .map_err(|e| format!("stt worker spawn failed: {e}"))?;

        let stop_a = stop.clone();
        let stats_a = stats.clone();
        let ev_a = ev_tx.clone();
        let gen_a = generation_id.clone();
        let speaking_a = user_speaking.clone();
        let vad_rms = args.vad_rms;
        let silence_limit = ((args.vad_silence_ms.max(120)) / 40) as u32;
        let inputs_a = inputs.clone();

        thread::Builder::new()
            .name("jarvis-duplex-audio".into())
            .spawn(move || {
              // The capture device is only open while the mic input is on; toggling it off closes
              // the device (no OS recording indicator) and toggling it on re-calibrates.
              while !stop_a.load(Ordering::Relaxed) {
                if !inputs_a.mic_on() {
                    speaking_a.store(false, Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(120));
                    continue;
                }
                if let Ok(mut child) = Command::new(&bin)
                    .args(&cmd_args)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    && let Some(mut out) = child.stdout.take()
                {
                    let mut buf = [0u8; 1280];
                    let mut hpf = HighPass120Hz::new();
                    let mut pre_roll: VecDeque<[u8; 1280]> = VecDeque::with_capacity(12);
                    let mut onset_buf: Vec<[u8; 1280]> = Vec::with_capacity(4);
                    let mut speaking = false;
                    let mut speech_chunks: u32 = 0;
                    let mut silence_chunks: u32 = 0;
                    let fast_silence = ((silence_limit * 95) / 100).max(19);
                    let long_silence = ((silence_limit * 15) / 10).max(30);
                    const ONSET_CHUNKS: usize = 3; // 3 x 40ms = 120ms consistent voice required
                    const BENCH_CHUNKS: usize = 25; // 25 x 40ms = 1.0s acoustic env benchmark
                    let mut pcm_buf: Vec<u8> = Vec::new();
                    let mut bench_samples: Vec<u32> = Vec::with_capacity(BENCH_CHUNKS);
                    let mut noise_floor: f64 = 20.0;
                    let mut start_threshold = vad_rms.max(70);
                    let mut keep_threshold = ((start_threshold as f64) * 0.65) as u32;
                    eprintln!(
                        "[duplex/audio] benchmarking ambient environment via {bin} (1.0s, hpf=120Hz, onset={}ms, silence={}..{}ms)...",
                        ONSET_CHUNKS * 40,
                        fast_silence * 40,
                        long_silence * 40
                    );
                    while !stop_a.load(Ordering::Relaxed) && inputs_a.mic_on() {
                        if out.read_exact(&mut buf).is_err() {
                            // Device vanished or access was denied: switch the input off visibly
                            // instead of silently looping; the user can toggle it back on.
                            eprintln!("[duplex/audio] capture stopped (device unavailable); mic input switched off");
                            inputs_a.mic.store(false, Ordering::Relaxed);
                            eprintln!("[duplex/inputs] mic=false screen={}", inputs_a.screen_on());
                            break;
                        }
                        stats_a.audio_chunks.fetch_add(1, Ordering::Relaxed);
                        hpf.process_in_place(&mut buf);
                        let rms = rms_s16le(&buf);
                        if bench_samples.len() < BENCH_CHUNKS {
                            bench_samples.push(rms);
                            if bench_samples.len() == BENCH_CHUNKS {
                                let (med, p90, st, kt) =
                                    compute_acoustic_thresholds(&bench_samples, vad_rms);
                                noise_floor = med;
                                start_threshold = st;
                                keep_threshold = kt;
                                eprintln!(
                                    "[duplex/audio] env_benchmark: noise_floor={med:.0} rms, p90={p90:.0} rms -> start_threshold={start_threshold} rms, keep_threshold={keep_threshold} rms (noise_gate=on)"
                                );
                            }
                            continue;
                        }
                        if speaking {
                            pcm_buf.extend_from_slice(&buf);
                            if rms >= keep_threshold {
                                silence_chunks = 0;
                                speech_chunks = speech_chunks.saturating_add(1);
                            } else {
                                silence_chunks += 1;
                                let active_limit = if speech_chunks < 25 {
                                    fast_silence
                                } else {
                                    long_silence
                                };
                                if silence_chunks >= active_limit {
                                    speaking = false;
                                    speaking_a.store(false, Ordering::Relaxed);
                                    speech_chunks = 0;
                                    silence_chunks = 0;
                                    suppress_ambient_pcm(&mut pcm_buf, noise_floor);
                                    let _ = ev_a.send(Event::VoiceUtteranceEnded);
                                    let _ = pcm_tx.send(std::mem::take(&mut pcm_buf));
                                }
                            }
                        } else if rms >= start_threshold {
                            onset_buf.push(buf);
                            if onset_buf.len() >= ONSET_CHUNKS {
                                speaking = true;
                                speaking_a.store(true, Ordering::Relaxed);
                                speech_chunks = onset_buf.len() as u32;
                                silence_chunks = 0;
                                pcm_buf.clear();
                                // Prepend pre-roll + confirmed onset chunks so first syllable is never clipped!
                                for chunk in &pre_roll {
                                    pcm_buf.extend_from_slice(chunk);
                                }
                                pre_roll.clear();
                                for chunk in onset_buf.drain(..) {
                                    pcm_buf.extend_from_slice(&chunk);
                                }
                                gen_a.fetch_add(1, Ordering::Relaxed);
                                let _ = ev_a.send(Event::VoiceStart { rms });
                            }
                        } else {
                            // Brief spike (< 120ms, e.g. keyboard click / cough) — discard onset and fold into pre-roll
                            for chunk in onset_buf.drain(..) {
                                if pre_roll.len() >= 10 {
                                    pre_roll.pop_front();
                                }
                                pre_roll.push_back(chunk);
                            }
                            // Slowly adapt ambient noise floor when room is quiet
                            noise_floor = noise_floor * 0.985 + (rms as f64) * 0.015;
                            let dyn_start = (noise_floor * 3.5)
                                .max(vad_rms.max(70) as f64)
                                .clamp(70.0, 1400.0);
                            start_threshold = dyn_start.round() as u32;
                            keep_threshold =
                                (dyn_start * 0.65).max(noise_floor * 2.0).min(dyn_start).round() as u32;
                            if pre_roll.len() >= 10 {
                                pre_roll.pop_front();
                            }
                            pre_roll.push_back(buf);
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    speaking_a.store(false, Ordering::Relaxed);
                } else {
                    eprintln!("[duplex/audio] cannot start microphone capture; mic input switched off");
                    inputs_a.mic.store(false, Ordering::Relaxed);
                    eprintln!("[duplex/inputs] mic=false screen={}", inputs_a.screen_on());
                }
              }
            })
            .map_err(|e| format!("audio thread spawn failed: {e}"))?;
    }

    // Track 2B: Parallel stdin steering reader
    {
        let stop_s = stop.clone();
        let ev_s = ev_tx.clone();
        let inputs_s = inputs.clone();
        thread::Builder::new()
            .name("jarvis-duplex-stdin".into())
            .spawn(move || {
                let stdin = std::io::stdin();
                for line in stdin.lock().lines() {
                    if stop_s.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(raw) = line else { break };
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some((mic, screen)) = crate::inputs::parse_control(trimmed) {
                        inputs_s.set(mic, screen);
                        eprintln!("[duplex/inputs] mic={} screen={}", inputs_s.mic_on(), inputs_s.screen_on());
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("quit")
                        || trimmed.eq_ignore_ascii_case("exit")
                    {
                        stop_s.store(true, Ordering::Relaxed);
                        break;
                    }
                    let _ = ev_s.send(Event::StdinLine(trimmed.to_string()));
                }
            })
            .map_err(|e| format!("stdin thread spawn failed: {e}"))?;
    }

    // Track 3: Single-owner Coordinator State Machine
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let session_id = format!("sess-{ts}");
    let mut run_sink = RunSink::new(session_id, args.run_dir.clone(), args.save_frames, ts);
    if !args.task.is_empty() {
        run_sink.ensure_live_episode(&args.task);
    }
    const EPISODE_GRACE_SECS: u64 = 15;

    let deadline = (args.smoke_seconds > 0.0)
        .then(|| Instant::now() + Duration::from_secs_f64(args.smoke_seconds));

    let mut state = if args.task.is_empty() {
        SessionState::Idle
    } else {
        SessionState::Running
    };
    let mut cur_task = args.task.clone();
    let mut pending_steps: VecDeque<String> = VecDeque::new();
    let mut history: Vec<String> = Vec::new();
    let mut recent_tasks: VecDeque<String> = VecDeque::with_capacity(4);
    let mut pending_zoom: Option<(String, [f64; 4], [u32; 2])> = None;
    let mut pending_next_frame: Option<(String, String)> = None;
    let mut cached_os_ctx = String::new();
    let mut recent_clicks: VecDeque<(i64, i64)> = VecDeque::with_capacity(6);
    let mut consecutive_click_only: usize = 0;
    let mut consecutive_loop_blocks: usize = 0;
    let mut consecutive_brain_errors: usize = 0;
    let mut last_l0_cmds: Option<(Vec<String>, Instant)> = None;
    let mut pending_fragment: Option<(String, Instant)> = None;
    let mut pending_omni_audio: Option<String> = None;
    let mut turn = 0usize;
    let mut next_bg_id = 1u64;
    let mut active_bg_jobs = 0usize;

    let set_hud = |st: &str, lbl: &str| {
        if let Ok(mut h) = hud_state.lock() {
            h.state = st.into();
            h.label = lbl.chars().take(30).collect();
        }
        if let Ok(mut u) = ui_state.lock() {
            u.status = if !allow_control_flag.load(Ordering::Relaxed) {
                "LOCKED".into()
            } else {
                match st {
                    "PAUSED" => "LISTENING".into(),
                    "LIVE" if lbl.contains("Listening") => "LISTENING".into(),
                    "LIVE" => "ACTING".into(),
                    other => other.into(),
                }
            };
        }
    };
    let push_ui_log = |kind: &str, msg: &str| {
        if let Ok(mut u) = ui_state.lock() {
            u.push_log(kind, msg);
        }
    };

    eprintln!(
        "[duplex] ready — {}type a command + Enter (say 'in the background ...' for isolated Xephyr tasks, 'quit' to exit)",
        if args.stdin_mode { "" } else { "speak into your mic OR " }
    );

    while !stop.load(Ordering::Relaxed) {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            stop.store(true, Ordering::Relaxed);
            break;
        }

        // 1. Drain all pending events first (guarantees zero stale KillSwitch/generation races!)
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                Event::PhysicalMouseStop { dist_px } => {
                    eprintln!(
                        "[duplex/stop] physical mouse movement ({dist_px}px) stopped operation — reset to Listening"
                    );
                    send_stream_control(&stream_writer, "reset_kill");
                    cur_task.clear();
                    pending_steps.clear();
                    history.clear();
                    pending_zoom = None;
                    recent_clicks.clear();
                    task_running.store(false, Ordering::Relaxed);
                    state = SessionState::Idle;
                    run_sink.commit_live("interrupted");
                    set_hud("LIVE", "Mouse stop — Listening...");
                    if let Ok(mut u) = ui_state.lock() {
                        u.current_task.clear();
                        u.pending_steps.clear();
                        u.status = if allow_control_flag.load(Ordering::Relaxed) {
                            "LISTENING".into()
                        } else {
                            "LOCKED".into()
                        };
                        u.push_log(
                            "STOP",
                            format!("Mouse moved ({dist_px}px) — interrupted & reset to Listening"),
                        );
                    }
                }
                Event::HotkeyStop { hotkey } => {
                    eprintln!(
                        "[duplex/stop] interrupt shortcut ({hotkey}) stopped operation — reset to Listening"
                    );
                    send_stream_control(&stream_writer, "reset_kill");
                    cur_task.clear();
                    pending_steps.clear();
                    history.clear();
                    pending_zoom = None;
                    recent_clicks.clear();
                    task_running.store(false, Ordering::Relaxed);
                    state = SessionState::Idle;
                    run_sink.commit_live("interrupted");
                    set_hud("LIVE", &format!("{hotkey} stop — Listening..."));
                    if let Ok(mut u) = ui_state.lock() {
                        u.current_task.clear();
                        u.pending_steps.clear();
                        u.status = if allow_control_flag.load(Ordering::Relaxed) {
                            "LISTENING".into()
                        } else {
                            "LOCKED".into()
                        };
                        u.push_log(
                            "STOP",
                            format!("Interrupt ({hotkey}) — stopped & reset to Listening"),
                        );
                    }
                }
                Event::VoiceStart { rms } => {
                    // Soft generation preemption (already incremented in audio thread);
                    // never latches hardware KillSwitch for normal voice steering!
                    state = SessionState::Listening;
                    set_hud("PAUSED", "Listening (voice)...");
                    eprintln!("[duplex/barge-in] RMS={rms} listening...");
                    if let Some(vp) = run_sink.voice_log_path()
                        && let Ok(mut vf) = OpenOptions::new().create(true).append(true).open(&vp)
                    {
                        let _ = writeln!(
                            vf,
                            "{}",
                            json!({
                                "event": "voice_start",
                                "at_ms": run_sink.now_ms(),
                                "rms": rms,
                            })
                        );
                    }
                }
                Event::VoiceUtteranceEnded => {
                    // The rest of a held fragment was just spoken: give its transcript time to land.
                    if let Some((_, at)) = pending_fragment.as_mut() {
                        *at = Instant::now();
                    }
                    state = SessionState::Transcribing;
                    set_hud("PAUSED", "Transcribing...");
                }
                Event::VoiceNoSpeech => {
                    if let Some(vp) = run_sink.voice_log_path()
                        && let Ok(mut vf) = OpenOptions::new().create(true).append(true).open(&vp)
                    {
                        let _ = writeln!(
                            vf,
                            "{}",
                            json!({
                                "event": "no_speech",
                                "at_ms": run_sink.now_ms(),
                            })
                        );
                    }
                    send_stream_control(&stream_writer, "reset_kill");
                    state = if cur_task.is_empty() {
                        set_hud("LIVE", "Listening...");
                        SessionState::Idle
                    } else {
                        set_hud("LIVE", &cur_task);
                        SessionState::Running
                    };
                }
                Event::VoiceAudioOmni { wav_b64, duration_ms } => {
                    eprintln!("[duplex/omni] captured {duration_ms:.0} ms direct audio for omni brain");
                    send_stream_control(&stream_writer, "reset_kill");
                    pending_omni_audio = Some(wav_b64);
                    if cur_task.is_empty() {
                        cur_task = "Listen to the attached user voice audio and execute their request on screen.".into();
                        history = recent_tasks
                            .iter()
                            .map(|p| format!("PREVIOUS CONTEXT: {p}"))
                            .collect();
                        turn = 0;
                        pending_zoom = None;
                        recent_clicks.clear();
                    } else {
                        history.push("USER VOICE AUDIO STEERING ATTACHED: listen to the new audio and adapt/update the current task accordingly.".into());
                    }
                    state = SessionState::Running;
                    set_hud("LIVE", "Omni audio -> Brain");
                }
                Event::VoiceTranscript { mut text, stt_ms } => {
                    eprintln!("[duplex/voice] ({stt_ms:.0} ms) \"{text}\"");
                    // Only start a live episode if this isn't an ignored idle filler or bare stop word
                    if !is_stop_word(&text) && !(cur_task.is_empty() && is_filler_utterance(&text)) {
                        run_sink.ensure_live_episode(&text);
                        run_sink.record_transcript(&text);
                    }
                    if let Some(vp) = run_sink.voice_log_path()
                        && let Ok(mut vf) = OpenOptions::new().create(true).append(true).open(&vp)
                    {
                        let _ = writeln!(
                            vf,
                            "{}",
                            json!({
                                "event": "transcript",
                                "at_ms": run_sink.now_ms(),
                                "stt_ms": stt_ms,
                                "text": text,
                            })
                        );
                    }
                    let stt_end = run_sink.now_ms();
                    run_sink.record_span(
                        "Voice / STT",
                        if args.stt.command.trim().is_empty() { "stt-http" } else { "stt-command" },
                        "transcribe",
                        (stt_end - stt_ms).max(0.0),
                        stt_ms,
                        text.clone(),
                        true,
                    );
                    send_stream_control(&stream_writer, "reset_kill");

                    if is_stop_word(&text) {
                        cur_task.clear();
                        pending_steps.clear();
                        history.clear();
                        pending_zoom = None;
                        pending_fragment = None;
                        recent_clicks.clear();
                        state = SessionState::Idle;
                        run_sink.commit_live("interrupted");
                        set_hud("LIVE", "Cancelled — Listening...");
                        eprintln!("[duplex/l0] cancelled active task");
                        continue;
                    }
                    if let Some((frag, _)) = pending_fragment.take() {
                        text = format!("{frag} {text}");
                        eprintln!("[duplex/voice] merged continuation -> \"{text}\"");
                    }
                    if is_incomplete_fragment(&text) {
                        eprintln!(
                            "[duplex/voice] holding incomplete fragment \"{text}\" (waiting up to 2.5s for rest of sentence)"
                        );
                        pending_fragment = Some((text, Instant::now()));
                        state = if cur_task.is_empty() {
                            SessionState::Idle
                        } else {
                            SessionState::Listening
                        };
                        set_hud("LIVE", "Listening for rest...");
                        continue;
                    }
                    if let Some(bg_task) = extract_background_task(&text) {
                        let id = next_bg_id;
                        next_bg_id += 1;
                        active_bg_jobs += 1;
                        eprintln!("[duplex/bg] launching job #{id} in Xephyr: \"{bg_task}\"");
                        set_hud("LIVE", &format!("BG #{id}: {bg_task}"));
                        spawn_background_job(
                            id,
                            bg_task,
                            args.endpoint.clone(),
                            args.model.clone(),
                            args.api_key.clone(),
                            args.system1.clone(),
                            ev_tx.clone(),
                            inputs.clone(),
                        );
                        state = if cur_task.is_empty() {
                            SessionState::Idle
                        } else {
                            SessionState::Running
                        };
                        continue;
                    }
                    if cur_task.is_empty() && is_filler_utterance(&text) {
                        eprintln!("[duplex/voice] ignored filler \"{text}\"");
                        state = SessionState::Idle;
                        set_hud("LIVE", "Listening...");
                        continue;
                    }
                    let low_again = text
                        .trim()
                        .trim_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
                        .to_ascii_lowercase();
                    if matches!(low_again.as_str(), "again" | "a little more" | "one more time")
                        && let Some((ref cmds, at)) = last_l0_cmds
                        && at.elapsed() <= Duration::from_secs(15)
                    {
                        eprintln!("[duplex/l0] repeat {cmds:?}");
                        set_hud("LIVE", &format!("L0 again: {}", cmds[0]));
                        let _ = mcp.tool(
                            "desktop_act",
                            json!({ "commands": cmds, "coord_space": "norm1000" }),
                        );
                        state = if cur_task.is_empty() {
                            SessionState::Idle
                        } else {
                            SessionState::Running
                        };
                        continue;
                    }
                    let in_browser_now = if !cached_os_ctx.is_empty() {
                        active_window_is_browser(&cached_os_ctx)
                    } else if let Ok(c) = mcp.tool("desktop_context", json!({})) {
                        let s = c["result"]["content"][0]["text"].as_str().unwrap_or("");
                        active_window_is_browser(s)
                    } else {
                        false
                    };
                    let fast_cmds = match_l0_reflex(&text)
                        .map(|cmds| rewrite_url_open_for_browser(cmds, in_browser_now))
                        .or_else(|| {
                            let s_gl = run_sink.now_ms();
                            let (intent, ents, ms) = decide_with_gliner(&args.system1, &text)?;
                            run_sink.record_span(
                                "System 1 (router)",
                                "system1-http",
                                format!("decide:{intent}"),
                                s_gl,
                                ms,
                                format!("{ents}"),
                                true,
                            );
                            eprintln!(
                                "[duplex/sys1] System 1 ({ms:.0} ms) intent={intent} ents={ents}"
                            );
                            gliner_intent_to_cmds(&text, &intent, &ents, in_browser_now)
                        });
                    if let Some(l0_cmds) = fast_cmds {
                        eprintln!("[duplex/l0] fast-path {l0_cmds:?}");
                        set_hud("LIVE", &format!("L0: {}", l0_cmds[0]));
                        let l0_res = mcp.tool(
                            "desktop_act",
                            json!({ "commands": l0_cmds, "coord_space": "norm1000" }),
                        );
                        if let Some(err_reason) = l0_error_reason(&l0_res) {
                            eprintln!(
                                "[duplex/l0] fast-path failed ({err_reason}); falling back to VLM"
                            );
                            if cur_task.is_empty() {
                                cur_task = text;
                                history = recent_tasks
                                    .iter()
                                    .map(|p| format!("PREVIOUS CONTEXT: {p}"))
                                    .collect();
                                turn = 0;
                                pending_zoom = None;
                                recent_clicks.clear();
                            } else {
                                history.push(format!("USER VOICE GUIDANCE: {text}"));
                            }
                            history.push(format!(
                                "L0 FAST-PATH FAILED ({l0_cmds:?}): {err_reason}. Recover visually (e.g. open app launcher with `press super` or click the dock/window)."
                            ));
                            state = SessionState::Running;
                            set_hud("LIVE", &cur_task);
                            continue;
                        }
                        let l0_txt = l0_res
                            .as_ref()
                            .ok()
                            .and_then(|r| r["result"]["content"][0]["text"].as_str())
                            .unwrap_or("");
                        eprintln!("[duplex/act] L0 {}", l0_txt.lines().next().unwrap_or(""));
                        if args.exit_on_done && cur_task.is_empty() {
                            // A one-shot reflex command is the whole task; idling until the
                            // harness deadline only inflated wall time.
                            eprintln!("[duplex/done] L0 fast-path {l0_cmds:?}");
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        last_l0_cmds = Some((l0_cmds, Instant::now()));
                        state = if cur_task.is_empty() {
                            SessionState::Idle
                        } else {
                            SessionState::Running
                        };
                        continue;
                    }

                    if cur_task.is_empty() {
                        cur_task = text;
                        history = recent_tasks
                            .iter()
                            .map(|p| format!("PREVIOUS CONTEXT: {p}"))
                            .collect();
                        turn = 0;
                        pending_zoom = None;
                        recent_clicks.clear();
                    } else {
                        let s_mt = run_sink.now_ms();
                        let decision = route_midtask_with_gliner(&args.system1, &cur_task, &text)
                            .map(|(act, ms)| {
                                run_sink.record_span(
                                    "System 1 (router)",
                                    "system1-http",
                                    format!("midtask:{act}"),
                                    s_mt,
                                    ms,
                                    text.clone(),
                                    true,
                                );
                                eprintln!("[duplex/midtask] System 1 ({ms:.0} ms) -> {act}");
                                act
                            })
                            .unwrap_or_else(|| "steer_current".into());
                        match decision.as_str() {
                            "cancel" => {
                                cur_task.clear();
                                pending_steps.clear();
                                history.clear();
                                pending_zoom = None;
                                recent_clicks.clear();
                                state = SessionState::Idle;
                                set_hud("LIVE", "Cancelled — Listening...");
                                continue;
                            }
                            "replace_task" if text.split_whitespace().count() >= 3 => {
                                eprintln!("[duplex/midtask] replacing task -> \"{text}\"");
                                cur_task = text;
                                pending_steps.clear();
                                pending_zoom = None;
                                recent_clicks.clear();
                                consecutive_click_only = 0;
                                consecutive_loop_blocks = 0;
                                history.push("USER REPLACED GOAL: follow the updated task from the current screen.".into());
                            }
                            "append_followup" if text.split_whitespace().count() >= 3 => {
                                eprintln!("[duplex/midtask] queued follow-up step -> \"{text}\"");
                                pending_steps.push_back(text);
                            }
                            _ => {
                                history.push(format!("USER VOICE GUIDANCE: {text}"));
                            }
                        }
                    }
                    state = SessionState::Running;
                    set_hud("LIVE", &cur_task);
                }
                Event::StdinLine(line) => {
                    eprintln!("[duplex/steer] {line}");
                    send_stream_control(&stream_writer, "reset_kill");
                    if is_stop_word(&line) {
                        cur_task.clear();
                        pending_steps.clear();
                        history.clear();
                        state = SessionState::Idle;
                        run_sink.commit_live("interrupted");
                        set_hud("LIVE", "Cancelled");
                        continue;
                    }
                    run_sink.ensure_live_episode(&line);
                    run_sink.record_transcript(&line);
                    if let Some(bg_task) = extract_background_task(&line) {
                        let id = next_bg_id;
                        next_bg_id += 1;
                        active_bg_jobs += 1;
                        eprintln!("[duplex/bg] launching job #{id} in Xephyr: \"{bg_task}\"");
                        set_hud("LIVE", &format!("BG #{id}: {bg_task}"));
                        spawn_background_job(
                            id,
                            bg_task,
                            args.endpoint.clone(),
                            args.model.clone(),
                            args.api_key.clone(),
                            args.system1.clone(),
                            ev_tx.clone(),
                            inputs.clone(),
                        );
                        continue;
                    }
                    if cur_task.is_empty() {
                        cur_task = line;
                        history = recent_tasks
                            .iter()
                            .map(|p| format!("PREVIOUS CONTEXT: {p}"))
                            .collect();
                        turn = 0;
                        pending_zoom = None;
                        recent_clicks.clear();
                    } else {
                        history.push(format!("USER STEERING: {line}"));
                    }
                    state = SessionState::Running;
                    set_hud("LIVE", &cur_task);
                }
                Event::BgJobDone { id, task, summary } => {
                    active_bg_jobs = active_bg_jobs.saturating_sub(1);
                    eprintln!("[duplex/bg #{id} DONE] \"{task}\" -> {summary}");
                    if recent_tasks.len() >= 4 {
                        recent_tasks.pop_front();
                    }
                    recent_tasks.push_back(format!("[BG #{id}] \"{task}\" -> {summary}"));
                    if cur_task.is_empty() {
                        set_hud("LIVE", &format!("BG #{id} done"));
                    }
                }
                Event::BgJobError { id, task, err } => {
                    active_bg_jobs = active_bg_jobs.saturating_sub(1);
                    eprintln!("[duplex/bg #{id} ERR] \"{task}\" -> {err}");
                }
            }
        }

        // 2. Respect pause states (NEVER fire the brain VLM / desktop_act while listening/transcribing!)
        match state {
            SessionState::Idle => {
                run_sink.maybe_commit_grace(EPISODE_GRACE_SECS);
                if let Some((_, at)) = pending_fragment
                    && at.elapsed() >= Duration::from_millis(2500)
                    && !user_speaking.load(Ordering::Relaxed)
                {
                    if let Some((frag, _)) = pending_fragment.take() {
                        eprintln!("[duplex/voice] fragment timeout — executing \"{frag}\"");
                        cur_task = frag;
                        history = recent_tasks
                            .iter()
                            .map(|p| format!("PREVIOUS CONTEXT: {p}"))
                            .collect();
                        turn = 0;
                        pending_zoom = None;
                        recent_clicks.clear();
                        state = SessionState::Running;
                        set_hud("LIVE", &cur_task);
                        continue;
                    }
                }
                thread::sleep(Duration::from_millis(40));
                continue;
            }
            SessionState::Listening | SessionState::Transcribing => {
                thread::sleep(Duration::from_millis(40));
                continue;
            }
            SessionState::Running => {}
        }

        let under_turn_cap = args.max_turns == 0 || turn < args.max_turns;
        if !under_turn_cap && args.exit_on_done {
            // Nothing more can happen; idling to the deadline only inflated harness wall time.
            eprintln!("[duplex] turn cap ({}) reached without done; exiting", args.max_turns);
            stop.store(true, Ordering::Relaxed);
            break;
        }
        if cur_task.is_empty() || !under_turn_cap {
            task_running.store(false, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(60));
            continue;
        }
        if !allow_control_flag.load(Ordering::Relaxed) {
            eprintln!(
                "[duplex/permission] computer use permission is LOCKED — grant permission in the Control Panel UI or pass --allow-control"
            );
            push_ui_log(
                "SYS",
                &format!(
                    "Blocked \"{cur_task}\" — enable Computer Use Permission in the Control Panel first"
                ),
            );
            cur_task.clear();
            pending_steps.clear();
            task_running.store(false, Ordering::Relaxed);
            state = SessionState::Idle;
            set_hud("LOCKED", "Permission required");
            continue;
        }
        if let Ok(mut u) = ui_state.lock() {
            if u.current_task != cur_task {
                if !u.keep_log {
                    u.logs.clear();
                }
                u.current_task = cur_task.clone();
                u.push_log("VOICE", cur_task.clone());
            }
            u.pending_steps = pending_steps.iter().cloned().collect();
            u.status = "THINKING".into();
        }
        task_running.store(true, Ordering::Relaxed);
        let turn_gen = generation_id.load(Ordering::Relaxed);

        // 3. Execute one verified foreground turn (zero extra desktop_look IPC when piggybacked from desktop_act!)
        let (jpeg_b64, look_notes, active_zoom) =
            if let Some((zb64, zrect, _zdims)) = pending_zoom.take() {
                pending_next_frame = None;
                (Some(zb64), String::new(), Some(zrect))
            } else if let Some((nb64, nnotes)) = pending_next_frame.take() {
                (Some(nb64), nnotes, None)
            } else {
                let s_look = run_sink.now_ms();
                let t_look = Instant::now();
                let look_res = mcp.tool("desktop_look", json!({ "annotate": true })).ok();
                let look_hdr = look_res
                    .as_ref()
                    .and_then(|r| r["result"]["content"][0]["text"].as_str())
                    .unwrap_or("");
                run_sink.record_span(
                    "Eyes (jarvis-mcp)",
                    "jarvis-mcp",
                    format!("turn {turn} desktop_look"),
                    s_look,
                    t_look.elapsed().as_secs_f64() * 1000.0,
                    look_hdr.lines().next().unwrap_or("").to_string(),
                    look_res.is_some(),
                );
                let notes = look_hdr
                    .lines()
                    .filter(|l| {
                        l.starts_with("LAST_ACTION_MARKER:")
                            || l.starts_with("SOM_ELEMENTS:")
                            || l.starts_with("CHANGED_BBOX:")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let b64 = look_res
                    .as_ref()
                    .and_then(|r| r["result"]["content"][1]["data"].as_str().map(str::to_string))
                    .or_else(|| {
                        latest_frame
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().and_then(|f| f["jpeg_b64"].as_str().map(str::to_string)))
                    });
                (b64, notes, None)
            };
        let Some(b64) = jpeg_b64 else {
            thread::sleep(Duration::from_millis(80));
            continue;
        };

        turn += 1;
        run_sink.ensure_live_episode(&cur_task);
        run_sink.inc_turn();
        set_hud("LIVE", &format!("Turn {turn}: thinking"));

        if args.save_frames
            && let Some(fdir) = run_sink.frames_dir()
            && let Ok(jpg_bytes) = base64::engine::general_purpose::STANDARD.decode(&b64)
        {
            let fp = fdir.join(format!("turn_{turn:03}.jpg"));
            let _ = fs::write(fp, jpg_bytes);
        }

        if cached_os_ctx.is_empty() {
            cached_os_ctx = mcp
                .tool("desktop_context", json!({}))
                .ok()
                .and_then(|c| c["result"]["content"][0]["text"].as_str().map(str::to_string))
                .unwrap_or_default();
        }
        let mut os_ctx = cached_os_ctx.clone();
        os_ctx.push_str(
            "\nCOORD_SPACE: normalized 0..1000 x 0..1000 (0,0 top-left; 500,500 center; 1000,1000 bottom-right)",
        );
        if !look_notes.is_empty() {
            os_ctx.push('\n');
            os_ctx.push_str(&look_notes);
        }
        let gliner_hint = query_gliner(&args.system1, &cur_task);

        let s_vlm = run_sink.now_ms();
        let omni_wav = pending_omni_audio.take();
        let api_key_opt = if args.api_key.trim().is_empty() {
            None
        } else {
            Some(args.api_key.as_str())
        };
        match ask_vlm_turn(
            &args.endpoint,
            &args.model,
            &cur_task,
            &b64,
            &os_ctx,
            &history,
            gliner_hint.as_ref(),
            Some(&generation_id),
            turn_gen,
            omni_wav.as_deref(),
            api_key_opt,
        ) {
            Ok(vlm) => {
                consecutive_brain_errors = 0;
                run_sink.record_span(
                    "Brain (VLM)",
                    "brain-http",
                    format!("turn {turn} brain ({})", vlm.tool),
                    s_vlm,
                    vlm.inference_ms,
                    vlm.observation.chars().take(100).collect::<String>(),
                    true,
                );
                // Fence before acting: drop stale plan if voice or physical mouse bumped generation!
                if generation_id.load(Ordering::Relaxed) != turn_gen {
                    eprintln!("[duplex/fence] dropped stale turn {turn} (generation changed)");
                    continue;
                }
                eprintln!(
                    "[duplex/turn {turn}] ({:.0} ms) tool={} obs={:?} cmds={:?} done={:?}",
                    vlm.inference_ms, vlm.tool, vlm.observation, vlm.commands, vlm.done
                );

                let mut act_full = String::new();
                let mut act_failed = false;

                if vlm.tool == "done" {
                    // Honor explicit `tool: "done"` without running stray trailing commands.
                } else if is_captcha_observation(&vlm.observation) {
                    eprintln!(
                        "[duplex/handoff] paused at CAPTCHA/human-verification gate — please complete it manually"
                    );
                    cur_task.clear();
                    pending_steps.clear();
                    history.clear();
                    pending_zoom = None;
                    recent_clicks.clear();
                    consecutive_loop_blocks = 0;
                    task_running.store(false, Ordering::Relaxed);
                    state = SessionState::Idle;
                    set_hud("PAUSED", "Handoff: CAPTCHA");
                    run_sink.commit_live("handoff_captcha");
                    run_sink.flush_if_pinned();
                    continue;
                } else if is_sensitive_handoff_observation(&vlm.observation)
                    && vlm.commands.iter().any(|c| c.trim().to_ascii_lowercase().starts_with("type "))
                {
                    eprintln!(
                        "[duplex/handoff] paused on payment/personal-info screen — handing control to user"
                    );
                    cur_task.clear();
                    pending_steps.clear();
                    history.clear();
                    task_running.store(false, Ordering::Relaxed);
                    state = SessionState::Idle;
                    set_hud("PAUSED", "Handoff: payment/auth");
                    continue;
                } else if vlm.tool == "snapshot" {
                    let flt = vlm.snapshot_filter.clone().unwrap_or_default();
                    if let Ok(res) = mcp.tool(
                        "desktop_snapshot",
                        json!({ "filter": flt, "max_lines": 35 }),
                    ) {
                        act_full = res["result"]["content"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let preview: String = act_full.chars().take(600).collect();
                        eprintln!("[duplex/snapshot] {} bytes", act_full.len());
                        history.push(format!("turn {turn} SNAPSHOT: {preview}"));
                    }
                } else if vlm.tool == "zoom"
                    && let Some(rect) = vlm.zoom
                {
                    if let Ok(res) = mcp.tool("desktop_look", json!({ "zoom": rect, "annotate": true }))
                        && let Some(zb64) = res["result"]["content"][1]["data"].as_str()
                    {
                        let zhdr = res["result"]["content"][0]["text"].as_str().unwrap_or("");
                        let zdims = parse_frame_dims(zhdr);
                        pending_zoom = Some((zb64.to_string(), rect, zdims));
                        act_full = format!("ZOOMED {rect:?} ({}x{})", zdims[0], zdims[1]);
                        eprintln!("[duplex/zoom] {rect:?} ({}x{})", zdims[0], zdims[1]);
                        history.push(format!(
                            "turn {turn}: zoomed {rect:?}. Output coordinates in normalized 0..1000 on the zoomed image (auto-remapped to full screen)."
                        ));
                    }
                } else if !vlm.commands.is_empty() {
                    let safe_cmds: Vec<String> = rewrite_url_open_for_browser(
                        sanitize_commands(&vlm.commands)
                            .into_iter()
                            .map(|c| {
                                if let Some(zrect) = active_zoom {
                                    remap_zoomed_command(&c, zrect, [1000, 1000], [1000, 1000])
                                } else {
                                    c
                                }
                            })
                            .collect(),
                        active_window_is_browser(&os_ctx),
                    );
                    if safe_cmds.is_empty() {
                        eprintln!(
                            "[duplex/guard] all commands filtered by sanitizer ({:?}); nudging model",
                            vlm.commands
                        );
                        history.push(format!(
                            "turn {turn}: commands {:?} were empty/degenerate and skipped. Emit a concrete command (click/type/press/scroll/open/focus) or tool='done'.",
                            vlm.commands
                        ));
                        continue;
                    }
                    let disp_rect = parse_primary_display_rect(&os_ctx);
                    for c in &safe_cmds {
                        if let Some(pt) = parse_click_xy(c) {
                            if recent_clicks.len() >= 6 {
                                recent_clicks.pop_front();
                            }
                            recent_clicks.push_back(pt);
                            // Flash click-through HUD reticle using real primary display geometry (0..1000 -> screen)
                            if let Some((dx, dy, dw, dh)) = disp_rect
                                && let Ok(mut h) = hud_state.lock()
                            {
                                let rx = (dx + (pt.0 as f64 / 1000.0) * dw).round() as i16;
                                let ry = (dy + (pt.1 as f64 / 1000.0) * dh).round() as i16;
                                h.reticle = Some((rx, ry, Instant::now() + Duration::from_millis(650)));
                            }
                        }
                    }
                    let click_only = safe_cmds.iter().all(|c| {
                        let v = c.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
                        v == "click" || v == "wait"
                    });
                    if click_only {
                        consecutive_click_only += 1;
                    } else {
                        consecutive_click_only = 0;
                        recent_clicks.clear();
                    }
                    let target_win = infer_target_window(&cur_task, &os_ctx, &safe_cmds);
                    if let Some(first_cmd) = safe_cmds.first() {
                        set_hud("LIVE", first_cmd);
                    }
                    let mut act_args = json!({
                        "commands": safe_cmds,
                        "coord_space": "norm1000",
                        "return_frame": true
                    });
                    if let Some(ref tw) = target_win {
                        act_args["target_window"] = json!(tw);
                    }
                    let s_act = run_sink.now_ms();
                    let t_act = Instant::now();
                    if let Ok(mut u) = ui_state.lock() {
                        u.status = "ACTING".into();
                        if let Some(ref tw) = target_win {
                            u.active_window = tw.clone();
                        }
                        u.push_log("ACT", safe_cmds.join(" ; "));
                    }
                    agent_acting.store(true, Ordering::Relaxed);
                    let act_call = mcp.tool("desktop_act", act_args);
                    agent_acting.store(false, Ordering::Relaxed);
                    let act_total_ms = t_act.elapsed().as_secs_f64() * 1000.0;
                    if let Ok(ref res) = act_call {
                        let txt = res["result"]["content"][0]["text"].as_str().unwrap_or("");
                        run_sink.record_span(
                            "Hands (X11 / AT-SPI2)",
                            "jarvis-mcp",
                            format!("turn {turn} desktop_act"),
                            s_act,
                            act_total_ms,
                            format!("{safe_cmds:?}"),
                            !res["result"]["isError"].as_bool().unwrap_or(false),
                        );
                        if let Some(settle) = parse_timing_field(txt, "settle") {
                            let act_only = parse_timing_field(txt, "act").unwrap_or(0.0);
                            run_sink.record_span(
                                "Eyes (jarvis-mcp)",
                                "jarvis-mcp",
                                format!("turn {turn} settle_diff"),
                                s_act + act_only,
                                settle,
                                "stability settle + diff bbox",
                                true,
                            );
                        }
                    }
                    match act_call {
                        Ok(res) => {
                            act_full = res["result"]["content"][0]["text"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            // Piggyback the settled annotated frame directly into the next turn!
                            if let Some(nb64) = res["result"]["content"][1]["data"].as_str() {
                                let nnotes = act_full
                                    .lines()
                                    .filter(|l| {
                                        l.starts_with("LAST_ACTION_MARKER:")
                                            || l.starts_with("SOM_ELEMENTS:")
                                            || l.starts_with("CHANGED_BBOX:")
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                pending_next_frame = Some((nb64.to_string(), nnotes));
                            }
                            // Invalidate cached OS context only when windows/active app actually changed
                            if !act_full.contains("OS_DELTA: no background changes") {
                                cached_os_ctx.clear();
                            }
                            let takeover = act_full.contains("USER_TAKEOVER:");
                            act_failed = res["result"]["isError"].as_bool().unwrap_or(false)
                                || takeover
                                || act_full.contains("DENIED:")
                                || act_full.contains("CONFIRM_REQUIRED:")
                                || act_full.contains("LOOP_DETECTED:")
                                || act_full.contains("STALE_OBSERVATION:")
                                || act_full.contains("Kill-switch is active");
                            let compact: String = act_full
                                .lines()
                                .filter(|l| {
                                    !l.starts_with("(Note:")
                                        && !l.starts_with("SOM_ELEMENTS:")
                                        && !l.starts_with("TIMING:")
                                })
                                .collect::<Vec<_>>()
                                .join(" | ");
                            let hist_cmds = summarize_commands_for_history(&safe_cmds);
                            let obs_brief: String = vlm.observation.chars().take(280).collect();
                            eprintln!("[duplex/act] {compact}");
                            history.push(format!(
                                "turn {turn}: obs=\"{obs_brief}\" | {hist_cmds} -> {compact}"
                            ));
                            if act_full.contains("LOOP_DETECTED:") {
                                consecutive_loop_blocks += 1;
                                if consecutive_loop_blocks >= 2 {
                                    eprintln!(
                                        "[duplex/guard] {consecutive_loop_blocks} consecutive LOOP_DETECTED turns — pausing for user guidance"
                                    );
                                    cur_task.clear();
                                    pending_steps.clear();
                                    history.clear();
                                    pending_zoom = None;
                                    recent_clicks.clear();
                                    consecutive_loop_blocks = 0;
                                    task_running.store(false, Ordering::Relaxed);
                                    state = SessionState::Idle;
                                    set_hud("LIVE", "Stuck — Listening...");
                                    run_sink.commit_live("loop_stopped");
                                    run_sink.flush_if_pinned();
                                    continue;
                                }
                            } else {
                                consecutive_loop_blocks = 0;
                            }
                            if consecutive_click_only >= 6 {
                                eprintln!(
                                    "[duplex/guard] {consecutive_click_only} consecutive click-only turns; nudging model to advance"
                                );
                                history.push(format!(
                                    "PROGRESS GUARD: You have emitted {consecutive_click_only} consecutive click-only turns without advancing the main goal. Persistent sidebars/property panels do not need to be closed by clicking the workspace — stop clicking UI chrome and perform the core action (stroke/drag/type/press) now."
                                ));
                                consecutive_click_only = 0;
                            }
                            if takeover {
                                eprintln!(
                                    "[duplex/stop] USER_TAKEOVER cancelled active task — reset to Listening"
                                );
                                cur_task.clear();
                                history.clear();
                                pending_zoom = None;
                                recent_clicks.clear();
                                task_running.store(false, Ordering::Relaxed);
                                state = SessionState::Idle;
                                set_hud("LIVE", "Mouse stop — Listening...");
                                continue;
                            } else if !act_failed
                                && act_full.contains("SCREEN_CHANGED: true")
                                && is_single_step_command(&cur_task)
                            {
                                eprintln!(
                                    "[duplex/done] completed single-step command \"{cur_task}\""
                                );
                                if recent_tasks.len() >= 4 {
                                    recent_tasks.pop_front();
                                }
                                recent_tasks.push_back(format!("\"{cur_task}\" -> completed"));
                                if let Some(next_step) = pending_steps.pop_front() {
                                    eprintln!("[duplex/queue] advancing to next step: \"{next_step}\"");
                                    cur_task = next_step;
                                    history = recent_tasks
                                        .iter()
                                        .map(|p| format!("PREVIOUS CONTEXT: {p}"))
                                        .collect();
                                    turn = 0;
                                    pending_zoom = None;
                                    recent_clicks.clear();
                                    state = SessionState::Running;
                                    set_hud("LIVE", &cur_task);
                                } else {
                                    cur_task.clear();
                                    history.clear();
                                    state = SessionState::Idle;
                                    set_hud("LIVE", "Listening...");
                                }
                                continue;
                            } else if active_zoom.is_none()
                                && click_only
                                && !act_full.contains("SCREEN_CHANGED: true")
                                && let Some(zrect) = detect_click_cluster(&recent_clicks, [1000, 1000])
                                && let Ok(zres) = mcp.tool("desktop_look", json!({ "zoom": zrect, "annotate": true }))
                                && let Some(zb64) = zres["result"]["content"][1]["data"].as_str()
                            {
                                let zhdr = zres["result"]["content"][0]["text"].as_str().unwrap_or("");
                                let zdims = parse_frame_dims(zhdr);
                                pending_zoom = Some((zb64.to_string(), zrect, zdims));
                                recent_clicks.clear();
                                eprintln!(
                                    "[duplex/auto-zoom] oscillating clicks detected; auto-zooming {zrect:?} ({}x{})",
                                    zdims[0], zdims[1]
                                );
                                history.push(format!(
                                    "AUTO-ZOOMED into {zrect:?}. Output coordinates in normalized 0..1000 on the zoomed image (auto-remapped to full screen)."
                                ));
                            }
                        }
                        Err(err) => {
                            act_failed = true;
                            eprintln!("[duplex/act] error: {err}");
                            history.push(format!("turn {turn}: act error {err}"));
                        }
                    }
                } else if vlm.done.is_none() {
                    eprintln!("[duplex/guard] tool={} returned empty commands; nudging model", vlm.tool);
                    history.push(format!(
                        "turn {turn}: returned tool='{}' with empty commands []. Emit concrete commands (click/drag/stroke/type/press) or return tool='done' if finished.",
                        vlm.tool
                    ));
                }

                if let Some(tp) = run_sink.trace_path()
                    && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&tp)
                {
                    let rec = json!({
                        "turn": turn,
                        "task": cur_task,
                        "observation": vlm.observation,
                        "tool": vlm.tool,
                        "commands": vlm.commands,
                        "done": vlm.done,
                        "inference_ms": vlm.inference_ms,
                        "act_result": act_full,
                        "active_bg_jobs": active_bg_jobs,
                    });
                    let _ = writeln!(f, "{rec}");
                }

                if let Some(summary) = vlm.done {
                    if act_failed && vlm.tool != "done" {
                        eprintln!(
                            "[duplex/guard] ignored premature done after failed action; retrying"
                        );
                    } else {
                        eprintln!("[duplex/done] {summary}");
                        if args.exit_on_done || (!args.task.is_empty() && args.stdin_mode) {
                            set_hud("LIVE", &summary);
                            if args.save_frames
                                && let Some(fdir) = run_sink.frames_dir()
                                && let Some((ref final_b64, _)) = pending_next_frame
                                && let Ok(jpg_bytes) = base64::engine::general_purpose::STANDARD.decode(final_b64)
                            {
                                let fp = fdir.join(format!("turn_{:03}_final.jpg", turn + 1));
                                let _ = fs::write(fp, jpg_bytes);
                            }
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        if recent_tasks.len() >= 4 {
                            recent_tasks.pop_front();
                        }
                        recent_tasks.push_back(format!("\"{cur_task}\" -> {summary}"));
                        if let Some(next_step) = pending_steps.pop_front() {
                            eprintln!("[duplex/queue] advancing to next step: \"{next_step}\"");
                            cur_task = next_step;
                            history = recent_tasks
                                .iter()
                                .map(|p| format!("PREVIOUS CONTEXT: {p}"))
                                .collect();
                            turn = 0;
                            pending_zoom = None;
                            recent_clicks.clear();
                            state = SessionState::Running;
                            set_hud("LIVE", &cur_task);
                        } else {
                            cur_task.clear();
                            history.clear();
                            state = SessionState::Idle;
                            set_hud("LIVE", "Listening...");
                            run_sink.mark_grace();
                            run_sink.flush_if_pinned();
                            eprintln!("[duplex] listening for next voice command (episode will save to History after {EPISODE_GRACE_SECS}s idle)...");
                        }
                    }
                }
            }
            Err(err) => {
                if err.starts_with("PREEMPTED:") {
                    eprintln!("[duplex/preempt] aborted in-flight VLM turn {turn}");
                } else {
                    eprintln!("[duplex/vlm] error: {err}");
                    consecutive_brain_errors += 1;
                    if brain_error_is_fatal(&err) || consecutive_brain_errors >= MAX_BRAIN_ERRORS {
                        // Retrying cannot fix a spend limit or a login problem, and a brain that
                        // keeps failing burns calls forever (one session made ~270 failed calls).
                        let why: String = err.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
                        eprintln!("[duplex/stop] brain unavailable, task stopped: {why}");
                        cur_task.clear();
                        pending_steps.clear();
                        history.clear();
                        pending_zoom = None;
                        recent_clicks.clear();
                        consecutive_loop_blocks = 0;
                        consecutive_brain_errors = 0;
                        task_running.store(false, Ordering::Relaxed);
                        state = SessionState::Idle;
                        set_hud("PAUSED", "Brain unavailable");
                        run_sink.commit_live("brain_unavailable");
                        run_sink.flush_if_pinned();
                    } else {
                        // Brief, growing pause between retries of a transient failure.
                        thread::sleep(Duration::from_millis(400 * consecutive_brain_errors as u64));
                    }
                }
            }
        }
    }

    // Flush any active episode on shutdown (saves nothing if app was purely idle!)
    run_sink.commit_live("shutdown");
    if let Some((ref d, ref rec)) = run_sink.pinned {
        if let Ok((fg_html, _)) = rec.flush_artifacts() {
            eprintln!("[duplex/flamegraph] {}", fg_html.display());
        }
        let summary_json = json!({
            "run_dir": d.display().to_string(),
            "turns": turn,
            "frames_rx": stats.frames_rx.load(Ordering::Relaxed),
            "frames_changed": stats.frames_changed.load(Ordering::Relaxed),
            "audio_chunks": stats.audio_chunks.load(Ordering::Relaxed),
            "final_task": cur_task,
            "recent_tasks": recent_tasks.iter().cloned().collect::<Vec<_>>(),
            // Ground truth for the harness: what is actually on screen at exit, read before the
            // display is torn down (the agent's own `done` claim is never trusted).
            "final_desktop_context": mcp
                .tool("desktop_context", json!({}))
                .ok()
                .and_then(|c| c["result"]["content"][0]["text"].as_str().map(str::to_string))
                .unwrap_or_default(),
        });
        let _ = fs::write(
            d.join("duplex_result.json"),
            serde_json::to_string_pretty(&summary_json).unwrap_or_default(),
        );
    }
    eprintln!(
        "[duplex/summary] frames_rx={} frames_changed={} audio_chunks={}",
        stats.frames_rx.load(Ordering::Relaxed),
        stats.frames_changed.load(Ordering::Relaxed),
        stats.audio_chunks.load(Ordering::Relaxed)
    );
    Ok(())
}

/// Captures a single hands-free voice utterance via `parecord` + calibrated RMS VAD + the configured STT,
/// prints the transcript to stdout, and exits.
pub fn run_listen_once(vad_rms: u32, vad_silence_ms: u64, stt: &SlotConfig) -> Result<String, String> {
    if !stt.is_set() {
        return Err("no [stt] url or command configured".into());
    }
    let silence_limit = ((vad_silence_ms.max(120)) / 40) as u32;
    let (bin, cmd_args) = pick_audio_cmd("")
        .ok_or_else(|| "no parecord/arecord/pw-record found for voice capture".to_string())?;
    let mut child = Command::new(&bin)
        .args(&cmd_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn {bin}: {e}"))?;
    let mut out = child.stdout.take().ok_or("missing audio stdout")?;

    let mut buf = [0u8; 1280];
    let mut pre_roll: VecDeque<[u8; 1280]> = VecDeque::with_capacity(10);
    let mut speaking = false;
    let mut silence_chunks: u32 = 0;
    let mut pcm_buf: Vec<u8> = Vec::new();
    let mut calib_sum: u64 = 0;
    let mut calib_n: u64 = 0;
    let mut threshold = vad_rms;

    let result = loop {
        if out.read_exact(&mut buf).is_err() {
            break Err("audio capture stream ended".into());
        }
        let rms = rms_s16le(&buf);
        if calib_n < 10 {
            calib_sum += rms as u64;
            calib_n += 1;
            if calib_n == 10 {
                let ambient = (calib_sum / 10) as u32;
                threshold = (ambient.saturating_mul(5)).clamp(60, 350).min(vad_rms.max(60));
                eprintln!(
                    "[jarvis-listen] ready (noise_floor={ambient}, vad_rms={threshold}, silence_ms={}, pre_roll_ms=400)",
                    silence_limit * 40
                );
            }
            continue;
        }
        if rms >= threshold {
            silence_chunks = 0;
            if !speaking {
                speaking = true;
                pcm_buf.clear();
                for chunk in &pre_roll {
                    pcm_buf.extend_from_slice(chunk);
                }
                pre_roll.clear();
                eprintln!("[jarvis-listen] speech detected (RMS={rms})...");
            }
            pcm_buf.extend_from_slice(&buf);
        } else if speaking {
            pcm_buf.extend_from_slice(&buf);
            silence_chunks += 1;
            if silence_chunks >= silence_limit {
                speaking = false;
                silence_chunks = 0;
                if let Some(heard) = transcribe_audio(&pcm_buf, stt) {
                    break Ok(heard);
                }
                pcm_buf.clear();
            }
        } else {
            if pre_roll.len() >= 10 {
                pre_roll.pop_front();
            }
            pre_roll.push_back(buf);
        }
    };

    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_and_login_errors_are_fatal_but_a_bad_reply_is_retried() {
        // The kind of reply that was retried ~270 times in a live session.
        assert!(brain_error_is_fatal("no JSON object in reply: You've hit your monthly spend limit \u{b7} your 5-hour limit resets soon"));
        assert!(brain_error_is_fatal("HTTP error (HTTP/1.1 429): rate limit exceeded"));
        assert!(brain_error_is_fatal("command exited 1: Not logged in \u{b7} Please run /login"));
        assert!(brain_error_is_fatal("HTTP error 401 Unauthorized: invalid api key"));
        // Transient problems get a few retries before the task is stopped.
        assert!(!brain_error_is_fatal("no JSON object in reply: Sure, here is the screen"));
        assert!(!brain_error_is_fatal("command timed out after 180s"));
        assert!(!brain_error_is_fatal("curl: (28) Operation timed out"));
        assert_eq!(MAX_BRAIN_ERRORS, 3);
    }

    #[test]
    fn rms_computes_silence_and_tone() {
        let silence = [0u8; 16];
        assert_eq!(rms_s16le(&silence), 0);

        let mut tone = Vec::new();
        for _ in 0..8 {
            tone.extend_from_slice(&1000i16.to_le_bytes());
        }
        assert_eq!(rms_s16le(&tone), 1000);
    }

    #[test]
    fn l0_reflex_handles_tabs_scroll_and_skips_compound() {
        assert_eq!(
            match_l0_reflex("focus obsidian"),
            Some(vec!["focus \"obsidian\"".into()])
        );
        assert_eq!(
            match_l0_reflex("go back to the tab you were in before."),
            Some(vec!["press ctrl+shift+tab".into()])
        );
        assert_eq!(
            match_l0_reflex("new tab"),
            Some(vec!["press ctrl+t".into()])
        );
        assert_eq!(
            match_l0_reflex("Open Obsidian and draw a diagram"),
            None
        );
        assert!(is_filler_utterance("Mm-"));
        assert!(is_filler_utterance("Okay."));
        assert!(!is_filler_utterance("Open Firefox"));
    }

    #[test]
    fn extracts_background_task_and_sanitizes_double_escape() {
        assert_eq!(
            extract_background_task("In the background, open Firecrawl docs"),
            Some("open Firecrawl docs".into())
        );
        assert_eq!(extract_background_task("Open Obsidian"), None);

        let cleaned = sanitize_commands(&[
            "press Escape".into(),
            "press Escape".into(),
            "click 100 200".into(),
        ]);
        assert_eq!(cleaned, vec!["press Escape", "click 100 200"]);
    }

    #[test]
    fn detects_calendar_click_cluster_and_remaps_zoomed_coords() {
        let mut clicks = VecDeque::new();
        clicks.push_back((226, 292));
        clicks.push_back((180, 292));
        clicks.push_back((226, 322));
        let rect = detect_click_cluster(&clicks, [1280, 720]).expect("should detect cluster");
        assert!(rect[0] >= 0.0 && rect[2] <= 1.0 && rect[2] > rect[0]);

        // Center of a [0.0, 0.0, 0.5, 0.5] crop on a 800x450 zoomed image (400, 225) maps to (320, 180) in full 1280x720 frame.
        let mapped = remap_zoomed_command("click 400 225", [0.0, 0.0, 0.5, 0.5], [800, 450], [1280, 720]);
        assert_eq!(mapped, "click 320 180");
        assert_eq!(parse_frame_dims("FRAME: 800x450 JPEG (42.1 KB)"), [800, 450]);
        assert_eq!(
            parse_primary_display_rect("DISPLAYS: D1: DP-0 (1920x1080 at 0,206) | D2: HDMI-0 (2560x1440 at 1920,0)"),
            Some((0.0, 206.0, 1920.0, 1080.0))
        );
        let dyn_ctx = "ACTIVE_WINDOW: [D1 · gnome-terminal] \"Terminal\" (cwd=/tmp)\nBACKGROUND_WINDOWS:\n  - [D1 · zen-browser] \"Docs - Zen Browser\"";
        assert_eq!(
            infer_target_window("switch to zen and open a tab", dyn_ctx, &["press ctrl+t".into()]),
            Some("zen".into())
        );
        // Regression test: never hijack focus back to Spotify when Brave is already active
        // and the model is opening a new tab / searching in a multi-app task!
        let spotify_brave_ctx = "ACTIVE_WINDOW: [D1 · brave-browser] \"YouTube - Brave\"\nBACKGROUND_WINDOWS:\n  - [D1 · spotify] \"The Weeknd - Starboy\"";
        assert_eq!(
            infer_target_window(
                "Go back to Spotify, play a song, then go to a new tab and search it up",
                spotify_brave_ctx,
                &["press ctrl+t".into(), "type \"Starboy\"".into(), "press enter".into()],
            ),
            None
        );
        assert!(l0_error_reason(&Ok(json!({"result": {"isError": true, "content": [{"text": "FAILED: no installed desktop application"}]}}))).is_some());
        assert!(l0_error_reason(&Ok(json!({"result": {"isError": false, "content": [{"text": "SENT: open"}]}}))).is_none());
        assert!(is_sensitive_handoff_observation("I see the Payment Details form with Card number"));
        assert!(!is_sensitive_handoff_observation("Brave Search results page"));
        assert!(is_captcha_observation("Amazon is showing a CAPTCHA page with 'I am human'"));
        assert!(!is_captcha_observation("Amazon search results for mechanical keyboards"));
        assert!(is_single_step_command("Continue."));
        assert!(is_single_step_command("Click on the first account."));
        assert!(!is_single_step_command("Click checkout and enter promo code"));
        assert!(is_incomplete_fragment("Now search"));
        assert!(is_incomplete_fragment("Click on"));
        assert!(is_incomplete_fragment("Open Brave, go to Amazon or eBay and search for"));
        assert!(is_incomplete_fragment("I'm open Wikipedia and."));
        assert!(is_incomplete_fragment("Open Hacker News, then"));
        assert!(!is_incomplete_fragment("Wait for the page to open"));
        assert!(!is_incomplete_fragment("Scroll down"));
        assert!(!is_incomplete_fragment("Open Brave"));
        assert_eq!(
            rewrite_url_open_for_browser(vec!["open \"news.ycombinator.com\"".into()], true),
            vec!["press ctrl+l", "type \"news.ycombinator.com\"", "press enter"]
        );
        assert_eq!(
            rewrite_url_open_for_browser(vec!["open \"brave\"".into()], true),
            vec!["open \"brave\""]
        );
        assert!(active_window_is_browser("ACTIVE_WINDOW: [D1 · brave-browser] \"Hacker News - Brave\""));
        assert!(!active_window_is_browser("ACTIVE_WINDOW: [D1 · obsidian] \"Vault - Obsidian\""));

        // Acoustic benchmark & ambient suppression tests
        let (med, p90, st, kt) =
            compute_acoustic_thresholds(&[20, 22, 25, 21, 24, 23, 28, 35, 19, 22], 120);
        assert!(med >= 21.0 && p90 >= 28.0);
        assert!(st >= 120 && kt < st);
        let (_, _, noisy_st, _) = compute_acoustic_thresholds(&[80, 85, 90, 82, 110, 88], 120);
        assert!(noisy_st > 250);

        let mut quiet = vec![0u8; 640];
        for s in quiet.chunks_exact_mut(2) {
            s.copy_from_slice(&20i16.to_le_bytes());
        }
        let before_q = rms_s16le(&quiet);
        suppress_ambient_pcm(&mut quiet, 25.0);
        assert!(rms_s16le(&quiet) < before_q / 3);
    }

    #[cfg(unix)]
    #[test]
    fn stt_command_accepts_plain_text_or_json_and_reports_failures() {
        let wav = std::env::temp_dir().join(format!("jarvis-stt-unit-{}.wav", std::process::id()));
        write_wav_16k_mono(&wav, &[0u8; 32000]).unwrap();
        let cfg = |c: &str| SlotConfig { command: c.into(), ..Default::default() };
        assert_eq!(run_stt(&wav, &cfg("echo '  scroll down '")).unwrap(), "scroll down");
        assert_eq!(run_stt(&wav, &cfg(r#"echo '{"text": "open files"}'"#)).unwrap(), "open files");
        // {wav} is substituted with the real path.
        assert_eq!(run_stt(&wav, &cfg("test -s {wav} && echo ok")).unwrap(), "ok");
        assert!(run_stt(&wav, &cfg("exit 3")).unwrap_err().contains("exited"));
        assert!(run_stt(&wav, &SlotConfig::default()).is_err());
        let _ = fs::remove_file(&wav);
    }
}
