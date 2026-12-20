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
        // Installed or built next to us.
        let sibling = dir.join(&name);
        if sibling.is_file() {
            return Ok(sibling);
        }
        // `cargo test` runs from `target/<profile>/deps` or `target/<profile>/build/<crate>/<hash>/out`:
        // look up the tree, but only inside a cargo `target` directory so an unrelated binary
        // elsewhere on disk is never picked up.
        if exe.components().any(|c| c.as_os_str() == "target") {
            for anc in dir.ancestors().take(8) {
                let cand = anc.join(&name);
                if cand.is_file() {
                    return Ok(cand);
                }
                if anc.file_name().is_some_and(|n| n == "target") {
                    break;
                }
            }
        }
    }
    for rel in ["target/release", "target/debug"] {
        let p = PathBuf::from(rel).join(&name);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err("jarvis-mcp binary not found; run `cargo build -p jarvis-mcp`".into())
}

pub struct McpClient {
    child: Child,
    /// stdin is an Option so Drop can close it: EOF is jarvis-mcp's graceful-shutdown signal.
    io: Mutex<(Option<ChildStdin>, BufReader<ChildStdout>, u64)>,
    /// When set and the screen input is off, tools that read the screen are refused here, before
    /// anything reaches the OS or a model.
    gate: std::sync::OnceLock<std::sync::Arc<crate::inputs::InputFlags>>,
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
            gate: std::sync::OnceLock::new(),
        })
    }

    /// Ties this client to the live input switches (idempotent).
    pub fn set_input_gate(&self, flags: std::sync::Arc<crate::inputs::InputFlags>) {
        let _ = self.gate.set(flags);
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        if method == "tools/call"
            && let Some(flags) = self.gate.get()
            && !flags.screen_on()
            && params["name"].as_str().is_some_and(crate::inputs::tool_reads_screen)
        {
            return Err("screen input is OFF: turn the Screen toggle on to let Jarvis see the screen".into());
        }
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

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::inputs::InputFlags;

    /// Needs the built `jarvis-mcp`; skipped when it is missing unless JARVIS_REQUIRE_MCP=1.
    #[test]
    fn screen_off_refuses_every_screen_reading_tool_but_not_actions() {
        let Ok(_) = find_mcp_binary() else {
            assert!(std::env::var("JARVIS_REQUIRE_MCP").is_err(), "jarvis-mcp not built");
            eprintln!("jarvis-mcp binary not built; skipped");
            return;
        };
        let mcp = McpClient::spawn(&[]).expect("spawn jarvis-mcp (dry run)");
        let flags = InputFlags::new(true, true);
        mcp.set_input_gate(flags.clone());
        mcp.call("initialize", json!({})).unwrap();

        for t in ["desktop_look", "desktop_snapshot", "desktop_context"] {
            assert!(mcp.tool(t, json!({})).is_ok(), "{t} works while the screen is on");
        }
        flags.set(None, Some(false));
        for t in ["desktop_look", "desktop_snapshot", "desktop_context"] {
            let e = mcp.tool(t, json!({})).expect_err(&format!("{t} must be refused with the screen off"));
            assert!(e.contains("screen input is OFF"), "{e}");
        }
        // Acting is not screen input; it is governed by the permission gate, not this switch.
        let act = mcp.tool("desktop_act", json!({"commands": ["wait 1"]})).expect("act still allowed");
        assert!(act["result"].is_object(), "{act}");
        flags.set(None, Some(true));
        assert!(mcp.tool("desktop_look", json!({})).is_ok(), "back on");
    }
}
