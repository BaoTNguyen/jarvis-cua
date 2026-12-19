//! Change-gated live video frame & barge-in stream server for duplex A/V clients (Unix socket on
//! Unix, token-authenticated loopback TCP everywhere).

use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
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
use std::net::{IpAddr, TcpListener, TcpStream};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A connected duplex client: a Unix socket (Unix) or an authenticated loopback TCP stream.
trait Conn: Write + std::io::Read + Send + Sized + 'static {
    fn dup(&self) -> std::io::Result<Self>;
}
#[cfg(unix)]
impl Conn for UnixStream {
    fn dup(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}
impl Conn for TcpStream {
    fn dup(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
}

/// Parses `tcp:<loopback-ip>:<port>/<token>`. Only loopback addresses are accepted: frames are
/// screenshots, so the transport must never be reachable from the network.
pub fn parse_tcp_address(addr: &str) -> Result<(String, String), String> {
    let rest = addr.strip_prefix("tcp:").ok_or("not a tcp: address")?;
    let (hostport, token) = rest.split_once('/').ok_or("tcp stream address needs a /<token> suffix")?;
    if token.len() < 16 {
        return Err("stream token must be at least 16 characters".into());
    }
    let (host, _port) = hostport.rsplit_once(':').ok_or("tcp address needs host:port")?;
    let ip: IpAddr = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .map_err(|_| format!("'{host}' is not an IP address"))?;
    if !ip.is_loopback() {
        return Err(format!("refusing non-loopback stream address {ip}"));
    }
    Ok((hostport.to_string(), token.to_string()))
}

pub fn start_stream_socket(
    socket_path: String,
    use_fakes: bool,
    kill: Arc<Mutex<KillSwitch>>,
) -> Result<(), String> {
    if socket_path.starts_with("tcp:") {
        let (hostport, token) = parse_tcp_address(&socket_path)?;
        let listener = TcpListener::bind(&hostport).map_err(|e| format!("failed to bind {hostport}: {e}"))?;
        thread::Builder::new()
            .name("jarvis-stream-accept".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    let Ok(stream) = conn else { continue };
                    let (kill_c, token_c) = (kill.clone(), token.clone());
                    thread::Builder::new()
                        .name("jarvis-stream-client".into())
                        .spawn(move || {
                            // The first line must be {"type":"hello","token":"..."}; anything else
                            // (another local process poking the port) is dropped without a frame.
                            let Ok(mut reader_side) = stream.try_clone().map(BufReader::new) else { return };
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let mut first = String::new();
                            if reader_side.read_line(&mut first).is_err() {
                                return;
                            }
                            let ok = serde_json::from_str::<Value>(&first)
                                .is_ok_and(|v| v["type"] == "hello" && v["token"] == token_c.as_str());
                            let _ = stream.set_read_timeout(None);
                            if ok {
                                handle_client(stream, use_fakes, kill_c);
                            }
                        })
                        .ok();
                }
            })
            .map_err(|e| format!("stream thread spawn failed: {e}"))?;
        return Ok(());
    }
    #[cfg(unix)]
    {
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
    {
        let _ = (use_fakes, kill);
        Err("Unix-socket streams are unsupported here; use a tcp:127.0.0.1:<port>/<token> address".into())
    }
}

fn handle_client<C: Conn>(mut writer: C, use_fakes: bool, kill: Arc<Mutex<KillSwitch>>) {
    let Ok(reader_stream) = writer.dup() else {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_address_requires_loopback_and_token() {
        assert!(parse_tcp_address("tcp:127.0.0.1:5000/0123456789abcdef").is_ok());
        assert!(parse_tcp_address("tcp:[::1]:5000/0123456789abcdef").is_ok());
        assert!(parse_tcp_address("tcp:0.0.0.0:5000/0123456789abcdef").is_err(), "wildcard is not loopback");
        assert!(parse_tcp_address("tcp:192.168.1.5:5000/0123456789abcdef").is_err());
        assert!(parse_tcp_address("tcp:127.0.0.1:5000").is_err(), "token is mandatory");
        assert!(parse_tcp_address("tcp:127.0.0.1:5000/short").is_err());
        assert!(parse_tcp_address("/tmp/x.sock").is_err());
    }

    #[test]
    fn tcp_stream_rejects_wrong_token_and_streams_frames_to_the_right_one() {
        use std::io::Write as _;
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let token = "tok0123456789abcdef";
        let kill = Arc::new(Mutex::new(KillSwitch::new()));
        start_stream_socket(format!("tcp:127.0.0.1:{port}/{token}"), true, kill).unwrap();

        // Wrong token: the server must close the connection without ever sending a frame.
        let mut bad = TcpStream::connect(("127.0.0.1", port)).unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        writeln!(bad, "{{\"type\":\"hello\",\"token\":\"nope\"}}").unwrap();
        let mut line = String::new();
        let n = BufReader::new(&bad).read_line(&mut line).unwrap_or(0);
        assert_eq!(n, 0, "wrong token received data: {line}");

        // Right token: frames flow.
        let mut good = TcpStream::connect(("127.0.0.1", port)).unwrap();
        good.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(good, "{{\"type\":\"hello\",\"token\":\"{token}\"}}").unwrap();
        let mut line = String::new();
        BufReader::new(&good).read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "frame");
        assert!(v["jpeg_b64"].as_str().is_some_and(|s| !s.is_empty()));
    }
}
