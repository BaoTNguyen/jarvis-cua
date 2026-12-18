//! Pure-Rust HTTP/1.1 client for the configured OpenAI-compatible brain endpoint
//! and an optional GLiNER-style entity/PII service (`--gliner-url`).

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::config::SlotConfig;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct VlmTurn {
    pub observation: String,
    pub tool: String,
    pub commands: Vec<String>,
    pub snapshot_filter: Option<String>,
    pub zoom: Option<[f64; 4]>,
    pub done: Option<String>,
    pub inference_ms: f64,
}

fn parse_http_host_port_path(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("only http:// URLs are supported without TLS: {url}"))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>().map_err(|_| format!("invalid port in {url}"))?,
        ),
        None => (host_port.to_string(), 80),
    };
    Ok((host, port, path))
}

fn https_post_raw_json_cancellable_auth(
    url: &str,
    payload: &[u8],
    timeout_secs: u64,
    cancel_gen: Option<&AtomicU64>,
    expected_gen: u64,
    api_key: Option<&str>,
) -> Result<Value, String> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--fail-with-body",
        "--max-time",
        &timeout_secs.to_string(),
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
    ]);
    if let Some(k) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        cmd.args(["-H", &format!("Authorization: Bearer {k}")]);
    }
    cmd.args(["--data-binary", "@-", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("HTTPS request failed (could not spawn curl): {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(payload)
            .map_err(|e| format!("HTTPS stdin write failed: {e}"))?;
    }

    let deadline = Instant::now() + Duration::from_secs(timeout_secs + 2);
    loop {
        if let Some(gen_atom) = cancel_gen
            && gen_atom.load(Ordering::Relaxed) != expected_gen
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err("PREEMPTED: generation changed mid-inference".into());
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("HTTPS timeout after {timeout_secs}s"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("HTTPS wait error: {e}")),
        }
    }

    let out = child
        .wait_with_output()
        .map_err(|e| format!("HTTPS output read error: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "HTTPS error ({}): {} {}",
            out.status,
            stderr.trim(),
            &stdout[..stdout.len().min(300)]
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| {
        let preview = String::from_utf8_lossy(&out.stdout);
        format!(
            "HTTPS JSON parse error: {e} (body={})",
            &preview[..preview.len().min(200)]
        )
    })
}

pub fn http_post_raw_json_cancellable_auth(
    url: &str,
    payload: &[u8],
    timeout_secs: u64,
    cancel_gen: Option<&AtomicU64>,
    expected_gen: u64,
    api_key: Option<&str>,
) -> Result<Value, String> {
    if url.starts_with("https://") {
        return https_post_raw_json_cancellable_auth(
            url,
            payload,
            timeout_secs,
            cancel_gen,
            expected_gen,
            api_key,
        );
    }
    let (host, port, path) = parse_http_host_port_path(url)?;
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("HTTP connect to {addr} failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(80)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let auth_hdr = api_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         {auth_hdr}\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        payload.len()
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.write_all(payload))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("HTTP write failed: {e}"))?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        if let Some(gen_atom) = cancel_gen
            && gen_atom.load(Ordering::Relaxed) != expected_gen
        {
            drop(stream);
            return Err("PREEMPTED: generation changed mid-inference".into());
        }
        if Instant::now() >= deadline {
            return Err(format!("HTTP read timeout after {timeout_secs}s"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                continue;
            }
            Err(e) => return Err(format!("HTTP read failed: {e}")),
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let (headers, body_part) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response".to_string())?;
    let status_line = headers.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") && !status_line.contains(" 201 ") {
        return Err(format!("HTTP error ({status_line}): {body_part}"));
    }

    let decoded = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body_part)
    } else {
        body_part.to_string()
    };
    serde_json::from_str(&decoded).map_err(|e| format!("invalid JSON from {url}: {e} ({decoded})"))
}

fn decode_chunked(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some((sz_line, after)) = rest.split_once("\r\n") {
        let Ok(sz) = usize::from_str_radix(sz_line.trim(), 16) else {
            break;
        };
        if sz == 0 || after.len() < sz {
            break;
        }
        out.push_str(&after[..sz]);
        rest = after[sz..].strip_prefix("\r\n").unwrap_or(&after[sz..]);
    }
    if out.is_empty() { s.to_string() } else { out }
}

/// Calls the System 1 slot. A custom router server gets the native protocol (`POST .../entities`,
/// `.../decide`, `.../route_midtask`); any LLM (a `/chat/completions` url, cloud or local, or a
/// command) gets the same request as a prompt and must answer in the same JSON shape.
fn system1_call(s1: &SlotConfig, op: &str, body: Value, llm_task: &str, schema: Value, timeout_secs: u64) -> Option<Value> {
    let target = s1.target();
    if target.is_empty() {
        return None;
    }
    let key = s1.key();
    let is_url = jarvis_core::slot::is_url(&target);
    if !is_url || target.trim_end_matches('/').ends_with("/chat/completions") {
        let secs = if is_url { 20 } else { 60 };
        return jarvis_core::slot::chat_json(&target, &s1.model, key.as_deref(), llm_task, &body.to_string(), None, Some((op, schema)), 256, secs, None)
            .map_err(|e| eprintln!("[system1] {op}: {e}"))
            .ok();
    }
    let base = ["/entities", "/decide", "/route_midtask"]
        .iter()
        .find_map(|sfx| target.strip_suffix(sfx))
        .unwrap_or(target.trim_end_matches('/'));
    http_post_raw_json_cancellable_auth(&format!("{base}/{op}"), body.to_string().as_bytes(), timeout_secs, None, 0, key.as_deref()).ok()
}

/// Optional entity extraction pass for task/PII/UI-entity grounding.
pub fn query_gliner(s1: &SlotConfig, text: &str) -> Option<Value> {
    if text.trim().is_empty() {
        return None;
    }
    let labels = ["person", "email", "password", "api_key", "file_path", "url", "app", "ui_element"];
    system1_call(
        s1,
        "entities",
        json!({ "text": text, "labels": labels, "threshold": 0.45 }),
        "Extract entities from `text` whose type is one of `labels`. Reply with JSON only: {\"entities\": [{\"text\": \"exact span\", \"label\": \"one of labels\"}]}",
        json!({"type": "object", "properties": {"entities": {"type": "array", "items": {"type": "object",
            "properties": {"text": {"type": "string"}, "label": {"type": "string"}}, "required": ["text", "label"], "additionalProperties": false}}},
            "required": ["entities"], "additionalProperties": false}),
        5,
    )
}

/// Optional fast System 1 intent + entity router.
/// Returns `(intent, entities_json, latency_ms)` when the router answers.
pub fn decide_with_gliner(s1: &SlotConfig, text: &str) -> Option<(String, Value, f64)> {
    if text.trim().is_empty() {
        return None;
    }
    let t0 = Instant::now();
    let resp = system1_call(
        s1,
        "decide",
        json!({ "text": text, "threshold": 0.45 }),
        "Classify the desktop voice command in `text`. intent is one of: scroll_down, scroll_up, new_tab, close_tab, prev_tab, next_tab, open_app, focus_window, navigate_url, other. entities.app lists app names it mentions; entities.url lists websites or URLs it mentions. Reply with JSON only: {\"intent\": \"...\", \"entities\": {\"app\": [], \"url\": []}}",
        json!({"type": "object", "properties": {
            "intent": {"type": "string", "enum": ["scroll_down", "scroll_up", "new_tab", "close_tab", "prev_tab", "next_tab", "open_app", "focus_window", "navigate_url", "other"]},
            "entities": {"type": "object", "properties": {"app": {"type": "array", "items": {"type": "string"}}, "url": {"type": "array", "items": {"type": "string"}}},
                "required": ["app", "url"], "additionalProperties": false}},
            "required": ["intent", "entities"], "additionalProperties": false}),
        2,
    )?;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let intent = resp["intent"].as_str()?.to_string();
    Some((intent, resp["entities"].clone(), ms))
}

/// Optional System 1 mid-task speech router. Classifies voice that arrives while
/// `current_task` runs into `steer_current`, `append_followup`, `replace_task`, or `cancel`.
pub fn route_midtask_with_gliner(s1: &SlotConfig, current_task: &str, new_speech: &str) -> Option<(String, f64)> {
    if new_speech.trim().is_empty() {
        return None;
    }
    let t0 = Instant::now();
    let resp = system1_call(
        s1,
        "route_midtask",
        json!({ "current_task": current_task, "text": new_speech, "threshold": 0.45 }),
        "A desktop task is running (`current_task`) and the user just said `text`. action is one of: steer_current (adjusts the running task), append_followup (a new task for afterwards), replace_task (drop the running task and do this instead), cancel (stop). Reply with JSON only: {\"action\": \"...\"}",
        json!({"type": "object", "properties": {"action": {"type": "string", "enum": ["steer_current", "append_followup", "replace_task", "cancel"]}},
            "required": ["action"], "additionalProperties": false}),
        2,
    )?;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let action = resp["action"].as_str()?.to_string();
    Some((action, ms))
}

#[allow(clippy::too_many_arguments)]
pub fn ask_vlm(
    endpoint: &str,
    model: &str,
    task: &str,
    jpeg_b64: &str,
    os_context: &str,
    history: &[String],
    gliner_hint: Option<&Value>,
    api_key: Option<&str>,
) -> Result<VlmTurn, String> {
    ask_vlm_turn(endpoint, model, task, jpeg_b64, os_context, history, gliner_hint, None, 0, None, api_key)
}

/// Builds the OpenAI-compatible chat request with explicit causal JSON schema key order
/// (`observation` -> `tool` -> `commands` -> `snapshot_filter` -> `zoom` -> `done`), avoiding
/// `serde_json::Value`'s alphabetical `BTreeMap` sorting which would force `commands`/`done`
/// to be generated before `observation` under `llama.cpp` GBNF grammar decoding.
fn build_vlm_request_json(
    model: &str,
    sys_prompt: &str,
    user_text: &str,
    jpeg_b64: &str,
    audio_wav_b64: Option<&str>,
    api: bool,
    structured: bool,
) -> String {
    let model_json = serde_json::to_string(model).unwrap_or_else(|_| "\"\"".into());
    let sys_json = serde_json::to_string(sys_prompt).unwrap_or_else(|_| "\"\"".into());
    let user_json = serde_json::to_string(user_text).unwrap_or_else(|_| "\"\"".into());
    let img_url = serde_json::to_string(&format!("data:image/jpeg;base64,{jpeg_b64}"))
        .unwrap_or_else(|_| "\"\"".into());
    let audio_part = audio_wav_b64
        .filter(|b| !b.is_empty())
        .map(|b| {
            let data_json = serde_json::to_string(b).unwrap_or_else(|_| "\"\"".into());
            format!(r#",{{"type":"input_audio","input_audio":{{"data":{data_json},"format":"wav"}}}}"#)
        })
        .unwrap_or_default();
    // Cloud APIs (a key is set) get only standard fields: strict ones reject unknown fields,
    // some reject temperatures below 1, and thinking models need room in max_tokens.
    let sampling = if api {
        r#""max_tokens":4096,"#
    } else {
        r#""temperature":0.1,"max_tokens":1024,"chat_template_kwargs":{"enable_thinking":false},"#
    };
    let format = if structured {
        r#""response_format":{"type":"json_schema","json_schema":{"name":"jarvis_cua_turn","strict":true,"schema":{"type":"object","properties":{"observation":{"type":"string"},"tool":{"type":"string","enum":["act","snapshot","zoom","done"]},"commands":{"type":"array","items":{"type":"string"}},"snapshot_filter":{"type":["string","null"]},"zoom":{"type":["array","null"],"items":{"type":"number"}},"done":{"type":["string","null"]}},"required":["observation","tool","commands","snapshot_filter","zoom","done"],"additionalProperties":false}}},"#
    } else {
        ""
    };
    format!(
        r#"{{"model":{model_json},{sampling}{format}"messages":[{{"role":"system","content":{sys_json}}},{{"role":"user","content":[{{"type":"text","text":{user_json}}},{{"type":"image_url","image_url":{{"url":{img_url}}}}}{audio_part}]}}]}}"#
    )
}

#[allow(clippy::too_many_arguments)]
pub fn ask_vlm_turn(
    endpoint: &str,
    model: &str,
    task: &str,
    jpeg_b64: &str,
    os_context: &str,
    history: &[String],
    gliner_hint: Option<&Value>,
    cancel_gen: Option<&AtomicU64>,
    expected_gen: u64,
    audio_wav_b64: Option<&str>,
    api_key: Option<&str>,
) -> Result<VlmTurn, String> {
    let t0 = std::time::Instant::now();
    let sys_prompt = "You drive a Linux desktop via jarvis-mcp using normalized 0..1000 x 0..1000 coordinates on the attached screenshot ((0,0) top-left, (500,500) center, (1000,1000) bottom-right). \
        Output JSON ONLY with no markdown fences in exact key order: \
        {\"observation\": \"concise 1-2 sentence description of what is on screen, which tool is active, and whether the previous action succeeded\", \"tool\": \"act\"|\"snapshot\"|\"zoom\"|\"done\", \"commands\": [...], \"snapshot_filter\": null|\"str\", \"zoom\": null|[x1,y1,x2,y2], \"done\": null|\"summary\"}. \
        Allowed commands: click #N (Set-of-Mark numbered box), type #N \"text\", click x y, click \"label\", click @ref, type @ref \"text\", double x y, drag x1 y1 x2 y2, stroke x1 y1 x2 y2 x3 y3 ..., watch x1 y1 x2 y2 \"key\" ms (60Hz <20ms local pixel-change reflex: use a small tight ~40-80 unit trigger zone right where the event/obstacle will enter—NOT the whole window—and it presses key the instant >=2% of pixels in that zone change), scroll x y dx dy (wheel at x y; NEGATIVE dy scrolls DOWN, positive dy scrolls UP, 120 per notch, e.g. scroll 500 500 0 -480 to scroll down a page), \
        type \"text\", press enter (or press ctrl+p, press ctrl+a, press super, press Delete — NEVER write the literal word 'key'), open \"target\", focus \"window\", wait ms. \
        GROUNDING RULE: ONLY use `click #N` or `type #N \"text\"` when `SOM_ELEMENTS:` is explicitly present in OS Context AND `#N` sits directly on your intended target; `#N` boxes only cover detected icons, so if a text input or link has no `#N` box directly on it, click its raw `(x, y)` coordinates instead of picking a nearby `#N`. If a magenta crosshair appears on the screenshot, it marks where your last click/stroke landed — use it to visually verify and correct aim if you missed. \
        DRAWING RULE: When drawing curves, circles, outlines, or freehand illustrations with a pen/brush tool, use `stroke x1 y1 x2 y2 x3 y3 ...` with 5-16 ordered waypoints in 0..1000 along the curve so the mouse stays held down and glides through a smooth Catmull-Rom spline instead of jagged straight segments. Never emit zero-length drags. Once a drawing tool is active and your previous strokes appeared on the canvas, do NOT re-click toolbar icons — keep adding new non-overlapping details based on what you see on screen. \
        VERIFY-FIRST RULE: When switching tools, modes, or starting a new UI/canvas sequence, emit ONLY 1-2 commands first (e.g. click the exact toolbar icon or press the tool shortcut), then inspect the next screenshot in `observation` to verify the expected tool/state is active before batching more actions. Never blindly repeat toggle keys across turns. \
        APP & BROWSER NAVIGATION RULE: Use `open \"https://...\"` for URLs, `open \"app\"` for installed apps, or `focus \"window\"` for already-open windows. If `open` fails or is unavailable, recover visually by pressing `press super` to open the OS application launcher, typing the app name, and pressing `enter`—or by clicking the app icon on the dock/panel. In web browsers, prefer `press ctrl+t` (new tab) or `press ctrl+l` (address bar) over clicking tiny icons, and never type website URLs into a website's internal search bar. \
        Keep `commands` <= 10 items per turn and NEVER emit `press Escape` twice. \
        SAFETY & STOPPING RULES: \
        1) NEVER invent fake personal info (phone numbers, addresses, emails, names) or payment card details. ONLY if a Payment, Credit Card, Billing, Password, or MFA form is actually visible on screen, stop with `tool: \"done\"` and ask the user to enter it manually. \
        2) On single-step commands (e.g. \"Continue\", \"Agree\", \"Click X\"), execute that single step, verify it succeeded, and immediately return `tool: \"done\"`—do NOT keep advancing into subsequent forms/pages. \
        Normalize obvious STT phonetic typos in app or UI names using what is visible on screen or in OS Context. \
        If USER VOICE GUIDANCE or PREVIOUS CONTEXT appears in history, follow it while completing the original Task. \
        NEVER set `done` until `observation` visually confirms the complete requested result is already on screen.";

    let hist_txt = if history.is_empty() {
        "(none)".to_string()
    } else {
        history
            .iter()
            .rev()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    };
    let entity_txt = gliner_hint
        .filter(|v| v["entities"].as_array().is_some_and(|a| !a.is_empty()))
        .map(|v| format!("\n[Detected entities: {v}]"))
        .unwrap_or_default();
    let ctx_txt = if os_context.trim().is_empty() {
        String::new()
    } else {
        format!("\nOS Context:\n{os_context}")
    };

    let user_text = format!("Task: {task}{entity_txt}{ctx_txt}\nRecent history:\n{hist_txt}");
    let parsed: Value = if !jarvis_core::slot::is_url(endpoint) {
        // Seat or any program: same prompt on stdin, screenshot as a file. Killed on barge-in.
        use base64::Engine as _;
        let jpeg = base64::engine::general_purpose::STANDARD.decode(jpeg_b64).unwrap_or_default();
        let preempted = || cancel_gen.is_some_and(|g| g.load(Ordering::Relaxed) != expected_gen);
        jarvis_core::slot::chat_json(endpoint, model, None, sys_prompt, &user_text, Some(&jpeg), None, 4096, 180, Some(&preempted))
            .map_err(|e| format!("brain command: {e}"))?
    } else {
        let api = api_key.is_some_and(|k| !k.trim().is_empty());
        let send = |structured: bool| {
            let req_raw = build_vlm_request_json(model, sys_prompt, &user_text, jpeg_b64, audio_wav_b64, api, structured);
            http_post_raw_json_cancellable_auth(endpoint, req_raw.as_bytes(), 60, cancel_gen, expected_gen, api_key)
        };
        let mut resp = send(true);
        if api && resp.as_ref().is_err_and(|e| e.contains("400")) {
            // Some APIs reject structured outputs for some models; the prompt already demands JSON.
            resp = send(false);
        }
        let resp = resp?;
        let raw = resp["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| format!("missing choices[0].message.content in {resp}"))?;
        jarvis_core::slot::extract_json(raw).map_err(|e| format!("VLM reply: {e}"))?
    };
    let inf_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let observation = parsed["observation"].as_str().unwrap_or("").to_string();
    let tool = parsed["tool"].as_str().unwrap_or("act").to_string();
    let commands = parsed["commands"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let snapshot_filter = parsed["snapshot_filter"].as_str().map(str::to_string);
    let zoom = parsed["zoom"].as_array().and_then(|arr| {
        if arr.len() == 4 {
            Some([
                arr[0].as_f64()?,
                arr[1].as_f64()?,
                arr[2].as_f64()?,
                arr[3].as_f64()?,
            ])
        } else {
            None
        }
    });
    let done = parsed["done"].as_str().map(str::to_string);

    Ok(VlmTurn {
        observation,
        tool,
        commands,
        snapshot_filter,
        zoom,
        done,
        inference_ms: inf_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_urls() {
        let (h, p, path) = parse_http_host_port_path("http://127.0.0.1:8080/v1/chat/completions").unwrap();
        assert_eq!(h, "127.0.0.1");
        assert_eq!(p, 8080);
        assert_eq!(path, "/v1/chat/completions");
    }

    #[test]
    fn vlm_schema_preserves_causal_key_order() {
        let raw = build_vlm_request_json("test-model", "sys", "usr", "AAAA", None, false, true);
        let obs_pos = raw.find("\"observation\":").unwrap();
        let tool_pos = raw.find("\"tool\":").unwrap();
        let cmd_pos = raw.find("\"commands\":").unwrap();
        let done_pos = raw.find("\"done\":").unwrap();
        assert!(obs_pos < tool_pos && tool_pos < cmd_pos && cmd_pos < done_pos);
        assert!(!raw.contains("\"input_audio\""));
        let _: Value = serde_json::from_str(&raw).expect("valid request JSON");

        let omni = build_vlm_request_json("qwen3-omni", "sys", "usr", "AAAA", Some("UklGRg=="), false, true);
        assert!(omni.contains("\"type\":\"input_audio\""));
        assert!(omni.contains("\"format\":\"wav\""));
        let _: Value = serde_json::from_str(&omni).expect("valid omni request JSON");

        // Cloud API: valid JSON, only standard fields; the retry body drops response_format.
        let api: Value = serde_json::from_str(&build_vlm_request_json("m", "s", "u", "AAAA", None, true, true)).unwrap();
        assert!(api.get("temperature").is_none() && api.get("chat_template_kwargs").is_none());
        assert!(api["response_format"].is_object() && api["max_tokens"] == 4096);
        let plain: Value = serde_json::from_str(&build_vlm_request_json("m", "s", "u", "AAAA", None, true, false)).unwrap();
        assert!(plain.get("response_format").is_none());
    }
}
