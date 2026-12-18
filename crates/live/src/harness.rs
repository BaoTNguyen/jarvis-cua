//! Rigorous, anti-reward-hacking Silent-Voice + Isolated-Xephyr Harness & Failure Diagnostician.
//!
//! Unlike 1-turn static-image smoke tests, `run_harness` exercises the **exact** live pipeline:
//!   1. Creates a 100% silent PulseAudio/PipeWire `module-null-sink` (inaudible to the user).
//!   2. Launches `jarvis-live duplex --background --audio-device <sink>.monitor --save-frames --exit-on-done`.
//!   3. Feeds subtle ambient room noise during the 1.0s acoustic calibration window, then speaks
//!      the task (and optional timed mid-task barge-in) via `ffmpeg` `flite` TTS into the silent sink.
//!   4. Audits `voice_events.jsonl`, `attempt_1.jsonl`, `spans.jsonl`, and external ground-truth
//!      assertions (zero silent passes, zero `done`-only reward hacking).
//!   5. Emits a complete proof bundle: `diagnosis.json`, `flamegraph.png`, `flamegraph.svg`,
//!      `flamegraph.html`, `trace_perfetto.json`, `contact_sheet.png`, and `task_replay.mp4`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::eval::slugify;
use crate::flamegraph::{generate_from_dir, render_visual_proof};
use crate::voice_sim::{
    SilentAudioBus, SpeechProfile, synthesize_realistic_speech_wav, word_error_rate,
};

#[derive(Debug, Clone)]
pub struct HarnessArgs {
    pub task: String,
    pub barge_in: String,
    pub barge_in_delay_secs: f64,
    pub voice: String,
    pub speech_profile: SpeechProfile,
    pub tts_url: String,
    pub ambient_noise: f64,
    pub text_only: bool,
    pub max_turns: usize,
    pub timeout_secs: f64,
    pub config_path: Option<PathBuf>,
    pub out_dir: Option<PathBuf>,
    // Strict anti-reward-hacking verifiers:
    pub min_screen_changes: usize,
    pub max_wer: f64,
    pub max_wall_ms: f64,
    pub verify_act_contains: String,
    pub verify_file_exists: String,
    /// Case-insensitive terms (joined by `&&`) that must all appear in one window line of the final screen.
    pub verify_window_title: String,
}

impl Default for HarnessArgs {
    fn default() -> Self {
        Self {
            task: String::new(),
            barge_in: String::new(),
            barge_in_delay_secs: 6.0,
            voice: "slt".into(),
            speech_profile: SpeechProfile::Natural,
            tts_url: std::env::var("JARVIS_TTS_URL").unwrap_or_default(),
            ambient_noise: 0.003,
            text_only: false,
            max_turns: 8,
            timeout_secs: 45.0,
            config_path: None,
            out_dir: None,
            min_screen_changes: 1,
            max_wer: 0.45,
            max_wall_ms: 0.0,
            verify_act_contains: String::new(),
            verify_file_exists: String::new(),
            verify_window_title: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FailureDiagnostic {
    pub code: &'static str,
    pub severity: &'static str,
    pub summary: String,
    pub code_hint: &'static str,
}

/// Runs a full end-to-end Silent-Voice + Background-Xephyr duplex test and writes `diagnosis.json`
/// plus visual proof artifacts (`flamegraph.png`, `contact_sheet.png`, `task_replay.mp4`).
pub fn run_harness(args: HarnessArgs) -> Result<bool, String> {
    if args.task.trim().is_empty() {
        return Err("--task is required for `jarvis-live harness`".into());
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let run_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("runs").join(format!("{ts}_harness_{}", slugify(&args.task))));
    fs::create_dir_all(&run_dir)
        .map_err(|e| format!("failed to create {}: {e}", run_dir.display()))?;

    let self_exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate jarvis-live binary: {e}"))?;

    let mut bus: Option<SilentAudioBus> = None;
    let mut ambient_child: Option<std::process::Child> = None;
    let mut wav_main: Option<PathBuf> = None;
    let mut wav_barge: Option<PathBuf> = None;
    let mut spoken_script = args.task.clone();
    let mut tts_backend = String::from("none");

    if !args.text_only {
        let created = SilentAudioBus::create()?;
        let main_path = run_dir.join("spoken_task.wav");
        let utt = synthesize_realistic_speech_wav(
            &args.task,
            &main_path,
            &args.voice,
            args.speech_profile,
            &args.tts_url,
            0.35,
            1.15,
        )?;
        spoken_script = utt.spoken_script.clone();
        tts_backend = utt.backend_used.clone();
        eprintln!(
            "[harness/voice] synthesized silent utterance ({:.1}s, profile={}, backend={}, pauses={}) script={:?} -> {}",
            utt.duration.as_secs_f64(),
            utt.profile.as_str(),
            utt.backend_used,
            utt.pause_count,
            utt.spoken_script,
            utt.wav_path.display()
        );
        wav_main = Some(utt.wav_path);

        if !args.barge_in.trim().is_empty() {
            let barge_path = run_dir.join("spoken_barge_in.wav");
            let butt = synthesize_realistic_speech_wav(
                &args.barge_in,
                &barge_path,
                &args.voice,
                args.speech_profile,
                &args.tts_url,
                0.25,
                1.1,
            )?;
            eprintln!(
                "[harness/voice] synthesized silent barge-in ({:.1}s, profile={}) -> {}",
                butt.duration.as_secs_f64(),
                butt.profile.as_str(),
                butt.wav_path.display()
            );
            wav_barge = Some(butt.wav_path);
        }

        let with_click_spikes = args.speech_profile == SpeechProfile::NoisyRoom;
        let eff_noise = if with_click_spikes {
            args.ambient_noise.max(0.012)
        } else {
            args.ambient_noise
        };
        if eff_noise > 0.0 || with_click_spikes {
            ambient_child =
                created.spawn_ambient_floor(args.timeout_secs + 5.0, eff_noise, with_click_spikes);
        }
        bus = Some(created);
    }

    // The harness owns the display so the final-screen ground truth is read here, in guarded code,
    // straight from the X server, never from what the agent's own process reports.
    #[cfg(target_os = "linux")]
    let truth_display = truth::HarnessDisplay::start()?;

    let mut cmd = Command::new(&self_exe);
    #[cfg(target_os = "linux")]
    cmd.env("JARVIS_BG_XDISPLAY", &truth_display.name);
    cmd.args([
        "duplex",
        "--background",
        "--save-frames",
        "--exit-on-done",
        "--run-dir",
        &run_dir.to_string_lossy(),
        "--max-turns",
        &args.max_turns.to_string(),
        "--smoke-seconds",
        &format!("{:.1}", args.timeout_secs),
    ]);
    if let Some(ref cfg_p) = args.config_path {
        cmd.args(["--config", &cfg_p.to_string_lossy()]);
    }
    if args.text_only {
        cmd.args(["--stdin", "--task", &args.task]);
    } else if let Some(ref b) = bus {
        cmd.args(["--audio-device", &b.monitor_source()]);
    }

    let stderr_log = run_dir.join("duplex_stderr.log");
    let stderr_file = fs::File::create(&stderr_log)
        .map_err(|e| format!("failed to create {}: {e}", stderr_log.display()))?;

    let t_start = Instant::now();
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .map_err(|e| format!("failed to spawn jarvis-live duplex: {e}"))?;

    // Wait for Xephyr + jarvis-mcp + 1.0s acoustic calibration to settle, then speak silently!
    if !args.text_only
        && let Some(ref b) = bus
        && let Some(ref wav) = wav_main
    {
        thread::sleep(Duration::from_millis(2400));
        eprintln!(
            "[harness/voice] injecting silent speech into {} (inaudible to user)...",
            b.sink_name
        );
        if let Err(e) = b.play_wav_blocking(wav) {
            eprintln!("[harness/voice] paplay warning: {e}");
        }
        if let Some(ref bwav) = wav_barge {
            let delay_ms = (args.barge_in_delay_secs.max(0.5) * 1000.0) as u64;
            thread::sleep(Duration::from_millis(delay_ms));
            if child.try_wait().ok().flatten().is_none() {
                eprintln!("[harness/voice] injecting silent mid-task barge-in...");
                let _ = b.play_wav_blocking(bwav);
            }
        }
    }

    let exit_status = child
        .wait()
        .map_err(|e| format!("failed waiting for duplex child: {e}"))?;
    let wall_ms = t_start.elapsed().as_secs_f64() * 1000.0;

    #[cfg(target_os = "linux")]
    {
        let titles = truth::window_titles(&truth_display.name);
        let _ = fs::write(
            run_dir.join("ground_truth.json"),
            serde_json::to_string_pretty(&json!({
                "display": truth_display.name,
                "final_window_titles": titles,
            }))
            .unwrap_or_default(),
        );
        drop(truth_display);
    }

    if let Some(mut amb) = ambient_child {
        let _ = amb.kill();
        let _ = amb.wait();
    }
    drop(bus);

    // Render flamegraph (HTML + SVG + PNG) and visual proof (MP4 + Contact Sheet PNG)
    let fg_artifacts = generate_from_dir(&run_dir).ok();
    let (video_path, contact_sheet_path) = render_visual_proof(&run_dir);
    let fg_png = run_dir.join("flamegraph.png");
    let fg_svg = run_dir.join("flamegraph.svg");

    let diagnosis = analyze_run_dir(
        &run_dir,
        &args,
        &spoken_script,
        &tts_backend,
        wall_ms,
        exit_status.success(),
        fg_artifacts.as_ref().map(|(h, _)| h.as_path()),
        fg_png.exists().then_some(fg_png.as_path()),
        fg_svg.exists().then_some(fg_svg.as_path()),
        video_path.as_deref(),
        contact_sheet_path.as_deref(),
    );

    let diag_path = run_dir.join("diagnosis.json");
    let diag_pretty = serde_json::to_string_pretty(&diagnosis).unwrap_or_default();
    fs::write(&diag_path, &diag_pretty)
        .map_err(|e| format!("failed to write {}: {e}", diag_path.display()))?;

    println!("{diag_pretty}");
    Ok(diagnosis["passed"].as_bool().unwrap_or(false))
}

/// Strictly audits a completed harness run directory without allowing reward hacking.
#[allow(clippy::too_many_arguments)]
pub fn analyze_run_dir(
    run_dir: &Path,
    args: &HarnessArgs,
    spoken_script: &str,
    tts_backend: &str,
    wall_ms: f64,
    process_ok: bool,
    fg_html: Option<&Path>,
    fg_png: Option<&Path>,
    fg_svg: Option<&Path>,
    video_path: Option<&Path>,
    contact_sheet_path: Option<&Path>,
) -> Value {
    let mut failures: Vec<FailureDiagnostic> = Vec::new();

    if !process_ok {
        failures.push(FailureDiagnostic {
            code: "DUPLEX_NONZERO_EXIT",
            severity: "critical",
            summary: "jarvis-live duplex exited with a non-zero status code".into(),
            code_hint: "crates/live/src/duplex.rs",
        });
    }

    // 1. Audit Voice / VAD / STT pipeline (only in silent-voice mode)
    let mut voice_starts = 0usize;
    let mut voice_no_speech = 0usize;
    let mut transcripts: Vec<String> = Vec::new();
    let mut stt_latencies: Vec<f64> = Vec::new();

    if let Ok(raw) = fs::read_to_string(run_dir.join("voice_events.jsonl")) {
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                match v["event"].as_str().unwrap_or("") {
                    "voice_start" => voice_starts += 1,
                    "no_speech" => voice_no_speech += 1,
                    "transcript" => {
                        if let Some(t) = v["text"].as_str() {
                            transcripts.push(t.to_string());
                        }
                        if let Some(ms) = v["stt_ms"].as_f64() {
                            stt_latencies.push(ms);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let (wer_vs_spoken, wer_vs_clean): (Option<f64>, Option<f64>) = if !args.text_only {
        if voice_starts == 0 {
            failures.push(FailureDiagnostic {
                code: "VAD_NOT_TRIGGERED",
                severity: "critical",
                summary: "Silent voice was played into the virtual sink, but VAD never fired VoiceStart (check audio device routing or VAD threshold)".into(),
                code_hint: "crates/live/src/duplex.rs (compute_acoustic_thresholds / ONSET_CHUNKS)",
            });
            (None, None)
        } else if transcripts.is_empty() {
            failures.push(FailureDiagnostic {
                code: "STT_EMPTY_OR_CRASHED",
                severity: "critical",
                summary: format!(
                    "VAD detected {voice_starts} utterance(s), but STT returned 0 transcripts ({voice_no_speech} no_speech). Check the [stt] endpoint is up (`jarvis-live doctor`)."
                ),
                code_hint: "crates/live/src/duplex.rs (transcribe_audio) / local STT daemon",
            });
            (None, None)
        } else {
            // Join transcripts when a mid-sentence stutter pause split the utterance into chunks
            let joined = if args.barge_in.is_empty() {
                transcripts.join(" ")
            } else {
                transcripts[0].clone()
            };
            let w_spoken = word_error_rate(spoken_script, &joined);
            let w_clean = word_error_rate(&args.task, &joined);
            // Grade against whichever is lower between spoken_script and clean task (so STT
            // stripping "um/uh" fillers naturally isn't penalized as an error!).
            let eff_wer = w_spoken.min(w_clean);
            if eff_wer > args.max_wer {
                failures.push(FailureDiagnostic {
                    code: "STT_HIGH_WER",
                    severity: "high",
                    summary: format!(
                        "STT Word Error Rate {:.2} exceeded max {:.2}: spoken={:?}, heard={:?}",
                        eff_wer, args.max_wer, spoken_script, joined
                    ),
                    code_hint: "crates/live/src/duplex.rs (HighPass120Hz / suppress_ambient_pcm / pre_roll)",
                });
            }
            (
                Some((w_spoken * 1000.0).round() / 1000.0),
                Some((w_clean * 1000.0).round() / 1000.0),
            )
        }
    } else {
        (None, None)
    };

    // 2. Audit Turn-by-Turn Execution Trace (`attempt_1.jsonl`)
    let mut turns = 0usize;
    let mut actions_executed = 0usize;
    let mut screen_changes = 0usize;
    let mut loop_detected_count = 0usize;
    let mut focus_lock_count = 0usize;
    let mut act_error_count = 0usize;
    let mut done_claimed = false;
    let mut all_act_text = String::new();

    if let Ok(raw) = fs::read_to_string(run_dir.join("attempt_1.jsonl")) {
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            turns += 1;
            if let Some(cmds) = v["commands"].as_array()
                && !cmds.is_empty()
            {
                actions_executed += cmds.len();
            }
            if v["done"].as_str().is_some_and(|s| !s.trim().is_empty())
                || v["tool"].as_str() == Some("done")
            {
                done_claimed = true;
            }
            let act_res = v["act_result"].as_str().unwrap_or("");
            if !act_res.is_empty() {
                all_act_text.push_str(act_res);
                all_act_text.push('\n');
            }
            if act_res.contains("SCREEN_CHANGED: true") {
                screen_changes += 1;
            }
            if act_res.contains("LOOP_DETECTED:") {
                loop_detected_count += 1;
            }
            if act_res.contains("FOCUS_LOCK:") {
                focus_lock_count += 1;
            }
            if act_res.contains("DENIED:")
                || act_res.contains("FAILED")
                || act_res.contains("act error")
                || act_res.contains("STALE_OBSERVATION:")
            {
                act_error_count += 1;
            }
        }
    }

    // Also check if an L0 reflex handled the task directly without needing VLM turns
    let stderr_txt = fs::read_to_string(run_dir.join("duplex_stderr.log")).unwrap_or_default();
    let l0_fast_path_fired = stderr_txt.contains("[duplex/l0] fast-path");

    if turns == 0 && !l0_fast_path_fired {
        failures.push(FailureDiagnostic {
            code: "NO_TURNS_EXECUTED",
            severity: "critical",
            summary: "Zero VLM turns and zero L0 reflex actions executed during the run".into(),
            code_hint: "crates/live/src/duplex.rs (Coordinator state machine / audio intake)",
        });
    }

    if !l0_fast_path_fired && screen_changes < args.min_screen_changes {
        failures.push(FailureDiagnostic {
            code: "INSUFFICIENT_SCREEN_CHANGES",
            severity: "high",
            summary: format!(
                "Only {screen_changes} verified SCREEN_CHANGED transitions (required >= {}). Prevents reward hacking via no-op 'done' claims.",
                args.min_screen_changes
            ),
            code_hint: "crates/live/src/duplex.rs / crates/mcp/src/main.rs (desktop_act)",
        });
    }

    if loop_detected_count > 0 {
        failures.push(FailureDiagnostic {
            code: "LOOP_DETECTED",
            severity: "high",
            summary: format!("Agent hit LOOP_DETECTED {loop_detected_count} time(s) during execution"),
            code_hint: "crates/live/src/duplex.rs / crates/live/src/llm.rs (prompt & auto-zoom)",
        });
    }

    if act_error_count > 0 {
        failures.push(FailureDiagnostic {
            code: "ACT_ERRORS",
            severity: "medium",
            summary: format!("Encountered {act_error_count} desktop_act error/denial turn(s)"),
            code_hint: "crates/live/src/duplex.rs (sanitize_commands / focus-lock)",
        });
    }

    if !args.verify_act_contains.is_empty()
        && !all_act_text
            .to_ascii_lowercase()
            .contains(&args.verify_act_contains.to_ascii_lowercase())
        && !stderr_txt
            .to_ascii_lowercase()
            .contains(&args.verify_act_contains.to_ascii_lowercase())
    {
        failures.push(FailureDiagnostic {
            code: "GROUND_TRUTH_ASSERTION_FAILED",
            severity: "critical",
            summary: format!(
                "Expected execution output to contain {:?}, but it was not found",
                args.verify_act_contains
            ),
            code_hint: "crates/live/src/duplex.rs / crates/live/src/llm.rs",
        });
    }

    if !args.verify_file_exists.is_empty() && !Path::new(&args.verify_file_exists).exists() {
        failures.push(FailureDiagnostic {
            code: "GROUND_TRUTH_FILE_MISSING",
            severity: "critical",
            summary: format!(
                "Expected output file {:?} to exist after task completion, but it is missing",
                args.verify_file_exists
            ),
            code_hint: "crates/live/src/duplex.rs",
        });
    }

    if !args.verify_window_title.is_empty() {
        let titles: Vec<String> = fs::read_to_string(run_dir.join("ground_truth.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v["final_window_titles"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect();
        let terms: Vec<String> = args
            .verify_window_title
            .split("&&")
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let found = titles.iter().any(|title| {
            let l = title.to_ascii_lowercase();
            terms.iter().all(|t| l.contains(t))
        });
        if !found {
            let shown = titles.join(" | ");
            failures.push(FailureDiagnostic {
                code: "GROUND_TRUTH_WINDOW_MISSING",
                severity: "critical",
                summary: format!(
                    "No window title on the final screen contains {:?}. Final windows: {}",
                    args.verify_window_title,
                    if shown.is_empty() { "<none>".into() } else { shown }
                ),
                code_hint: "crates/live/src/duplex.rs / crates/live/src/llm.rs (task never reached its end state)",
            });
        }
    }

    if args.max_wall_ms > 0.0 && wall_ms > args.max_wall_ms {
        failures.push(FailureDiagnostic {
            code: "LATENCY_BUDGET_EXCEEDED",
            severity: "medium",
            summary: format!(
                "Total wall time {:.0}ms exceeded latency budget {:.0}ms",
                wall_ms, args.max_wall_ms
            ),
            code_hint: "Inspect flamegraph.png / spans.jsonl for the slowest stage",
        });
    }

    // 3. Extract top latency bottlenecks from `spans.jsonl`
    let mut bottlenecks: Vec<Value> = Vec::new();
    if let Ok(raw) = fs::read_to_string(run_dir.join("spans.jsonl")) {
        let mut parsed: Vec<Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect();
        parsed.sort_by(|a, b| {
            let da = a["duration_ms"].as_f64().unwrap_or(0.0);
            let db = b["duration_ms"].as_f64().unwrap_or(0.0);
            db.partial_cmp(&da).unwrap_or(std::cmp::Ordering::Equal)
        });
        for s in parsed.into_iter().take(5) {
            bottlenecks.push(json!({
                "lane": s["lane"],
                "process": s["process"],
                "name": s["name"],
                "duration_ms": s["duration_ms"],
                "ok": s["ok"],
            }));
        }
    }

    let passed = failures.is_empty();
    let failure_json: Vec<Value> = failures
        .iter()
        .map(|f| {
            json!({
                "code": f.code,
                "severity": f.severity,
                "summary": f.summary,
                "code_hint": f.code_hint,
            })
        })
        .collect();

    json!({
        "passed": passed,
        "modality": if args.text_only { "stdin_background_xephyr" } else { "silent_voice_background_xephyr" },
        "task": args.task,
        "run_dir": run_dir.display().to_string(),
        "wall_ms": (wall_ms * 10.0).round() / 10.0,
        "voice": {
            "speech_profile": args.speech_profile.as_str(),
            "tts_backend": tts_backend,
            "spoken_script": spoken_script,
            "vad_triggers": voice_starts,
            "no_speech_events": voice_no_speech,
            "transcripts": transcripts,
            "stt_latencies_ms": stt_latencies,
            "wer_vs_spoken": wer_vs_spoken,
            "wer_vs_clean_task": wer_vs_clean,
        },
        "execution": {
            "turns": turns,
            "actions_executed": actions_executed,
            "screen_changes": screen_changes,
            "l0_fast_path_fired": l0_fast_path_fired,
            "done_claimed": done_claimed,
            "loop_detected_count": loop_detected_count,
            "focus_lock_count": focus_lock_count,
            "act_error_count": act_error_count,
        },
        "failures": failure_json,
        "top_bottlenecks": bottlenecks,
        "proof_artifacts": {
            "flamegraph_png": fg_png.map(|p| p.display().to_string()),
            "flamegraph_svg": fg_svg.map(|p| p.display().to_string()),
            "flamegraph_html": fg_html.map(|p| p.display().to_string()),
            "contact_sheet_png": contact_sheet_path.map(|p| p.display().to_string()),
            "task_replay_mp4": video_path.map(|p| p.display().to_string()),
            "stderr_log": run_dir.join("duplex_stderr.log").display().to_string(),
        }
    })
}

/// Harness-owned virtual display and its ground-truth reader. Lives in this guarded file on purpose:
/// a fixer can't change how the final screen is observed.
#[cfg(target_os = "linux")]
mod truth {
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, MapState};

    pub struct HarnessDisplay {
        pub name: String,
        child: Child,
    }

    impl HarnessDisplay {
        pub fn start() -> Result<Self, String> {
            // :121.. stays clear of jarvis-mcp's own :99..:120 range.
            let n = (121..=160)
                .find(|n| jarvis_core::background::x_display_is_free(*n))
                .ok_or("no free X display in :121..:160")?;
            let name = format!(":{n}");
            let has = |b: &str| Command::new("which").arg(b).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
            // Xvfb is invisible; Xephyr shows a window you can watch.
            let mut cmd = if has("Xvfb") {
                let mut c = Command::new("Xvfb");
                c.args([name.as_str(), "-screen", "0", "1600x900x24", "-ac", "-nolisten", "tcp"]);
                c
            } else if has("Xephyr") {
                let mut c = Command::new("Xephyr");
                c.args([name.as_str(), "-screen", "1600x900", "-ac", "-noreset", "-title", &format!("Jarvis Harness ({name})")]);
                c
            } else {
                return Err("harness needs Xvfb or Xephyr (sudo apt install xvfb)".into());
            };
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to start harness display {name}: {e}"))?;
            let me = Self { name, child };
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if x11rb::connect(Some(&me.name)).is_ok() {
                    return Ok(me);
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(format!("harness display {} never accepted connections", me.name))
        }
    }

    impl Drop for HarnessDisplay {
        fn drop(&mut self) {
            stop_apps_on_display(&self.name);
            jarvis_core::background::stop_x_server(&mut self.child);
        }
    }

    /// Titles of every mapped top-level window, read directly from the X server.
    pub fn window_titles(display: &str) -> Vec<String> {
        let Ok((conn, screen)) = x11rb::connect(Some(display)) else {
            return Vec::new();
        };
        let root = conn.setup().roots[screen].root;
        let atom = |n: &[u8]| conn.intern_atom(false, n).ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
        let (Some(net_wm_name), Some(utf8)) = (atom(b"_NET_WM_NAME"), atom(b"UTF8_STRING")) else {
            return Vec::new();
        };
        let Some(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) else {
            return Vec::new();
        };
        let prop = |w: u32, a: u32, t: u32| {
            conn.get_property(false, w, a, t, 0, 1024)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.value).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        tree.children
            .into_iter()
            .filter(|&w| {
                conn.get_window_attributes(w)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|a| a.map_state == MapState::VIEWABLE)
            })
            .filter_map(|w| prop(w, net_wm_name, utf8).or_else(|| prop(w, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())))
            .collect()
    }

    /// Apps launched on the display are detached from us; stop every process of ours aimed at it.
    fn stop_apps_on_display(display: &str) {
        let needle = format!("DISPLAY={display}\0");
        let me = std::process::id();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return;
        };
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if pid != me
                && std::fs::read(e.path().join("environ"))
                    .is_ok_and(|env| env.windows(needle.len()).any(|w| w == needle.as_bytes()))
            {
                let _ = Command::new("kill").arg(pid.to_string()).stderr(Stdio::null()).status();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzer_catches_stt_failure_and_reward_hacking_done_claim() {
        let tmp = std::env::temp_dir().join(format!("jarvis-harness-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Simulate VAD firing, STT returning empty, and VLM claiming done with 0 screen changes!
        fs::write(
            tmp.join("voice_events.jsonl"),
            "{\"event\":\"voice_start\",\"at_ms\":2500,\"rms\":800}\n{\"event\":\"no_speech\",\"at_ms\":3100}\n",
        )
        .unwrap();
        fs::write(
            tmp.join("attempt_1.jsonl"),
            "{\"turn\":1,\"commands\":[],\"tool\":\"done\",\"done\":\"All done!\",\"act_result\":\"\"}\n",
        )
        .unwrap();

        let args = HarnessArgs {
            task: "Open Wikipedia and search Rust".into(),
            min_screen_changes: 1,
            ..Default::default()
        };
        let diag = analyze_run_dir(
            &tmp,
            &args,
            "Open Wikipedia and search Rust",
            "ffmpeg-flite(slt)",
            4200.0,
            true,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(diag["passed"], false);
        let codes: Vec<&str> = diag["failures"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["code"].as_str())
            .collect();
        assert!(codes.contains(&"STT_EMPTY_OR_CRASHED"));
        assert!(codes.contains(&"INSUFFICIENT_SCREEN_CHANGES"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn window_title_ground_truth_rejects_sent_only_runs() {
        let tmp = std::env::temp_dir().join(format!("jarvis-harness-title-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // The real failure from runs/: input was SENT and the screen "changed", but no browser ever opened.
        fs::write(
            tmp.join("attempt_1.jsonl"),
            "{\"turn\":1,\"tool\":\"act\",\"act_result\":\"SENT: open wikipedia\\nSCREEN_CHANGED: true\"}\n",
        )
        .unwrap();
        let args = HarnessArgs {
            task: "Open Wikipedia".into(),
            text_only: true,
            verify_act_contains: "SENT:".into(),
            verify_window_title: "rust && wikipedia".into(),
            ..Default::default()
        };
        let codes = |dir: &Path| -> Vec<String> {
            analyze_run_dir(dir, &args, "", "none", 1000.0, true, None, None, None, None, None)["failures"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|f| f["code"].as_str().map(str::to_string))
                .collect()
        };
        // Terms split across different windows must not count as a match.
        fs::write(tmp.join("ground_truth.json"), r#"{"final_window_titles":["rust","Wikipedia"]}"#).unwrap();
        assert_eq!(codes(&tmp), vec!["GROUND_TRUTH_WINDOW_MISSING"]);

        // What the agent's own process claims is ignored; only the harness-read titles count.
        fs::write(
            tmp.join("duplex_result.json"),
            r#"{"final_desktop_context":"- [D1 · firefox] \"Rust - Wikipedia\""}"#,
        )
        .unwrap();
        assert_eq!(codes(&tmp), vec!["GROUND_TRUTH_WINDOW_MISSING"]);

        fs::write(
            tmp.join("ground_truth.json"),
            r#"{"final_window_titles":["Rust (programming language) - Wikipedia — Mozilla Firefox"]}"#,
        )
        .unwrap();
        assert!(codes(&tmp).is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }
}
