//! One client for every model slot (brain, STT, System 1, grounder), so each slot works the
//! same three ways:
//! - a local or custom endpoint: `url`
//! - a cloud API: `url` + an API key (sent as a bearer token)
//! - a seat or any program: a `command` (the user's own agent CLI, or a script)
//!
//! A slot target that isn't `http(s)://` is a command. It gets the prompt on stdin, `{image}` (the
//! screenshot file), `{image_dir}` (a private folder holding only that file) /
//! `{wav}` are replaced with quoted file paths, and its stdout is the reply.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub fn is_url(target: &str) -> bool {
    let t = target.trim();
    t.starts_with("http://") || t.starts_with("https://")
}

fn shell(line: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `Command::args` escapes quotes as `\"`, which cmd.exe does not understand; pass the
        // line verbatim. `/S` makes cmd strip exactly the outer pair of quotes we add.
        let mut c = Command::new("cmd");
        c.raw_arg(format!("/S /C \"{line}\""));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.args(["-c", line]);
        c
    }
}

/// Quotes a file path for the platform shell: `cmd.exe` only understands double quotes (and
/// Windows paths cannot contain `"`); POSIX `sh` uses single quotes with `'` escaped.
pub fn quote_path(p: &Path) -> String {
    let s = p.display().to_string();
    #[cfg(windows)]
    {
        format!("\"{s}\"")
    }
    #[cfg(not(windows))]
    {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Where command-slot diagnostics go: `$JARVIS_DIAG_LOG`, else `~/.jarvis-cua/slot-diag.log`.
pub fn diag_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("JARVIS_DIAG_LOG")
        && !p.trim().is_empty()
    {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok()?;
    Some(PathBuf::from(home).join(".jarvis-cua").join("slot-diag.log"))
}

/// Appends one line to the diagnostics log (best effort; never affects the call). The file is
/// rotated at 1 MB. Lines hold short heads of stderr/stdout, never the prompt or stdin.
pub fn diag_log(line: &str) {
    let Some(path) = diag_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let _ = writeln!(f, "{ms} {line}");
    }
}

/// True when a model reply claims it could not see the screenshot it was given.
pub fn reply_claims_blind(reply: &str) -> bool {
    let l = reply.to_lowercase();
    ["not visible to me", "isn't visible", "is not visible", "can't make out", "cannot make out", "no screenshot", "cannot see the screenshot", "can't see the screenshot", "cannot see", "can't see"]
        .iter()
        .any(|p| l.contains(p))
}

fn diag_run(cmd: &str, files: &str, t0: Instant, outcome: &str, stderr: &str, stdout: &str) {
    let flat = |t: &str, n: usize| t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(n).collect::<String>();
    let blind = if reply_claims_blind(stdout) { " BLIND" } else { "" };
    diag_log(&format!(
        "{outcome}{blind} {}ms cmd=`{}` {files} stderr=`{}` stdout=`{}`",
        t0.elapsed().as_millis(),
        flat(cmd, 90),
        flat(stderr, 240),
        flat(stdout, 140)
    ));
}

/// Runs a slot command with `{name}` placeholders replaced by quoted paths and `stdin` piped in.
/// `cancel` is polled while it runs; returning true kills the command (barge-in).
pub fn run_command(cmd: &str, subs: &[(&str, &Path)], stdin: &str, timeout: Duration, cancel: Option<&dyn Fn() -> bool>) -> Result<String, String> {
    let mut line = cmd.trim().to_string();
    for (k, p) in subs {
        line = line.replace(&format!("{{{k}}}"), &quote_path(p));
    }
    let t0 = Instant::now();
    // File placeholders (the screenshot, the audio clip) with their size at launch: an empty or
    // missing file explains a "blind" model better than anything the model says.
    let files = subs
        .iter()
        .map(|(k, p)| format!("{k}={} ({} B)", p.display(), std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)))
        .collect::<Vec<_>>()
        .join(" ");
    let mut child = shell(&line)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("command failed to start: {e}"))?;
    let input = stdin.to_string();
    let mut sin = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let Some(s) = sin.as_mut() {
            let _ = s.write_all(input.as_bytes());
        }
    });
    let mut so = child.stdout.take().ok_or("no stdout")?;
    let mut se = child.stderr.take().ok_or("no stderr")?;
    let out_t = std::thread::spawn(move || {
        let mut b = String::new();
        let _ = so.read_to_string(&mut b);
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut b = String::new();
        let _ = se.read_to_string(&mut b);
        b
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            diag_run(cmd, &files, t0, "TIMEOUT", "", "");
            return Err(format!("command timed out after {}s", timeout.as_secs()));
        }
        if cancel.is_some_and(|c| c()) {
            let _ = child.kill();
            let _ = child.wait();
            diag_run(cmd, &files, t0, "PREEMPTED", "", "");
            return Err("PREEMPTED: generation changed mid-inference".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = writer.join();
    let out = out_t.join().unwrap_or_default();
    let err = err_t.join().unwrap_or_default();
    diag_run(cmd, &files, t0, &format!("exit={}", status.code().map_or("signal".to_string(), |c| c.to_string())), &err, &out);
    if !status.success() {
        // CLIs disagree on where errors go, so show both streams.
        let tail = |t: &str| t.trim().chars().take(300).collect::<String>();
        return Err(format!("command exited {status}: {} {}", tail(&err), tail(&out)).trim_end().to_string());
    }
    Ok(out.trim().to_string())
}

/// POSTs JSON over http or https (via curl), with an optional bearer key.
pub fn post_json(url: &str, body: &[u8], key: Option<&str>, timeout_secs: u64) -> Result<Value, String> {
    let mut c = Command::new("curl");
    c.args(["-sS", "--fail-with-body", "--max-time", &timeout_secs.to_string(), "-H", "Content-Type: application/json"]);
    if let Some(k) = key.map(str::trim).filter(|k| !k.is_empty()) {
        c.args(["-H", &format!("Authorization: Bearer {k}")]);
    }
    let mut child = c
        .args(["--data-binary", "@-", url.trim()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl failed to start: {e}"))?;
    if let Some(mut s) = child.stdin.take() {
        s.write_all(body).map_err(|e| format!("curl stdin: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        return Err(format!(
            "{url} failed: {} {}",
            String::from_utf8_lossy(&out.stderr).trim(),
            text.chars().take(300).collect::<String>()
        ));
    }
    serde_json::from_str(text.trim()).map_err(|e| format!("{url} returned non-JSON ({e}): {}", text.chars().take(200).collect::<String>()))
}

/// Pulls a JSON object out of a model reply: tolerates code fences, prose around it, and
/// common wrappers (an OpenAI chat response, or an agent CLI's `{"result": "..."}`).
pub fn extract_json(text: &str) -> Result<Value, String> {
    let t = text.trim();
    let (Some(a), Some(b)) = (t.find('{'), t.rfind('}')) else {
        return Err(format!("no JSON object in reply: {}", t.chars().take(200).collect::<String>()));
    };
    let v: Value = serde_json::from_str(&t[a..=b])
        .map_err(|e| format!("invalid JSON in reply ({e}): {}", t.chars().take(200).collect::<String>()))?;
    if let Some(inner) = v["choices"][0]["message"]["content"].as_str().or_else(|| v["result"].as_str()) {
        return extract_json(inner);
    }
    Ok(v)
}

/// Asks an LLM slot for a JSON object. URL targets get an OpenAI-compatible chat request
/// (`/v1/chat/completions`, which local servers and the major cloud APIs all serve); command
/// targets get the same prompt on stdin, with the image saved to a file passed as `{image}`.
#[allow(clippy::too_many_arguments)]
pub fn chat_json(
    target: &str,
    model: &str,
    key: Option<&str>,
    system: &str,
    user: &str,
    image_jpeg: Option<&[u8]>,
    schema: Option<(&str, Value)>,
    max_tokens: u32,
    timeout_secs: u64,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<Value, String> {
    if target.trim().is_empty() {
        return Err("slot not configured".into());
    }
    if !is_url(target) {
        // Each call gets its own private folder holding only this screenshot. `{image}` is the file;
        // `{image_dir}` is the folder, for CLIs that grant file access per directory (Claude Code's
        // `--add-dir` takes a directory, and must not be handed a shared temp folder).
        let img_dir = image_jpeg.map(|b| {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("jarvis-slot-{}-{nanos}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join("screen.jpg"), b);
            dir
        });
        let img = img_dir.as_ref().map(|d| d.join("screen.jpg"));
        let mut prompt = format!("{system}\n\n{user}");
        if let Some(p) = &img {
            prompt.push_str(&format!(
                "\n\nScreenshot (JPEG file): {}\nOpen this file with your file-reading tool BEFORE answering; do not answer from the text above alone.",
                p.display()
            ));
        }
        let mut subs: Vec<(&str, &Path)> = Vec::new();
        if let (Some(f), Some(d)) = (img.as_deref(), img_dir.as_deref()) {
            subs.push(("image", f));
            subs.push(("image_dir", d));
        }
        let res = run_command(target, &subs, &prompt, Duration::from_secs(timeout_secs), cancel);
        if let Some(d) = img_dir {
            let _ = std::fs::remove_dir_all(d);
        }
        return extract_json(&res?);
    }
    let api = key.is_some_and(|k| !k.trim().is_empty());
    let mut content = vec![json!({"type": "text", "text": user})];
    if let Some(b) = image_jpeg {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(b);
        content.push(json!({"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}}));
    }
    let mut req = json!({
        "model": model,
        "max_tokens": if api { max_tokens.max(4096) } else { max_tokens },
        "messages": [{"role": "system", "content": system}, {"role": "user", "content": content}],
    });
    apply_local_extras(&mut req, api);
    if let Some((name, s)) = &schema {
        req["response_format"] = json!({"type": "json_schema", "json_schema": {"name": name, "strict": true, "schema": s}});
    }
    let mut resp = post_json(target, req.to_string().as_bytes(), key, timeout_secs);
    if api && schema.is_some() && resp.as_ref().is_err_and(|e| e.contains("400")) {
        // Some APIs reject structured outputs for some models; the prompt already asks for JSON.
        req.as_object_mut().map(|o| o.remove("response_format"));
        resp = post_json(target, req.to_string().as_bytes(), key, timeout_secs);
    }
    let resp = resp?;
    let raw = resp["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| format!("missing choices[0].message.content in {}", resp.to_string().chars().take(200).collect::<String>()))?;
    extract_json(raw)
}

/// Asks a grounding slot where a described UI target is on a `w`x`h` screenshot.
/// `Ok(None)` means the model answered but didn't find it.
pub fn ground_point(target: &str, model: &str, key: Option<&str>, description: &str, jpeg: &[u8], [w, h]: [u32; 2]) -> Result<Option<(i64, i64)>, String> {
    if target.trim().is_empty() {
        return Err("no visual grounder configured: set [grounder] (or a [brain]) in the jarvis-live config".into());
    }
    let schema = json!({
        "type": "object",
        "properties": { "found": { "type": "boolean" }, "x": { "type": "integer" }, "y": { "type": "integer" } },
        "required": ["found", "x", "y"],
        "additionalProperties": false
    });
    let v = chat_json(
        target,
        model,
        key,
        &format!("Locate the requested UI target on this {w}x{h} screenshot, in pixels from the top-left. Return JSON ONLY: {{\"found\": true/false, \"x\": int, \"y\": int}}."),
        &format!("Target: {description}"),
        Some(jpeg),
        Some(("ground_point", schema)),
        64,
        if is_url(target) { 30 } else { 180 },
        None,
    )
    .map_err(|e| format!("grounder: {e}"))?;
    if !v["found"].as_bool().unwrap_or(false) {
        return Ok(None);
    }
    let x = v["x"].as_i64().ok_or("grounder reply has no integer x")?.clamp(0, w.saturating_sub(1) as i64);
    let y = v["y"].as_i64().ok_or("grounder reply has no integer y")?.clamp(0, h.saturating_sub(1) as i64);
    Ok(Some((x, y)))
}

/// Fields only local servers (llama.cpp, vLLM, Ollama) understand. Cloud APIs get none of them:
/// strict ones reject unknown fields, and some reject temperatures below 1.
pub fn apply_local_extras(req: &mut Value, api: bool) {
    if !api {
        req["temperature"] = json!(0.1);
        req["chat_template_kwargs"] = json!({"enable_thinking": false});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_from_fences_prose_and_wrappers() {
        assert_eq!(extract_json("```json\n{\"a\":1}\n```").unwrap()["a"], 1);
        assert_eq!(extract_json("Sure! {\"a\":2} done").unwrap()["a"], 2);
        assert_eq!(extract_json(r#"{"result":"{\"a\":3}"}"#).unwrap()["a"], 3);
        assert_eq!(extract_json(r#"{"choices":[{"message":{"content":"{\"a\":4}"}}]}"#).unwrap()["a"], 4);
        assert!(extract_json("no json").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn command_target_gets_prompt_on_stdin_and_image_path() {
        // A fake "agent CLI": echoes back whether it saw the prompt and a readable image file.
        let cmd = r#"p=$(cat); test -s {image} && case "$p" in *find-me*) echo '{"ok":true}';; esac"#;
        let v = chat_json(cmd, "", None, "sys", "find-me", Some(b"jpegbytes"), None, 64, 10, None).unwrap();
        assert_eq!(v["ok"], true);
        assert!(chat_json("exit 3", "", None, "s", "u", None, None, 64, 10, None).unwrap_err().contains("exited"));
        assert!(run_command("echo bad-key; exit 1", &[], "", Duration::from_secs(5), None).unwrap_err().contains("bad-key"));
        assert!(run_command("sleep 5", &[], "", Duration::from_millis(200), None).unwrap_err().contains("timed out"));
        let t0 = Instant::now();
        let stop = || t0.elapsed() > Duration::from_millis(100);
        assert!(run_command("sleep 5", &[], "", Duration::from_secs(10), Some(&stop)).unwrap_err().contains("PREEMPTED"));
    }

    #[test]
    fn command_prompt_tells_the_model_to_open_the_screenshot_file_first() {
        // The echo command prints the prompt it receives on stdin, so we can inspect it.
        #[cfg(windows)]
        let cmd = "more";
        #[cfg(not(windows))]
        let cmd = "cat";
        let out = chat_json_text_for_test(cmd, b"\xff\xd8x\xff\xd9");
        assert!(out.contains("Screenshot (JPEG file):") && out.contains("screen.jpg"), "{out}");
        assert!(out.contains("BEFORE answering"), "{out}");
    }

    /// Calls `chat_json` with a command that echoes its stdin, and returns the echoed prompt.
    fn chat_json_text_for_test(cmd: &str, jpeg: &[u8]) -> String {
        let err = chat_json(cmd, "", None, "SYS", "USER", Some(jpeg), None, 64, 10, None).unwrap_err();
        err // the echoed text is not JSON, so it comes back inside the extraction error
    }

    #[test]
    fn image_dir_is_a_private_folder_holding_only_the_screenshot_and_is_cleaned_up() {
        // The command prints what is inside {image_dir} and whether {image} is inside it.
        #[cfg(windows)]
        let cmd = "dir /b {image_dir} & if exist {image} echo FILE-OK";
        #[cfg(not(windows))]
        let cmd = "ls -1 {image_dir}; test -s {image} && echo FILE-OK";
        let jpeg = [0xFFu8, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        let v = chat_json_raw_for_test(cmd, &jpeg);
        let listing = v.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>();
        assert_eq!(listing, ["screen.jpg", "FILE-OK"], "folder must hold exactly the screenshot: {v:?}");
    }

    #[test]
    fn chat_json_removes_its_private_image_folder_after_every_call() {
        // The command echoes its own {image_dir}; that exact folder must be gone afterwards.
        #[cfg(windows)]
        let cmd = "echo DIR={image_dir}";
        #[cfg(not(windows))]
        let cmd = "echo DIR={image_dir}";
        let msg = chat_json(cmd, "", None, "S", "U", Some(&[0xFF, 0xD8, 1, 0xFF, 0xD9]), None, 64, 10, None).unwrap_err();
        let dir = msg
            .split("DIR=")
            .nth(1)
            .map(|t| t.split_whitespace().next().unwrap_or("").trim_matches(['"', '\'']).to_string())
            .expect("the command echoed its folder");
        assert!(dir.contains("jarvis-slot-"), "{msg}");
        assert!(!std::path::Path::new(&dir).exists(), "private folder {dir} was left behind");
    }

    /// Runs `cmd` through the same substitution path `chat_json` uses and returns its stdout.
    fn chat_json_raw_for_test(cmd: &str, jpeg: &[u8]) -> String {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("jarvis-slot-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("screen.jpg");
        std::fs::write(&f, jpeg).unwrap();
        let out = run_command(cmd, &[("image", &f), ("image_dir", &dir)], "", Duration::from_secs(10), None).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        out
    }

    #[test]
    fn placeholder_paths_survive_the_platform_shell() {
        // Regression: single quotes are literal characters under cmd.exe, so a seat command
        // like `type {wav}` received `'C:\...\clip.wav'` and could never open the file.
        let dir = std::env::temp_dir().join(format!("jarvis slot's quote {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("clip.wav");
        std::fs::write(&f, "payload").unwrap();
        #[cfg(windows)]
        let cmd = "type {wav}";
        #[cfg(not(windows))]
        let cmd = "cat {wav}";
        let out = run_command(cmd, &[("wav", &f)], "", Duration::from_secs(10), None).unwrap();
        assert_eq!(out, "payload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_calls_are_logged_with_stderr_files_and_blind_tags() {
        let log = std::env::temp_dir().join(format!("jarvis-diag-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&log);
        // SAFETY: only this test sets the variable (other tests merely append to the same file).
        unsafe { std::env::set_var("JARVIS_DIAG_LOG", &log) };
        let img = std::env::temp_dir().join(format!("jarvis-diag-img-{}.jpg", std::process::id()));
        std::fs::write(&img, vec![7u8; 1234]).unwrap();
        #[cfg(windows)]
        let cmd = "echo warn-on-stderr 1>&2 & echo No screenshot is visible to me";
        #[cfg(not(windows))]
        let cmd = "echo warn-on-stderr 1>&2; echo No screenshot is visible to me";
        let out = run_command(cmd, &[("image", &img)], "secret-prompt", Duration::from_secs(10), None).unwrap();
        assert!(out.contains("No screenshot"));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("exit=0"), "{text}");
        assert!(text.contains("BLIND"), "a blind claim must be tagged: {text}");
        assert!(text.contains("warn-on-stderr"), "stderr is kept even on success: {text}");
        assert!(text.contains("(1234 B)"), "the file size at launch is recorded: {text}");
        assert!(!text.contains("secret-prompt"), "the prompt must never be logged: {text}");
        assert!(reply_claims_blind("I can't make out the screenshot") && !reply_claims_blind("Brave shows 2048"));
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_file(&img);
    }

    #[test]
    fn api_requests_carry_no_local_only_fields() {
        let mut r = json!({});
        apply_local_extras(&mut r, true);
        assert!(r.get("temperature").is_none() && r.get("chat_template_kwargs").is_none());
        apply_local_extras(&mut r, false);
        assert!(r.get("temperature").is_some());
    }
}
