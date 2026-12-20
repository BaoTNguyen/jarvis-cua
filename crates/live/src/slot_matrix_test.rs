//! Every slot (brain, STT, System 1, grounder) x every access type (local/custom endpoint,
//! cloud API, seat/command) = 12 combinations, each exercised through the real client code
//! against fakes. The "API" fake behaves like a strict cloud API: it requires the bearer key and
//! rejects local-server-only fields. (TLS itself is curl's job and isn't faked here.)

use std::io::{Read, Write};
use std::net::TcpListener;

use crate::config::SlotConfig;

const BRAIN_REPLY: &str = r#"{"observation":"a white screen","tool":"done","commands":[],"snapshot_filter":null,"zoom":null,"done":"ok"}"#;
const DECIDE_REPLY: &str = r#"{"intent":"scroll_down","entities":{"app":[],"url":[]}}"#;
const POINT_REPLY: &str = r#"{"found":true,"x":230,"y":90}"#;

fn chat(content: &str) -> String {
    serde_json::json!({"choices": [{"message": {"content": content}}]}).to_string()
}

fn respond(path: &str, headers: &str, body: &str) -> (u16, String) {
    let api = path.starts_with("/api/");
    if api && !headers.to_ascii_lowercase().contains("authorization: bearer test-key") {
        return (401, r#"{"error":"missing or wrong API key"}"#.into());
    }
    if path.ends_with("/stt") {
        if api && !body.contains("name=\"model\"") {
            return (400, r#"{"error":"model is required"}"#.into());
        }
        return (200, r#"{"text":"hello"}"#.into());
    }
    if path.ends_with("/decide") {
        return (200, DECIDE_REPLY.into());
    }
    if path.ends_with("/chat/completions") {
        if api && (body.contains("chat_template_kwargs") || body.contains("\"temperature\"")) {
            return (400, r#"{"error":"unknown or unsupported field"}"#.into());
        }
        let content = if body.contains("ground_point") {
            POINT_REPLY
        } else if body.contains("\"decide\"") {
            DECIDE_REPLY
        } else {
            BRAIN_REPLY
        };
        return (200, chat(content));
    }
    (404, "{}".into())
}

fn serve() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let head_end = loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(i + 4);
                }
            };
            let Some(head_end) = head_end else { continue };
            let headers = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let len = headers
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            if headers.to_ascii_lowercase().contains("expect: 100-continue") {
                let _ = s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            }
            while buf.len() < head_end + len {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
            let path = headers.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (code, out) = respond(&path, &headers, &body);
            let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
        }
    });
    port
}

fn slot(kind: &str, port: u16, path: &str, seat_cmd: &str) -> SlotConfig {
    match kind {
        "local" => SlotConfig { url: format!("http://127.0.0.1:{port}/local{path}"), model: "m".into(), ..Default::default() },
        "api" => SlotConfig {
            url: format!("http://127.0.0.1:{port}/api{path}"),
            model: "m".into(),
            api_key_env: "JARVIS_SLOT_MATRIX_KEY".into(),
            ..Default::default()
        },
        _ => SlotConfig { command: seat_cmd.into(), ..Default::default() },
    }
}

/// Seat fakes behave like agent CLIs: prompt on stdin, file paths as placeholders,
/// replies wrapped in prose or fences. POSIX uses `sh`; Windows uses PowerShell scripts
/// (cmd.exe has no stdin-reading builtins), so the same 12 combinations run on every OS.
#[cfg(unix)]
fn seat_fakes(_dir: &std::path::Path) -> (String, String, String, String) {
    (
        format!("p=$(cat); test -s {{image}} && case \"$p\" in *Task:*) printf 'Sure.\n```json\n%s\n```\n' '{BRAIN_REPLY}';; esac"),
        "test -s {wav} && echo hello".to_string(),
        format!("cat >/dev/null; echo '{DECIDE_REPLY}'"),
        format!("cat >/dev/null; test -s {{image}} && echo '{POINT_REPLY}'"),
    )
}

#[cfg(windows)]
fn seat_fakes(dir: &std::path::Path) -> (String, String, String, String) {
    let script = |name: &str, body: String| {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        format!("powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"", p.display())
    };
    let nonempty = "(Get-Item -LiteralPath $args[0]).Length -gt 0";
    (
        format!("{} {{image}}", script("brain.ps1", format!("$p=[Console]::In.ReadToEnd(); if ({nonempty} -and $p -match 'Task:') {{ 'Sure.'; '```json'; '{BRAIN_REPLY}'; '```' }}"))),
        format!("{} {{wav}}", script("stt.ps1", format!("if ({nonempty}) {{ 'hello' }}"))),
        script("s1.ps1", format!("[Console]::In.ReadToEnd() | Out-Null; '{DECIDE_REPLY}'")),
        format!("{} {{image}}", script("g.ps1", format!("[Console]::In.ReadToEnd() | Out-Null; if ({nonempty}) {{ '{POINT_REPLY}' }}"))),
    )
}

#[test]
fn every_slot_works_with_every_access_type() {
    // SAFETY: only this test reads this variable.
    unsafe { std::env::set_var("JARVIS_SLOT_MATRIX_KEY", "test-key") };
    let port = serve();
    let dir = std::env::temp_dir().join(format!("jarvis-slot-matrix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("clip.wav");
    std::fs::write(&wav, vec![0u8; 3200]).unwrap();
    use base64::Engine as _;
    let jpeg = b"\xff\xd8fake-jpeg\xff\xd9".to_vec();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);

    let (brain_cmd, stt_cmd, s1_cmd, g_cmd) = seat_fakes(&dir);

    let mut results = Vec::new();
    for kind in ["local", "api", "seat"] {
        let b = slot(kind, port, "/v1/chat/completions", &brain_cmd);
        let brain = crate::llm::ask_vlm_turn(&b.target(), &b.model, "check", &b64, "", &[], None, None, 0, None, b.key().as_deref())
            .map(|t| t.tool == "done" && t.done.as_deref() == Some("ok"));

        let stt = crate::duplex::run_stt(&wav, &slot(kind, port, "/stt", &stt_cmd)).map(|t| t == "hello");

        // Local System 1 = a custom router server; API and seat = any LLM answering the same request.
        let s1_path = if kind == "local" { "/decide" } else { "/v1/chat/completions" };
        let s1 = crate::llm::decide_with_gliner(&slot(kind, port, s1_path, &s1_cmd), "scroll down")
            .map(|(intent, _, _)| intent == "scroll_down")
            .ok_or_else(|| "no decision".to_string());

        let g = slot(kind, port, "/v1/chat/completions", &g_cmd);
        let grounder = jarvis_core::slot::ground_point(&g.target(), &g.model, g.key().as_deref(), "the button", &jpeg, [320, 200])
            .map(|hit| hit == Some((230, 90)));

        for (name, r) in [("brain", brain), ("stt", stt), ("system1", s1), ("grounder", grounder)] {
            results.push(format!("{name}/{kind}: {r:?}"));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    let failed: Vec<_> = results.iter().filter(|r| !r.ends_with("Ok(true)")).collect();
    assert!(failed.is_empty(), "failing combinations: {failed:#?}");
    assert_eq!(results.len(), 12);

    // A wrong key must fail rather than silently fall through.
    unsafe { std::env::set_var("JARVIS_SLOT_MATRIX_KEY", "wrong") };
    let b = slot("api", port, "/v1/chat/completions", "");
    assert!(crate::llm::ask_vlm_turn(&b.target(), "m", "check", &b64, "", &[], None, None, 0, None, b.key().as_deref()).is_err());
}
