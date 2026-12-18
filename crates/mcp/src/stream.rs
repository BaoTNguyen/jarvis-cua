//! Change-gated live video frame & barge-in Unix socket server for duplex A/V clients.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use jarvis_core::privacy::{CaptureScope, plan_capture};
use jarvis_core::safety::KillSwitch;
use jarvis_core::watcher::FrameFingerprint;
use jarvis_platform::{fake_backends, live_or_fake_backends};
use serde_json::{Value, json};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(unix)]
pub fn start_stream_socket(
    socket_path: String,
    use_fakes: bool,
    kill: Arc<Mutex<KillSwitch>>,
) -> Result<(), String> {
    let p = Path::new(&socket_path);
    if p.exists() {
        let _ = std::fs::remove_file(p);
    }
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("stream mkdir failed: {e}"))?;
    }
    let listener =
        UnixListener::bind(p).map_err(|e| format!("failed to bind {socket_path}: {e}"))?;

    thread::Builder::new()
        .name("jarvis-stream-accept".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { continue };
                let kill_c = kill.clone();
                thread::Builder::new()
                    .name("jarvis-stream-client".into())
                    .spawn(move || handle_client(stream, use_fakes, kill_c))
                    .ok();
            }
        })
        .map_err(|e| format!("stream thread spawn failed: {e}"))?;
    Ok(())
}

#[cfg(not(unix))]
pub fn start_stream_socket(
    _socket_path: String,
    _use_fakes: bool,
    _kill: Arc<Mutex<KillSwitch>>,
) -> Result<(), String> {
    Err("--stream-socket is only supported on Unix platforms".into())
}

#[cfg(unix)]
fn handle_client(mut writer: UnixStream, use_fakes: bool, kill: Arc<Mutex<KillSwitch>>) {
    let Ok(reader_stream) = writer.try_clone() else {
        return;
    };

    // Control / barge-in reader thread
    let kill_in = kill.clone();
    thread::spawn(move || {
        let reader = BufReader::new(reader_stream);
        for line in reader.lines() {
            let Ok(raw) = line else { break };
            let Ok(msg) = serde_json::from_str::<Value>(&raw) else { continue };
            match msg["type"].as_str().unwrap_or("") {
                "barge_in" | "kill" => {
                    if let Ok(mut k) = kill_in.lock() {
                        k.trigger("duplex_barge_in");
                    }
                }
                "reset_kill" => {
                    if let Ok(mut k) = kill_in.lock() {
                        k.reset();
                    }
                }
                _ => {}
            }
        }
    });

    let mut backends = if use_fakes {
        fake_backends()
    } else {
        live_or_fake_backends().0
    };

    let mut seq: u64 = 0;
    let mut prev_fp: Option<FrameFingerprint> = None;
    let mut last_sent = Instant::now() - Duration::from_secs(5);

    loop {
        let displays = backends.capture.displays();
        let Some(d) = displays.first().cloned() else {
            thread::sleep(Duration::from_millis(250));
            continue;
        };
        let scope = CaptureScope::FullScreen { display: d.id };
        let windows = backends.capture.windows();
        let Ok(plan) = plan_capture(&scope, [d.x, d.y, d.width, d.height], &windows) else {
            thread::sleep(Duration::from_millis(250));
            continue;
        };

        if let Ok(frame) = backends.capture.grab(d.id, &plan) {
            let fp = FrameFingerprint::from_jpeg(&frame.jpeg);
            let changed = prev_fp
                .as_ref()
                .is_none_or(|p| fp.differs_structurally(p));
            let heartbeat = last_sent.elapsed() >= Duration::from_millis(1500);

            if changed || heartbeat {
                seq += 1;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
                let payload = json!({
                    "type": "frame",
                    "seq": seq,
                    "ts_ms": now_ms(),
                    "changed": changed,
                    "width": frame.width,
                    "height": frame.height,
                    "jpeg_b64": b64,
                });
                let line = format!("{payload}\n");
                if writer.write_all(line.as_bytes()).is_err() || writer.flush().is_err() {
                    break;
                }
                prev_fp = Some(fp);
                last_sent = Instant::now();
            }
        }
        thread::sleep(Duration::from_millis(125));
    }
}
