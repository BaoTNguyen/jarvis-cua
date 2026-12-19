//! Minimal stdio JSON-RPC 2.0 client for `jarvis-mcp`.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use serde_json::{Value, json};

pub fn find_mcp_binary() -> Result<PathBuf, String> {
    // `.exe` on Windows, empty elsewhere.
    let name = format!("jarvis-mcp{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(&name);
        if sibling.exists() {
            return Ok(sibling);
        }
    }
    for rel in ["target/release", "target/debug"] {
        let p = PathBuf::from(rel).join(&name);
        if p.exists() {
            return Ok(p);
        }
    }
    Err("jarvis-mcp binary not found; run `cargo build -p jarvis-mcp`".into())
}

pub struct McpClient {
    child: Child,
    /// stdin is an Option so Drop can close it: EOF is jarvis-mcp's graceful-shutdown signal.
    io: Mutex<(Option<ChildStdin>, BufReader<ChildStdout>, u64)>,
}

impl McpClient {
    pub fn spawn(args: &[String]) -> Result<Self, String> {
        let bin = find_mcp_binary()?;
        let mut child = Command::new(&bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;
        let stdin = child.stdin.take().ok_or("missing child stdin")?;
        let stdout = child.stdout.take().ok_or("missing child stdout")?;
        Ok(Self {
            child,
            io: Mutex::new((Some(stdin), BufReader::new(stdout), 0)),
        })
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut guard = self.io.lock().map_err(|_| "mcp lock poisoned")?;
        guard.2 += 1;
        let id = guard.2;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let stdin = guard.0.as_mut().ok_or("jarvis-mcp stdin closed")?;
        writeln!(stdin, "{req}").map_err(|e| format!("mcp write failed: {e}"))?;
        stdin.flush().map_err(|e| format!("mcp flush failed: {e}"))?;

        let mut line = String::new();
        let n = guard
            .1
            .read_line(&mut line)
            .map_err(|e| format!("mcp read failed: {e}"))?;
        if n == 0 {
            return Err("jarvis-mcp closed stdout".into());
        }
        serde_json::from_str(&line).map_err(|e| format!("invalid mcp json: {e}"))
    }

    pub fn tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.call("tools/call", json!({ "name": name, "arguments": arguments }))
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        // Close stdin and let jarvis-mcp return from main, so its BackgroundSession Drop tears down
        // the leased Xephyr and the apps on it. A straight kill() (SIGKILL) skipped that and leaked both.
        if let Ok(mut g) = self.io.lock() {
            g.0.take();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
