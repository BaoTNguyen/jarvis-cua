//! Pure-Rust CLI entrypoint (`jarvis-live`) for duplex A/V, click-through HUD, and eval.

mod attach;
mod audio_pcm;
mod inputs;
mod stream_conn;
#[cfg(not(target_os = "linux"))]
mod mic;
mod config;
mod duplex;
mod eval;
mod flamegraph;
mod harness;
mod hotkey;
mod hud;
mod llm;
mod mcp_client;
mod native_ui;
mod runs_store;
mod ui;
mod voice_sim;
#[cfg(test)]
mod slot_matrix_test;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use config::{
    SlotConfig,
    BrainDiscovery, JarvisConfig, brain_health, default_config_path, hotkey_platform_warning,
    init_config, load_config, print_mcp_setup_json, run_doctor, save_config,
};
use duplex::{DuplexArgs, run_duplex, run_listen_once};
use eval::{EvalArgs, run_eval, run_suite};
use harness::{HarnessArgs, run_harness};
use hud::{HudState, spawn_hud};

fn print_help() {
    eprintln!(
        "jarvis-live: pure-Rust duplex A/V, X11 HUD, pluggable model slots, and deterministic eval for jarvis-mcp\n\n\
         Usage:\n\
           jarvis-live init [--force]                   Auto-discover active models (local, cloud API, or seat) -> ~/.config/jarvis-cua/config.toml\n\
           jarvis-live configure [--config PATH] [--seat] [--brain-url URL] [--brain-model ID] [--brain-key-env ENV] [--brain-mode standard|omni|seat] [--stt-url URL] [--stt-key-env ENV] [--system1-url URL] [--system1-model ID] [--grounder-url URL] [--grounder-model ID] [--hotkey KEY] [--allow-control] [--deny-control]\n\
           jarvis-live ui [--config PATH] [--port N] [--demo] [--tab live|history] [--web] [--screenshot PATH]  Launch the native GPU Control Panel & History/Flame Graph UI\n\
           jarvis-live attach [list [--json] | use <slot> <id> | test <slot> <id>] [--config PATH]  Find running models/agents/speech models and plug them into a slot
\n           jarvis-live doctor [--config PATH]           Probe all configured model slots (brain/stt/system1/grounder)\n\
           jarvis-live mcp-config [--config PATH]       Print ready-to-paste MCP client JSON for jarvis-mcp\n\
           jarvis-live duplex [--config PATH] [--omni] [--live] [--background] [--hud] [--stdin] [--audio-device DEV] [--run-dir DIR] [--save-frames] [--exit-on-done] [--task \"...\"] [--endpoint URL] [--model ID] [--gliner-url URL] [--omniparser-url URL] [--grounder-url URL] [--grounder-model ID] [--stt-url URL] [--max-turns N]\n\
           jarvis-live harness --task \"...\" [--barge-in \"...\"] [--barge-in-delay-secs S] [--voice slt|rms|awb|kal16] [--speech-profile clean|natural|stutter|noisy_room] [--tts-url URL] [--ambient-noise F] [--text-only] [--max-turns N] [--timeout-secs S] [--min-screen-changes N] [--max-wer F] [--max-wall-ms MS] [--verify-act-contains STR] [--verify-file-exists PATH] [--verify-window-title STR] [--out-dir DIR]\n\
           jarvis-live eval [--suite] [--task \"...\"] [--live] [--background] [--scripted]\n\
           jarvis-live listen [--vad-rms N]\n\
           jarvis-live hud [--label TEXT]\n\
           jarvis-live runs [list [--limit N] | show <run_id>]  Inspect finalized episodes, transcripts, and flame graph bottlenecks (JSON)\n\
           jarvis-live flamegraph <run_dir>"
    );
}

/// `configure --<slot>-<field> VALUE` for slot in brain/stt/system1/grounder and field in
/// url/model/key-env/command (plus `--brain-mode`).
fn set_slot_flag(cfg: &mut JarvisConfig, flag: &str, v: String) -> bool {
    let Some((slot, field)) = flag.strip_prefix("--").and_then(|r| {
        ["brain", "stt", "system1", "grounder"]
            .iter()
            .find_map(|s| r.strip_prefix(s).and_then(|f| f.strip_prefix('-')).map(|f| (*s, f)))
    }) else {
        return false;
    };
    if slot == "brain" {
        let b = &mut cfg.brain;
        match field {
            "url" => b.url = v,
            "model" => b.model = v,
            "key-env" => b.api_key_env = v,
            "command" => b.command = v,
            "mode" => b.mode = v,
            _ => return false,
        }
        if field == "url" && cfg.is_seat() {
            cfg.brain.mode = "standard".into();
        }
        return true;
    }
    let s = match slot {
        "stt" => &mut cfg.stt,
        "system1" => &mut cfg.system1,
        _ => &mut cfg.grounder,
    };
    match field {
        "url" => s.url = v,
        "model" => s.model = v,
        "key-env" => s.api_key_env = v,
        "command" => s.command = v,
        _ => return false,
    }
    true
}

fn main() {
    let mut args = std::env::args().skip(1);
    // Zero-flag launch (`jarvis-live`) opens the native desktop UI directly!
    let sub = args.next().unwrap_or_else(|| "ui".into());

    match sub.as_str() {
        "init" => {
            let force = args.any(|a| a == "--force");
            match init_config(force) {
                Ok((p, cfg, disc)) => {
                    println!("Config ready at: {}", p.display());
                    match disc {
                        BrainDiscovery::LocalServer => {
                            println!(
                                "  brain    : {} (model={}, mode={})",
                                cfg.brain.url,
                                cfg.brain.model,
                                if cfg.is_omni() { "omni" } else { "standard" }
                            );
                        }
                        BrainDiscovery::CloudEnv(env_name) => {
                            println!(
                                "  brain    : {} (model={}, api_key_env={}, mode=standard)",
                                cfg.brain.url, cfg.brain.model, env_name
                            );
                        }
                        BrainDiscovery::ActiveSeat(seat_name) => {
                            println!(
                                "  brain    : MCP host agent ({seat_name} seat detected, mode=seat)"
                            );
                        }
                        BrainDiscovery::NoneDetected => {
                            println!(
                                "  brain    : unassigned (no running local server, cloud API key, or agent seat detected)"
                            );
                            println!(
                                "             Plug in any model/provider with `jarvis-live configure --brain-url <URL> --brain-model <ID> [--brain-key-env <ENV>]`"
                            );
                            println!(
                                "             OR enable agent seat mode with `jarvis-live configure --seat`."
                            );
                        }
                    }
                    println!(
                        "  controls : hotkey={}, allow_control={}, keep_log={}, ui_port={}",
                        cfg.controls.interrupt_hotkey,
                        cfg.controls.allow_control,
                        cfg.controls.keep_log,
                        cfg.controls.ui_port
                    );
                    println!(
                        "  stt      : {}",
                        if cfg.is_omni() {
                            "skipped (omni mode)"
                        } else if cfg.stt.url.is_empty() {
                            "off (resident dictation via --stdin or unset)"
                        } else {
                            &cfg.stt.url
                        }
                    );
                    println!(
                        "  system1  : {}",
                        if cfg.system1.url.is_empty() {
                            "off (optional)"
                        } else {
                            &cfg.system1.url
                        }
                    );
                    println!(
                        "  grounder : {}",
                        if cfg.grounder.url.is_empty() {
                            "off (optional)"
                        } else {
                            &cfg.grounder.url
                        }
                    );
                }
                Err(err) => {
                    eprintln!("[jarvis-live] init error: {err}");
                    std::process::exit(2);
                }
            }
        }
        "configure" => {
            let raw_args: Vec<String> = args.collect();
            let mut cfg_path: Option<PathBuf> = None;
            for pair in raw_args.windows(2) {
                if pair[0] == "--config" {
                    cfg_path = Some(PathBuf::from(&pair[1]));
                }
            }
            let mut cfg = load_config(cfg_path.as_deref());
            let mut it = raw_args.into_iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--config" => {
                        let _ = it.next();
                    }
                    "--seat" => {
                        cfg.brain.mode = "seat".into();
                        cfg.brain.url.clear();
                        cfg.brain.model.clear();
                        cfg.brain.api_key_env.clear();
                    }
                    "--hotkey" => {
                        if let Some(v) = it.next() {
                            if let Some(parsed) = hotkey::parse_hotkey(&v) {
                                cfg.controls.interrupt_hotkey = parsed.raw;
                            } else {
                                eprintln!("[jarvis-live] invalid hotkey: {v}");
                                std::process::exit(2);
                            }
                        }
                    }
                    "--allow-control" => {
                        cfg.controls.allow_control = true;
                    }
                    "--deny-control" => {
                        cfg.controls.allow_control = false;
                    }
                    other => {
                        let v = it.next().unwrap_or_default();
                        if !set_slot_flag(&mut cfg, other, v) {
                            eprintln!("[jarvis-live] unknown configure flag: {other}");
                            std::process::exit(2);
                        }
                    }
                }
            }
            match save_config(&cfg, cfg_path.as_deref()) {
                Ok(p) => {
                    println!("Saved config: {}", p.display());
                    run_doctor(&cfg);
                }
                Err(err) => {
                    eprintln!("[jarvis-live] configure error: {err}");
                    std::process::exit(2);
                }
            }
        }
        "doctor" => {
            let mut cfg_path: Option<PathBuf> = None;
            while let Some(a) = args.next() {
                if a == "--config" {
                    cfg_path = args.next().map(PathBuf::from);
                }
            }
            let cfg = load_config(cfg_path.as_deref());
            if !run_doctor(&cfg) {
                std::process::exit(1);
            }
        }
        "ui" => {
            let mut cfg_path: Option<PathBuf> = None;
            let mut port_override: Option<u16> = None;
            let mut demo = false;
            let mut web_only = false;
            let mut initial_tab = native_ui::ActiveTab::Live;
            let mut screenshot_out: Option<PathBuf> = None;
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--config" => cfg_path = args.next().map(PathBuf::from),
                    "--port" => port_override = args.next().and_then(|s| s.parse().ok()),
                    "--demo" => demo = true,
                    "--web" => web_only = true,
                    "--tab" => {
                        if let Some(t) = args.next()
                            && t.eq_ignore_ascii_case("history")
                        {
                            initial_tab = native_ui::ActiveTab::History;
                        }
                    }
                    "--screenshot" => screenshot_out = args.next().map(PathBuf::from),
                    _ => {}
                }
            }
            // First launch without the installer: discover the user's models instead of using
            // hardcoded defaults (which a later hotkey save would also pin to disk, blocking `init`).
            let mut first_run_note = None;
            if cfg_path.is_none() && !demo && !default_config_path().exists() {
                first_run_note = Some(match init_config(false) {
                    Ok((p, _, disc)) => format!("First run: auto-detected models ({disc:?}) -> {}", p.display()),
                    Err(e) => format!("First run: model auto-detection failed: {e}"),
                });
            }
            let cfg = load_config(cfg_path.as_deref());
            let port = port_override.unwrap_or(cfg.controls.ui_port);
            let mut state = ui::UiState::from_config(&cfg);
            if let Some(note) = first_run_note {
                state.push_log("SYS", note);
            }
            if demo {
                state.allow_control = true;
                state.status = "ACTING".into();
                state.current_task = "Search Amazon for non-mechanical ergonomic keyboards".into();
                state.pending_steps = vec!["Compare top 3 under $80".into()];
                state.active_window = "Brave Browser (D2)".into();
                state.audio_status = "Calibrated (floor -42 dB, voice ready)".into();
                state.push_log("SYS", "Ambient noise benchmark complete (floor=38 RMS)");
                state.push_log("VOICE", "Search Amazon for non-mechanical ergonomic keyboards");
                state.push_log("ACT", "ctrl+l ; type https://amazon.com ; press Return");
                state.push_log("ACT", "click #14@(456,135) ; type non-mechanical ergonomic keyboard ; press Return");
            } else {
                state.push_log(
                    "SYS",
                    format!(
                        "Control Panel ready (interrupt hotkey: {}, permission: {})",
                        state.interrupt_hotkey,
                        if state.allow_control { "ALLOWED" } else { "LOCKED" }
                    ),
                );
            }
            if !demo && let Some(w) = hotkey_platform_warning() {
                state.push_log("WARN", w);
            }
            let ui_state = Arc::new(Mutex::new(state));
            if !demo {
                // Off the UI thread: an unreachable host can take up to the probe timeout.
                let (st, probe_cfg) = (ui_state.clone(), cfg.clone());
                std::thread::spawn(move || {
                    let (kind, msg) = match brain_health(&probe_cfg) {
                        Ok(m) => ("SYS", format!("Brain: {m}")),
                        Err(e) => ("WARN", format!("Brain not ready: {e}")),
                    };
                    if let Ok(mut s) = st.lock() {
                        s.push_log(kind, msg);
                    }
                });
            }
            let allow_flag = Arc::new(AtomicBool::new(if demo { true } else { cfg.controls.allow_control }));
            let hk_spec = Arc::new(Mutex::new(cfg.controls.interrupt_hotkey.clone()));
            let stop = Arc::new(AtomicBool::new(false));
            let ui_state_int = ui_state.clone();
            let allow_int = allow_flag.clone();
            let handles = Arc::new(ui::UiHandles {
                state: ui_state,
                allow_control: allow_flag,
                hotkey_spec: hk_spec,
                inputs: inputs::InputFlags::new(cfg.inputs.mic, cfg.inputs.screen),
                config_path: cfg_path,
                on_interrupt: Arc::new(move || {
                    if let Ok(mut s) = ui_state_int.lock() {
                        s.current_task.clear();
                        s.pending_steps.clear();
                        s.status = if allow_int.load(std::sync::atomic::Ordering::Relaxed) {
                            "LISTENING".into()
                        } else {
                            "LOCKED".into()
                        };
                        s.push_log("STOP", "Interrupted from Control Panel — reset to Listening");
                    }
                }),
            });
            // Keep the lightweight local HTTP API alive for agents (unless --port 0)
            if port > 0
                && let Some(url) = ui::spawn_ui_server(port, handles.clone(), stop.clone())
            {
                println!("Jarvis Local API -> {url}");
            }
            if web_only {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            } else {
                let res = native_ui::run_native_ui(
                    handles,
                    native_ui::NativeUiOptions {
                        initial_tab,
                        screenshot_out,
                    },
                );
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Err(err) = res {
                    eprintln!("[jarvis-live] {err}");
                    std::process::exit(2);
                }
            }
        }
        "mcp-config" => {
            let mut cfg_path: Option<PathBuf> = None;
            while let Some(a) = args.next() {
                if a == "--config" {
                    cfg_path = args.next().map(PathBuf::from);
                }
            }
            let cfg = load_config(cfg_path.as_deref());
            print_mcp_setup_json(&cfg);
        }
        "duplex" => {
            let raw_args: Vec<String> = args.collect();
            let mut cfg_path: Option<PathBuf> = None;
            for pair in raw_args.windows(2) {
                if pair[0] == "--config" {
                    cfg_path = Some(PathBuf::from(&pair[1]));
                }
            }
            let cfg = load_config(cfg_path.as_deref());
            let mut d = DuplexArgs {
                live: false,
                background: false,
                hud: false,
                stdin_mode: false,
                mic_on: cfg.inputs.mic,
                screen_on: cfg.inputs.screen,
                vad_rms: 120,
                vad_silence_ms: 800,
                stream_socket: stream_conn::default_address(std::process::id()),
                smoke_seconds: 0.0,
                task: String::new(),
                endpoint: cfg.brain.target(),
                model: cfg.brain.model.clone(),
                api_key: JarvisConfig::resolve_api_key(&cfg.brain.api_key_env).unwrap_or_default(),
                omni_mode: cfg.is_omni(),
                system1: cfg.system1.clone(),
                omniparser_url: if cfg.grounder_is_box_detector() {
                    cfg.grounder.url.clone()
                } else {
                    String::new()
                },
                grounder: cfg.point_grounder(),
                stt: cfg.stt.clone(),
                max_turns: 0,
                interrupt_hotkey: cfg.controls.interrupt_hotkey.clone(),
                allow_control: cfg.controls.allow_control,
                keep_log: cfg.controls.keep_log,
                ui_port: cfg.controls.ui_port,
                config_path: cfg_path.clone(),
                config: Some(cfg.clone()),
                audio_device: String::new(),
                run_dir: None,
                save_frames: false,
                exit_on_done: false,
            };
            let mut it = raw_args.into_iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--config" => {
                        let _ = it.next();
                    }
                    "--live" => d.live = true,
                    "--background" => {
                        d.background = true;
                        d.allow_control = true;
                    }
                    "--hud" => d.hud = true,
                    "--stdin" => d.stdin_mode = true,
                    "--mic" | "--screen" => {
                        let on = !matches!(it.next().as_deref(), Some("off" | "false" | "0"));
                        if a == "--mic" {
                            d.mic_on = on;
                        } else {
                            d.screen_on = on;
                        }
                    }
                    "--omni" => d.omni_mode = true,
                    "--allow-control" => d.allow_control = true,
                    "--hotkey" => {
                        if let Some(v) = it.next() {
                            d.interrupt_hotkey = v;
                        }
                    }
                    "--ui-port" => {
                        if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                            d.ui_port = v;
                        }
                    }
                    "--task" => d.task = it.next().unwrap_or_default(),
                    "--endpoint" => {
                        if let Some(v) = it.next() {
                            d.endpoint = v;
                        }
                    }
                    "--model" => {
                        if let Some(v) = it.next() {
                            d.model = v;
                        }
                    }
                    "--api-key" => d.api_key = it.next().unwrap_or_default(),
                    "--gliner-url" => d.system1.url = it.next().unwrap_or_default(),
                    "--omniparser-url" => d.omniparser_url = it.next().unwrap_or_default(),
                    "--grounder-url" => {
                        d.grounder = SlotConfig { url: it.next().unwrap_or_default(), ..Default::default() };
                    }
                    "--grounder-model" => d.grounder.model = it.next().unwrap_or_default(),
                    "--stt-url" => d.stt.url = it.next().unwrap_or_default(),
                    "--max-turns" => {
                        if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                            d.max_turns = v;
                        }
                    }
                    "--vad-rms" => {
                        if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                            d.vad_rms = v;
                        }
                    }
                    "--vad-silence-ms" => {
                        if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                            d.vad_silence_ms = v;
                        }
                    }
                    "--stream-socket" => {
                        if let Some(v) = it.next() {
                            d.stream_socket = v;
                        }
                    }
                    "--smoke-seconds" => {
                        if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                            d.smoke_seconds = v;
                        }
                    }
                    "--audio-device" => {
                        if let Some(v) = it.next() {
                            d.audio_device = v;
                        }
                    }
                    "--run-dir" => {
                        if let Some(v) = it.next() {
                            d.run_dir = Some(PathBuf::from(v));
                        }
                    }
                    "--save-frames" => d.save_frames = true,
                    "--exit-on-done" => d.exit_on_done = true,
                    _ => {}
                }
            }
            if let Err(err) = run_duplex(d) {
                eprintln!("[jarvis-live] duplex error: {err}");
                std::process::exit(2);
            }
        }
        "harness" => {
            let mut h = HarnessArgs::default();
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--task" => h.task = args.next().unwrap_or_default(),
                    "--barge-in" => h.barge_in = args.next().unwrap_or_default(),
                    "--barge-in-delay-secs" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            h.barge_in_delay_secs = v;
                        }
                    }
                    "--voice" => {
                        if let Some(v) = args.next() {
                            h.voice = v;
                        }
                    }
                    "--speech-profile" => {
                        if let Some(v) = args.next() {
                            h.speech_profile = voice_sim::SpeechProfile::parse(&v);
                        }
                    }
                    "--tts-url" => {
                        if let Some(v) = args.next() {
                            h.tts_url = v;
                        }
                    }
                    "--ambient-noise" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            h.ambient_noise = v;
                        }
                    }
                    "--text-only" => h.text_only = true,
                    "--max-turns" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            h.max_turns = v;
                        }
                    }
                    "--timeout-secs" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            h.timeout_secs = v;
                        }
                    }
                    "--config" => h.config_path = args.next().map(PathBuf::from),
                    "--out-dir" => h.out_dir = args.next().map(PathBuf::from),
                    "--min-screen-changes" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            h.min_screen_changes = v;
                        }
                    }
                    "--max-wer" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            h.max_wer = v;
                        }
                    }
                    "--max-wall-ms" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            h.max_wall_ms = v;
                        }
                    }
                    "--verify-act-contains" => {
                        h.verify_act_contains = args.next().unwrap_or_default();
                    }
                    "--verify-window-title" => {
                        h.verify_window_title = args.next().unwrap_or_default();
                    }
                    "--verify-file-exists" => {
                        h.verify_file_exists = args.next().unwrap_or_default();
                    }
                    _ => {}
                }
            }
            match run_harness(h) {
                Ok(true) => {}
                Ok(false) => std::process::exit(1),
                Err(err) => {
                    eprintln!("[jarvis-live] harness error: {err}");
                    std::process::exit(2);
                }
            }
        }
        "eval" => {
            let mut suite = false;
            let mut foreground = false;
            let mut e = EvalArgs {
                task: String::new(),
                live: false,
                background: false,
                scripted: false,
                endpoint: std::env::var("JARVIS_VLM_URL").unwrap_or_else(|_| load_config(None).brain.target()),
                model: std::env::var("JARVIS_VLM_MODEL").unwrap_or_else(|_| load_config(None).brain.model),
                gliner_url: std::env::var("JARVIS_GLINER_URL").unwrap_or_default(),
                max_turns: 8,
                verify_context_contains: String::new(),
                verify_snapshot_contains: String::new(),
            };
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--suite" => suite = true,
                    "--foreground" => foreground = true,
                    "--task" => e.task = args.next().unwrap_or_default(),
                    "--live" => e.live = true,
                    "--background" => e.background = true,
                    "--scripted" => e.scripted = true,
                    "--endpoint" => {
                        if let Some(v) = args.next() {
                            e.endpoint = v;
                        }
                    }
                    "--model" => {
                        if let Some(v) = args.next() {
                            e.model = v;
                        }
                    }
                    "--gliner-url" => e.gliner_url = args.next().unwrap_or_default(),
                    "--max-turns" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            e.max_turns = v;
                        }
                    }
                    "--verify-context-contains" => {
                        e.verify_context_contains = args.next().unwrap_or_default();
                    }
                    "--verify-snapshot-contains" => {
                        e.verify_snapshot_contains = args.next().unwrap_or_default();
                    }
                    _ => {}
                }
            }
            if suite {
                // Default `--suite` to isolated background display (`Xephyr`) so keyboard/mouse
                // tests never touch the user's foreground desktop.
                let use_bg = !foreground;
                match run_suite(use_bg, &e.endpoint, &e.model) {
                    Ok(true) => return,
                    Ok(false) => std::process::exit(1),
                    Err(err) => {
                        eprintln!("[jarvis-live] suite error: {err}");
                        std::process::exit(2);
                    }
                }
            }
            if e.task.is_empty() {
                eprintln!("--task is required");
                std::process::exit(2);
            }
            match run_eval(e) {
                Ok(true) => {}
                Ok(false) => std::process::exit(1),
                Err(err) => {
                    eprintln!("[jarvis-live] eval error: {err}");
                    std::process::exit(2);
                }
            }
        }
        "attach" => {
            std::process::exit(attach::cli(args.collect()));
        }
        "mic-stream" => {
            // Internal: raw 16 kHz mono s16le microphone stream for the voice pipeline (Windows/macOS).
            #[cfg(not(target_os = "linux"))]
            {
                let (mut device, mut list) = (String::new(), false);
                while let Some(a) = args.next() {
                    match a.as_str() {
                        "--device" => device = args.next().unwrap_or_default(),
                        "--list" => list = true,
                        _ => {}
                    }
                }
                if list {
                    for d in mic::list_devices() {
                        println!("{d}");
                    }
                } else if let Err(e) = mic::stream_to_stdout(&device) {
                    eprintln!("[mic-stream] {e}");
                    std::process::exit(2);
                }
            }
            #[cfg(target_os = "linux")]
            {
                eprintln!("mic-stream is not used on Linux; voice capture uses parecord/arecord/pw-record");
                std::process::exit(2);
            }
        }
        "listen" => {
            let mut vad_rms: u32 = 120;
            let mut vad_silence_ms: u64 = 800;
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--vad-rms" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            vad_rms = v;
                        }
                    }
                    "--vad-silence-ms" => {
                        if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                            vad_silence_ms = v;
                        }
                    }
                    _ => {}
                }
            }
            match run_listen_once(vad_rms, vad_silence_ms, &load_config(None).stt) {
                Ok(text) => println!("{text}"),
                Err(err) => {
                    eprintln!("[jarvis-live] listen error: {err}");
                    std::process::exit(2);
                }
            }
        }
        "hud" => {
            let label = args.next().unwrap_or_else(|| "Jarvis Live".into());
            let stop = Arc::new(AtomicBool::new(false));
            let st = Arc::new(Mutex::new(HudState {
                label,
                state: "LIVE".into(),
                reticle: None,
            }));
            spawn_hud(st, stop);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
        "runs" => {
            let sub_cmd = args.next().unwrap_or_else(|| "list".into());
            match sub_cmd.as_str() {
                "list" => {
                    let mut limit: usize = 20;
                    while let Some(a) = args.next() {
                        if a == "--limit"
                            && let Some(v) = args.next().and_then(|s| s.parse().ok())
                        {
                            limit = v;
                        }
                    }
                    let items = runs_store::list_runs(std::path::Path::new("runs"), limit);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({ "runs": items }))
                            .unwrap_or_default()
                    );
                }
                "show" | "inspect" => {
                    let Some(id) = args.next() else {
                        eprintln!("usage: jarvis-live runs show <run_id>");
                        std::process::exit(2);
                    };
                    match runs_store::inspect_run(std::path::Path::new("runs"), &id) {
                        Some(detail) => {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&detail).unwrap_or_default()
                            );
                        }
                        None => {
                            eprintln!("[jarvis-live] finalized run not found: {id}");
                            std::process::exit(1);
                        }
                    }
                }
                other => {
                    eprintln!("unknown runs subcommand '{other}' (expected 'list' or 'show <id>')");
                    std::process::exit(2);
                }
            }
        }
        "flamegraph" => {
            let Some(dir) = args.next() else {
                eprintln!("usage: jarvis-live flamegraph <run_dir>");
                std::process::exit(2);
            };
            match flamegraph::generate_from_dir(std::path::Path::new(&dir)) {
                Ok((html, perf)) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "flamegraph_html": html.display().to_string(),
                            "trace_perfetto_json": perf.display().to_string()
                        })
                    );
                }
                Err(err) => {
                    eprintln!("[jarvis-live] flamegraph error: {err}");
                    std::process::exit(2);
                }
            }
        }
        "-h" | "--help" => print_help(),
        other => {
            eprintln!("unknown subcommand '{other}'");
            print_help();
            std::process::exit(2);
        }
    }
}
