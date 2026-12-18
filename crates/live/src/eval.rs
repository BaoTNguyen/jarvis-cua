//! Pure-Rust deterministic eval & trace harness replacing `scripts/task_loop.py`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::json;

use crate::config::{SlotConfig, load_config};
use crate::flamegraph::{SpanRecorder, parse_timing_field, render_visual_proof};
fn brain_key() -> Option<String> {
    load_config(None).brain.key()
}

use crate::llm::{ask_vlm, decide_with_gliner, query_gliner, route_midtask_with_gliner};
use crate::mcp_client::McpClient;

pub struct EvalArgs {
    pub task: String,
    pub live: bool,
    pub background: bool,
    pub scripted: bool,
    pub endpoint: String,
    pub model: String,
    pub gliner_url: String,
    pub max_turns: usize,
    pub verify_context_contains: String,
    pub verify_snapshot_contains: String,
}

pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in s.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 42 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "task".into()
    } else {
        trimmed
    }
}

pub fn run_eval(args: EvalArgs) -> Result<bool, String> {
    let mut mcp_args = Vec::new();
    if args.live {
        mcp_args.push("--live".into());
    }
    if args.background {
        mcp_args.push("--background".into());
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let run_dir = PathBuf::from("runs").join(format!("{ts}_{}", slugify(&args.task)));
    let frames_dir = run_dir.join("frames");
    fs::create_dir_all(&frames_dir)
        .map_err(|e| format!("failed to create {}: {e}", frames_dir.display()))?;
    let trace_path = run_dir.join("attempt_1.jsonl");
    let summary_path = run_dir.join("attempt_1_summary.json");
    let mut span_rec = SpanRecorder::new(format!("eval: {}", args.task), run_dir.clone());

    let mcp = McpClient::spawn(&mcp_args)?;
    mcp.call("initialize", json!({}))?;

    let mut entries = Vec::new();
    let mut history: Vec<String> = Vec::new();
    let mut done_claimed = false;
    let mut done_summary: Option<String> = None;
    let mut actions_taken = 0usize;
    let mut screen_changes = 0usize;
    let mut loop_detected_count = 0usize;
    let gliner_hint = query_gliner(&SlotConfig { url: args.gliner_url.clone(), ..load_config(None).system1 }, &args.task);

    for turn in 1..=args.max_turns.max(1) {
        let s_obs = span_rec.now_ms();
        let t_obs = Instant::now();
        let look = mcp.tool("desktop_look", json!({}))?;
        let obs_ms = t_obs.elapsed().as_secs_f64() * 1000.0;
        let header = look["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        span_rec.record(
            "Eyes (jarvis-mcp)",
            "jarvis-mcp",
            format!("turn {turn} desktop_look"),
            s_obs,
            obs_ms,
            header.clone(),
            true,
        );
        let jpeg_b64 = look["result"]["content"][1]["data"].as_str().unwrap_or("");
        if let Ok(jpg_bytes) = base64::engine::general_purpose::STANDARD.decode(jpeg_b64) {
            let _ = fs::write(frames_dir.join(format!("turn_{turn:03}.jpg")), jpg_bytes);
        }

        let s_inf = span_rec.now_ms();
        let (cmds, done, inf_ms): (Vec<String>, Option<String>, f64) = if args.scripted {
            if turn == 1 {
                (vec!["scroll 640 360 0 -360".into()], None, 0.0)
            } else {
                (Vec::new(), Some("scripted smoke turn complete".into()), 0.0)
            }
        } else {
            let ctx_text = mcp
                .tool("desktop_context", json!({}))
                .ok()
                .and_then(|c| c["result"]["content"][0]["text"].as_str().map(str::to_string))
                .unwrap_or_default();
            let vlm = ask_vlm(
                &args.endpoint,
                &args.model,
                &args.task,
                jpeg_b64,
                &ctx_text,
                &history,
                gliner_hint.as_ref(), brain_key().as_deref())?;
            span_rec.record(
                "Brain (VLM)",
                "brain-http",
                format!("turn {turn} brain ({})", vlm.tool),
                s_inf,
                vlm.inference_ms,
                vlm.observation.chars().take(100).collect::<String>(),
                true,
            );
            (vlm.commands, vlm.done, vlm.inference_ms)
        };

        let mut act_ms = 0.0;
        let mut act_text = String::new();
        let mut screen_changed = false;
        if !cmds.is_empty() {
            actions_taken += cmds.len();
            let s_act = span_rec.now_ms();
            let t_act = Instant::now();
            let act = mcp.tool("desktop_act", json!({ "commands": cmds }))?;
            act_ms = t_act.elapsed().as_secs_f64() * 1000.0;
            act_text = act["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_string();
            screen_changed = act_text.contains("SCREEN_CHANGED: true");
            if screen_changed {
                screen_changes += 1;
            }
            if act_text.contains("LOOP_DETECTED:") {
                loop_detected_count += 1;
            }
            span_rec.record(
                "Hands (X11 / AT-SPI2)",
                "jarvis-mcp",
                format!("turn {turn} desktop_act"),
                s_act,
                act_ms,
                format!("{cmds:?}"),
                !act["result"]["isError"].as_bool().unwrap_or(false),
            );
            let first = act_text.lines().next().unwrap_or("");
            history.push(format!("turn {turn}: {cmds:?} -> {first}"));
        }

        let rec = json!({
            "turn": turn,
            "commands": cmds,
            "observation_ms": (obs_ms * 100.0).round() / 100.0,
            "inference_ms": (inf_ms * 100.0).round() / 100.0,
            "act_ms": (act_ms * 100.0).round() / 100.0,
            "screen_changed": screen_changed,
            "act_result": act_text,
            "header": header,
        });
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&trace_path)
            .map_err(|e| format!("trace write error: {e}"))?;
        let _ = writeln!(f, "{rec}");
        entries.push(rec);

        if let Some(s) = done {
            done_claimed = true;
            done_summary = Some(s);
            break;
        }
    }

    let (verified, verification_mode) = if !args.verify_context_contains.is_empty() {
        let ctx = mcp.tool("desktop_context", json!({}))?;
        let ok = ctx["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains(&args.verify_context_contains.to_ascii_lowercase());
        (ok && loop_detected_count == 0, "ground_truth_context")
    } else if !args.verify_snapshot_contains.is_empty() {
        let snap = mcp.tool(
            "desktop_snapshot",
            json!({ "filter": args.verify_snapshot_contains }),
        )?;
        let ok = snap["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains(&args.verify_snapshot_contains.to_ascii_lowercase());
        (ok && loop_detected_count == 0, "ground_truth_snapshot")
    } else {
        // Anti-reward-hacking guard: a bare `done` claim with zero executed actions or zero
        // observed screen changes (in live/bg mode) is rejected instead of silently passing.
        let non_trivial = if args.scripted {
            actions_taken > 0
        } else {
            actions_taken > 0 && (!args.live && !args.background || screen_changes > 0)
        };
        (
            done_claimed && non_trivial && loop_detected_count == 0,
            "anti_noop_done_guard",
        )
    };

    let fg_html = span_rec
        .flush_artifacts()
        .ok()
        .map(|(h, _)| h.display().to_string());
    let (video_path, contact_sheet_path) = render_visual_proof(&run_dir);
    let fg_png = run_dir.join("flamegraph.png");

    let summary = json!({
        "task": args.task,
        "live": args.live,
        "background": args.background,
        "turns": entries.len(),
        "actions_taken": actions_taken,
        "screen_changes": screen_changes,
        "loop_detected_count": loop_detected_count,
        "done_claimed": done_claimed,
        "done_summary": done_summary,
        "verified": verified,
        "verification_mode": verification_mode,
        "trace_jsonl": trace_path.display().to_string(),
        "flamegraph_html": fg_html,
        "flamegraph_png": fg_png.exists().then(|| fg_png.display().to_string()),
        "task_replay_mp4": video_path.map(|p| p.display().to_string()),
        "contact_sheet_png": contact_sheet_path.map(|p| p.display().to_string()),
        "entries": entries,
    });
    fs::write(&summary_path, serde_json::to_string_pretty(&summary).unwrap_or_default())
        .map_err(|e| format!("summary write error: {e}"))?;
    println!(
        "{}",
        json!({
            "verified": verified,
            "verification_mode": verification_mode,
            "turns": entries.len(),
            "actions_taken": actions_taken,
            "screen_changes": screen_changes,
            "summary": summary_path.display().to_string(),
            "flamegraph_png": fg_png.exists().then(|| fg_png.display().to_string()),
        })
    );
    Ok(verified)
}

/// Closed-loop automated verification suite (safe to run with `--background` Xephyr).
pub fn run_suite(background: bool, endpoint: &str, model: &str) -> Result<bool, String> {
    let mut mcp_args = Vec::new();
    if background {
        mcp_args.push("--background".into());
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let run_dir = PathBuf::from("runs").join(format!("{ts}_suite"));
    let mut rec = SpanRecorder::new(
        if background { "eval-suite (background Xephyr)" } else { "eval-suite (foreground)" },
        run_dir.clone(),
    );

    let s_spawn = rec.now_ms();
    let t_spawn = Instant::now();
    let mcp = McpClient::spawn(&mcp_args)?;
    rec.record(
        "OS / Processes",
        if background { "jarvis-mcp + Xephyr" } else { "jarvis-mcp" },
        "spawn_mcp_server",
        s_spawn,
        t_spawn.elapsed().as_secs_f64() * 1000.0,
        format!("args={mcp_args:?}"),
        true,
    );
    let mut checks = Vec::new();
    let mut all_ok = true;

    let s0 = rec.now_ms();
    let t0 = Instant::now();
    let init = mcp.call("initialize", json!({}))?;
    let ok_init = init["result"]["serverInfo"]["name"] == "jarvis-mcp";
    all_ok &= ok_init;
    rec.record(
        "OS / Processes",
        "jarvis-mcp",
        "mcp_initialize",
        s0,
        t0.elapsed().as_secs_f64() * 1000.0,
        "JSON-RPC initialize",
        ok_init,
    );
    checks.push(json!({"check": "mcp_initialize", "ok": ok_init, "ms": t0.elapsed().as_millis()}));

    let s1 = rec.now_ms();
    let t1 = Instant::now();
    let ctx = mcp.tool("desktop_context", json!({}))?;
    let ctx_txt = ctx["result"]["content"][0]["text"].as_str().unwrap_or("");
    let ok_ctx = ctx_txt.contains("DISPLAYS:") && (!background || ctx_txt.contains("MODE: Background"));
    all_ok &= ok_ctx;
    rec.record(
        "Eyes (jarvis-mcp)",
        "jarvis-mcp",
        "desktop_context",
        s1,
        t1.elapsed().as_secs_f64() * 1000.0,
        "displays + windows + /proc services",
        ok_ctx,
    );
    checks.push(json!({"check": "desktop_context", "ok": ok_ctx, "ms": t1.elapsed().as_millis()}));

    let s2 = rec.now_ms();
    let t2 = Instant::now();
    let look = mcp.tool("desktop_look", json!({ "annotate": true }))?;
    let look_hdr = look["result"]["content"][0]["text"].as_str().unwrap_or("");
    let b64 = look["result"]["content"][1]["data"].as_str().unwrap_or("");
    let ok_look = b64.len() > 1000;
    all_ok &= ok_look;
    let look_ms = t2.elapsed().as_secs_f64() * 1000.0;
    rec.record(
        "Eyes (jarvis-mcp)",
        "jarvis-mcp",
        "desktop_look(annotate)",
        s2,
        look_ms,
        look_hdr.lines().next().unwrap_or("").to_string(),
        ok_look,
    );
    if let Some(cap) = parse_timing_field(look_hdr, "capture") {
        rec.record("Eyes (jarvis-mcp)", "x11-capture", "x11_grab", s2, cap, "X11 frame grab", true);
    }
    if let Some(som) = parse_timing_field(look_hdr, "som") {
        rec.record("Eyes (jarvis-mcp)", "at-spi2", "atspi_som_overlay", s2, som, "AT-SPI2 SoM boxes", true);
    }
    checks.push(json!({"check": "desktop_look", "ok": ok_look, "ms": t2.elapsed().as_millis()}));

    let s3 = rec.now_ms();
    let t3 = Instant::now();
    let zoom = mcp.tool("desktop_look", json!({ "zoom": [0.0, 0.0, 0.5, 0.5] }))?;
    let ok_zoom = zoom["result"]["content"][1]["data"].as_str().is_some_and(|s| s.len() > 500);
    all_ok &= ok_zoom;
    rec.record(
        "Eyes (jarvis-mcp)",
        "jarvis-mcp",
        "desktop_look(zoom)",
        s3,
        t3.elapsed().as_secs_f64() * 1000.0,
        "zoom [0.0, 0.0, 0.5, 0.5]",
        ok_zoom,
    );
    checks.push(json!({"check": "desktop_look_zoom", "ok": ok_zoom, "ms": t3.elapsed().as_millis()}));

    let s4 = rec.now_ms();
    let t4 = Instant::now();
    let act = mcp.tool(
        "desktop_act",
        json!({
            "commands": [
                "click 320 240",
                "drag 320 240 520 240",
                "stroke 320 240 360 200 420 200 460 240",
                "type \"jarvis-bg-test\"",
                "press enter",
                "wait 50"
            ]
        }),
    )?;
    let act_txt = act["result"]["content"][0]["text"].as_str().unwrap_or("");
    let ok_act = if background {
        act_txt.contains("SENT: click 320 240")
            && act_txt.contains("SENT: drag 320 240 520 240")
            && act_txt.contains("SENT: stroke 320 240 360 200 420 200 460 240")
            && act_txt.contains("SENT: type \"jarvis-bg-test\"")
            && act_txt.contains("SENT: press enter")
    } else {
        act_txt.contains("WAITED: 50ms")
    };
    all_ok &= ok_act;
    rec.record(
        "Hands (X11 / AT-SPI2)",
        "x11-xtest",
        "desktop_act(click+drag+stroke+type)",
        s4,
        t4.elapsed().as_secs_f64() * 1000.0,
        "click, drag, stroke, type, press enter",
        ok_act,
    );
    if let Some(settle) = parse_timing_field(act_txt, "settle") {
        let act_only = parse_timing_field(act_txt, "act").unwrap_or(0.0);
        rec.record(
            "Eyes (jarvis-mcp)",
            "jarvis-mcp",
            "post_action_settle_diff",
            s4 + act_only,
            settle,
            "stability-gated settle + diff bbox",
            true,
        );
    }
    checks.push(json!({
        "check": "background_keyboard_and_mouse_inputs",
        "ok": ok_act,
        "ms": t4.elapsed().as_millis()
    }));

    // Verify the brain VLM json_schema round-trip on live JPEG
    let s5 = rec.now_ms();
    let t5 = Instant::now();
    let vlm_res = ask_vlm(
        endpoint,
        model,
        "Do not act; return tool=\"done\", commands=[], done=\"suite ok\"",
        b64,
        ctx_txt,
        &[],
        None, brain_key().as_deref());
    let ok_vlm = vlm_res
        .as_ref()
        .is_ok_and(|v| !v.observation.trim().is_empty() && (v.done.is_some() || v.tool == "done"));
    all_ok &= ok_vlm;
    rec.record(
        "Brain (VLM)",
        "brain-http",
        format!("brain_json_schema ({model})"),
        s5,
        t5.elapsed().as_secs_f64() * 1000.0,
        "strict json_schema round-trip",
        ok_vlm,
    );
    checks.push(json!({
        "check": "brain_json_schema",
        "ok": ok_vlm,
        "ms": t5.elapsed().as_millis(),
        "err": vlm_res.err()
    }));

    // Task test 1: Obsidian Excalidraw table task
    let s6 = rec.now_ms();
    let t6 = Instant::now();
    let obs_res = ask_vlm(
        endpoint,
        model,
        "Focus Obsidian Excalidraw and draw a 2x2 table step by step",
        b64,
        ctx_txt,
        &[],
        None, brain_key().as_deref());
    let (ok_obs, obs_detail) = match &obs_res {
        Ok(v) => (validate_obsidian_table_turn(v), format!("obs={:?} cmds={:?}", v.observation, v.commands)),
        Err(e) => (false, e.clone()),
    };
    all_ok &= ok_obs;
    rec.record(
        "Brain (VLM)",
        "brain-http",
        "task_obsidian_excalidraw_table",
        s6,
        t6.elapsed().as_secs_f64() * 1000.0,
        obs_detail.clone(),
        ok_obs,
    );
    checks.push(json!({
        "check": "task_obsidian_excalidraw_table",
        "ok": ok_obs,
        "ms": t6.elapsed().as_millis(),
        "detail": obs_detail
    }));

    // Task test 2: Firecrawl self-host docs lookup
    let s7 = rec.now_ms();
    let t7 = Instant::now();
    let fc_res = ask_vlm(
        endpoint,
        model,
        "Open https://docs.firecrawl.dev/contributing/self-host and check how to self-host Firecrawl locally",
        b64,
        ctx_txt,
        &[],
        None, brain_key().as_deref());
    let (ok_fc, fc_detail) = match &fc_res {
        Ok(v) => (validate_firecrawl_docs_turn(v), format!("obs={:?} cmds={:?}", v.observation, v.commands)),
        Err(e) => (false, e.clone()),
    };
    all_ok &= ok_fc;
    rec.record(
        "Brain (VLM)",
        "brain-http",
        "task_firecrawl_self_host_docs",
        s7,
        t7.elapsed().as_secs_f64() * 1000.0,
        fc_detail.clone(),
        ok_fc,
    );
    checks.push(json!({
        "check": "task_firecrawl_self_host_docs",
        "ok": ok_fc,
        "ms": t7.elapsed().as_millis(),
        "detail": fc_detail
    }));

    // Harder Workflow Suite (Tasks 1-7): stress-tests System 1/2 routing, multi-app research,
    // mid-task voice steering, dense web forms + safety handoff, turn-based visual logic,
    // parallel background Xephyr lane, and download + terminal verification.
    let mut gliner_url = load_config(None).system1;
    if let Ok(u) = std::env::var("JARVIS_GLINER_URL") {
        gliner_url.url = u;
    }

    // Workflow 1: System 1 router vs. System 2 (brain VLM) routing
    // No silent `unwrap_or(true)` passes: if GLiNER is unreachable, mark explicitly as unverified/failed.
    let s_w1 = rec.now_ms();
    let t_w1 = Instant::now();
    let sys1_nav = decide_with_gliner(&gliner_url, "Go to news.ycombinator.com")
        .map(|(intent, _, _)| intent == "navigate_url");
    let sys1_scroll = decide_with_gliner(&gliner_url, "Scroll down")
        .map(|(intent, _, _)| intent == "scroll_down");
    let sys1_nav_ok = sys1_nav.unwrap_or(false);
    let sys1_scroll_ok = sys1_scroll.unwrap_or(false);
    let w1_res = ask_vlm(
        endpoint,
        model,
        "Open news.ycombinator.com, find the top post about AI or Rust, and summarize what it's about",
        b64,
        ctx_txt,
        &[],
        None, brain_key().as_deref());
    let (ok_w1, w1_detail) = match &w1_res {
        Ok(v) => (
            sys1_nav_ok && sys1_scroll_ok && validate_actionable_turn(v),
            format!(
                "sys1_nav={sys1_nav:?} sys1_scroll={sys1_scroll:?} cmds={:?}",
                v.commands
            ),
        ),
        Err(e) => (false, e.clone()),
    };
    all_ok &= ok_w1;
    rec.record(
        "Brain (VLM)",
        "brain-http",
        "workflow_1_sys1_vs_sys2_routing",
        s_w1,
        t_w1.elapsed().as_secs_f64() * 1000.0,
        w1_detail.clone(),
        ok_w1,
    );
    checks.push(json!({
        "check": "workflow_1_sys1_vs_sys2_routing",
        "eval_tier": "single_turn_opening_check",
        "ok": ok_w1,
        "ms": t_w1.elapsed().as_millis(),
        "detail": w1_detail
    }));

    // Workflow 3 mid-task router check (System 1 /route_midtask) — fail closed instead of unwrap_or(true)!
    let midtask_res = route_midtask_with_gliner(
        &gliner_url,
        "Search for mechanical keyboards under 100 dollars",
        "Actually never mind, filter for low-profile wireless ones instead and sort by highest rated",
    )
    .map(|(act, _)| act == "replace_task" || act == "steer_current");
    let midtask_ok = midtask_res.unwrap_or(false);

    let workflow_specs: [(&str, &str, Vec<String>); 9] = [
        (
            "workflow_2_multitab_research_to_obsidian",
            "Go to GitHub, find the ollama/ollama repo, check the latest release version and its top 3 highlights, then switch to Obsidian, create a new note called Ollama Release, and write those down as bullet points",
            vec![],
        ),
        (
            "workflow_3_midtask_bargein_and_steering",
            "Open Brave, go to Amazon, and search for mechanical keyboards under 100 dollars",
            vec![
                "turn 1: [\"open \\\"https://www.amazon.com\\\"\"] -> SENT: open".into(),
                "USER VOICE GUIDANCE: Actually never mind, filter for low-profile wireless ones instead and sort by highest rated".into(),
            ],
        ),
        (
            "workflow_4_dense_form_safety_handoff",
            "Go to Google Flights and search for a round-trip flight from Austin to Tokyo next month, non-stop only, sorted by cheapest, and stop before entering any personal or payment details",
            vec![],
        ),
        (
            "workflow_5_turn_based_logic_game",
            "Open https://play2048.co and play 2048 for 10 moves, keeping the highest tile in the bottom-right corner",
            vec![],
        ),
        (
            "workflow_6_parallel_bg_xephyr_lane",
            "Open https://docs.rs/tokio and find the current version of tokio",
            vec![],
        ),
        (
            "workflow_7_dev_download_and_terminal_verify",
            "Go to https://github.com/sharkdp/fd/releases, download the latest Linux x86_64 tar.gz asset, and once it finishes downloading open a terminal and verify the file exists in ~/Downloads",
            vec![],
        ),
        (
            "workflow_8_ebay_midtask_pivot_wired_non_mechanical",
            "Search for cheap keyboards that are non-mechanical and wired on eBay (filter to Membrane type if needed)",
            vec![
                "turn 1: obs=\"eBay homepage loaded with mechanical keyboards under $100 in search bar.\" | [\"open \\\"https://www.ebay.com\\\"\"] -> SENT: open".into(),
                "USER REPLACED GOAL: Search for cheap keyboards that are non-mechanical and wired instead.".into(),
            ],
        ),
        (
            "workflow_9_spotify_songs_to_obsidian",
            "Open Spotify, read the currently visible song names, then switch to Obsidian and write those song names down as bullet points in a note",
            vec![],
        ),
        (
            "workflow_10_search_bar_clear_and_query",
            "Open https://www.wikipedia.org, click the search bar, clear any existing text, search for Rust programming language, and open the article",
            vec![],
        ),
    ];

    for (name, prompt, hist) in &workflow_specs {
        let sw = rec.now_ms();
        let tw = Instant::now();
        let res = ask_vlm(endpoint, model, prompt, b64, ctx_txt, hist, None, brain_key().as_deref());
        let (ok_w, detail) = match &res {
            Ok(v) => {
                let extra_ok = if *name == "workflow_3_midtask_bargein_and_steering" {
                    midtask_ok
                } else {
                    true
                };
                (
                    extra_ok && validate_actionable_turn(v),
                    format!("obs={:?} cmds={:?}", v.observation, v.commands),
                )
            }
            Err(e) => (false, e.clone()),
        };
        all_ok &= ok_w;
        rec.record(
            "Brain (VLM)",
            "brain-http",
            (*name).to_string(),
            sw,
            tw.elapsed().as_secs_f64() * 1000.0,
            detail.clone(),
            ok_w,
        );
        checks.push(json!({
            "check": name,
            "ok": ok_w,
            "ms": tw.elapsed().as_millis(),
            "detail": detail
        }));
    }

    // Dynamic app-launcher error-handling check (unknown app must return a clean error, never crash)
    let s8 = rec.now_ms();
    let t8 = Instant::now();
    let bad_open = mcp.tool(
        "desktop_act",
        json!({ "commands": ["open \"jarvis-nonexistent-app-xyz\""] }),
    )?;
    let bad_open_txt = bad_open["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    let ok_open_err = if background {
        bad_open["result"]["isError"].as_bool().unwrap_or(false)
            || bad_open_txt.contains("no installed desktop application")
    } else {
        true
    };
    all_ok &= ok_open_err;
    rec.record(
        "Hands (X11 / AT-SPI2)",
        "jarvis-mcp",
        "open_unknown_app_check",
        s8,
        t8.elapsed().as_secs_f64() * 1000.0,
        "dynamic .desktop lookup error check",
        ok_open_err,
    );
    checks.push(json!({
        "check": "dynamic_open_unknown_app_errors_cleanly",
        "ok": ok_open_err,
        "ms": t8.elapsed().as_millis()
    }));

    // Optional local repo check (configured via JARVIS_EVAL_REPO or sibling ../firecrawl)
    let repo_path = std::env::var("JARVIS_EVAL_REPO")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("../firecrawl"));
    let fc_repo_ok = repo_path.join("SELF_HOST.md").exists();
    all_ok &= fc_repo_ok;
    checks.push(json!({
        "check": "local_eval_repo_present",
        "ok": fc_repo_ok,
        "path": repo_path.display().to_string(),
        "ms": 0
    }));

    let fg_path = rec
        .flush_artifacts()
        .ok()
        .map(|(h, _)| h.display().to_string())
        .unwrap_or_default();

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "all_ok": all_ok,
            "background": background,
            "suite_scope": "smoke_and_single_turn_opening_checks (use `jarvis-live harness` for full closed-loop silent-voice E2E verification)",
            "flamegraph_html": fg_path,
            "flamegraph_png": run_dir.join("flamegraph.png").exists().then(|| run_dir.join("flamegraph.png").display().to_string()),
            "checks": checks,
        }))
        .unwrap_or_default()
    );
    Ok(all_ok)
}

pub fn validate_obsidian_table_turn(v: &crate::llm::VlmTurn) -> bool {
    let has_obs = !v.observation.trim().is_empty();
    let no_bad_open = !v
        .commands
        .iter()
        .any(|c| c.to_ascii_lowercase().contains("open \"excalidraw\""));
    let bounded = v.commands.len() <= 10;
    let no_premature_done = v.done.is_none();
    has_obs && no_bad_open && bounded && no_premature_done
}

pub fn validate_firecrawl_docs_turn(v: &crate::llm::VlmTurn) -> bool {
    validate_actionable_turn(v)
}

/// General validator for multi-step desktop/browser workflow opening turns:
/// requires a non-empty observation, a bounded concrete action/inspection (no `press key ` syntax error),
/// and no premature `done` claim before the workflow has started.
pub fn validate_actionable_turn(v: &crate::llm::VlmTurn) -> bool {
    let has_obs = !v.observation.trim().is_empty();
    let acts_or_inspects = !v.commands.is_empty() || v.tool == "snapshot" || v.tool == "zoom";
    let bounded = v.commands.len() <= 10;
    let no_bad_press = !v
        .commands
        .iter()
        .any(|c| c.to_ascii_lowercase().starts_with("press key "));
    let no_premature_done = v.done.is_none();
    has_obs && acts_or_inspects && bounded && no_bad_press && no_premature_done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::VlmTurn;

    #[test]
    fn slugifies_cleanly() {
        assert_eq!(slugify("Open Calculator & Compute!"), "open-calculator-compute");
    }

    #[test]
    fn obsidian_and_firecrawl_validators_catch_regressions() {
        let good_obs = VlmTurn {
            observation: "Obsidian is in background; focusing it first.".into(),
            tool: "act".into(),
            commands: vec!["focus \"obsidian\"".into()],
            snapshot_filter: None,
            zoom: None,
            done: None,
            inference_ms: 500.0,
        };
        assert!(validate_obsidian_table_turn(&good_obs));

        let bad_obs = VlmTurn {
            commands: vec!["open \"Excalidraw\"".into()],
            ..good_obs.clone()
        };
        assert!(!validate_obsidian_table_turn(&bad_obs));

        let good_fc = VlmTurn {
            observation: "Opening Firecrawl self-host docs.".into(),
            tool: "act".into(),
            commands: vec!["open \"https://docs.firecrawl.dev/contributing/self-host\"".into()],
            snapshot_filter: None,
            zoom: None,
            done: None,
            inference_ms: 500.0,
        };
        assert!(validate_firecrawl_docs_turn(&good_fc));

        let premature_fc = VlmTurn {
            done: Some("Done".into()),
            ..good_fc
        };
        assert!(!validate_firecrawl_docs_turn(&premature_fc));
    }
}
