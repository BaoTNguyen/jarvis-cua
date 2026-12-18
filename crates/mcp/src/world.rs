//! Always-Hot OS World State observer for `jarvis-mcp`.
//!
//! Encompasses background apps, displays, `/proc` executable names & CWDs, and
//! `~/Downloads` activity in RAM so every `desktop_look` / `desktop_act` call gets
//! instant background awareness (`~0.05 ms` read) with zero extra tool calls.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use jarvis_core::backend::{Capture, DisplayInfo};
use jarvis_core::privacy::WindowInfo;
use jarvis_core::watcher::{DownloadsDelta, DownloadsWatcher};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BgWindow {
    pub pid: u32,
    pub display: u32,
    pub app: String,
    pub title: String,
    pub cwd: Option<String>,
    pub active: bool,
    pub on_screen: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OsSnapshot {
    pub displays: Vec<String>,
    pub active_window: Option<String>,
    pub windows: Vec<BgWindow>,
    pub browser_tabs: Vec<String>,
    pub background_tasks: Vec<String>,
    pub downloads_active: Vec<String>,
    pub downloads_completed: Vec<String>,
}

/// Cached `/proc/<pid>` metadata keyed by `(pid, start_time)` to avoid PID-reuse drift.
struct ProcCache {
    entries: HashMap<(u32, u64), (String, Option<String>)>,
}

impl ProcCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn lookup(&mut self, pid: u32, start_time: u64) -> (String, Option<String>) {
        if let Some(hit) = self.entries.get(&(pid, start_time)) {
            return hit.clone();
        }
        let app = read_proc_comm(pid).unwrap_or_else(|| format!("pid:{pid}"));
        let cwd = read_proc_cwd(pid);
        if self.entries.len() > 256 {
            self.entries.clear();
        }
        self.entries
            .insert((pid, start_time), (app.clone(), cwd.clone()));
        (app, cwd)
    }
}

fn read_proc_comm(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        jarvis_platform::process::process_name(pid)
    }
}

fn read_proc_cwd(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let p = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        let s = p.to_string_lossy().into_owned();
        if let Ok(home) = std::env::var("HOME")
            && let Some(rest) = s.strip_prefix(&home)
        {
            return Some(if rest.is_empty() {
                "~".into()
            } else {
                format!("~{rest}")
            });
        }
        Some(s)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn is_kernel_or_sandbox_comm(comm: &str) -> bool {
    comm.starts_with("kthreadd")
        || comm.starts_with("kworker")
        || comm.starts_with("pid:")
        || comm == "bwrap"
        || comm.is_empty()
}

/// Opt-in Chromium/Brave CDP tab list (`127.0.0.1:9222/json/list` or `JARVIS_CDP_PORT`).
/// Returns empty in <1ms when no browser was launched with `--remote-debugging-port`.
fn scan_cdp_tabs() -> Vec<String> {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    let port: u16 = std::env::var("JARVIS_CDP_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(9222);
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(40)) else {
        return Vec::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
    let req = format!("GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return Vec::new();
    }
    let mut raw = Vec::new();
    if stream.read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let txt = String::from_utf8_lossy(&raw);
    let Some((_, body)) = txt.split_once("\r\n\r\n") else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    arr.into_iter()
        .filter(|item| item["type"].as_str() == Some("page"))
        .take(12)
        .filter_map(|item| {
            let title = item["title"].as_str().unwrap_or("").trim();
            let url = item["url"].as_str().unwrap_or("").trim();
            if title.is_empty() && url.is_empty() {
                None
            } else {
                Some(format!("{title} ({url})"))
            }
        })
        .collect()
}

/// Dynamically discovers active local listening user services via `/proc/net/tcp{,6}`
/// and `/proc/<pid>/fd`, returning ONLY deduplicated `<binary>:<port>` labels (never raw
/// `cmdline` arguments, secrets, or hardcoded app lists).
fn scan_background_tasks() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        use std::collections::{BTreeSet, HashMap};

        let mut inode_to_port: HashMap<String, u16> = HashMap::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(txt) = fs::read_to_string(table) else {
                continue;
            };
            for line in txt.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                // cols[1] = local_address (HEX_IP:HEX_PORT), cols[3] = st ("0A" = LISTEN), cols[9] = inode
                if cols.len() < 10 || cols[3] != "0A" {
                    continue;
                }
                let Some((_, port_hex)) = cols[1].rsplit_once(':') else {
                    continue;
                };
                if let Ok(port) = u16::from_str_radix(port_hex, 16)
                    && port > 0
                    && cols[9] != "0"
                {
                    inode_to_port.insert(format!("socket:[{}]", cols[9]), port);
                }
            }
        }
        if inode_to_port.is_empty() {
            return Vec::new();
        }

        let mut services = BTreeSet::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        for ent in entries.flatten() {
            let name = ent.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            // Reading `/proc/<pid>/fd` automatically scopes to processes owned by the current user.
            let Ok(fds) = fs::read_dir(ent.path().join("fd")) else {
                continue;
            };
            let mut matched_ports = Vec::new();
            for fd in fds.flatten() {
                if let Ok(link) = fs::read_link(fd.path())
                    && let Some(target) = link.to_str()
                    && let Some(&port) = inode_to_port.get(target)
                {
                    matched_ports.push(port);
                }
            }
            if matched_ports.is_empty() {
                continue;
            }
            let Ok(comm) = fs::read_to_string(ent.path().join("comm")) else {
                continue;
            };
            let comm = comm.trim();
            if comm.is_empty() {
                continue;
            }
            for port in matched_ports {
                services.insert(format!("{comm}:{port}"));
            }
        }
        services.into_iter().take(12).collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Tracks full background state and produces compact initial snapshots + minimal deltas.
pub struct WorldObserver {
    proc_cache: ProcCache,
    downloads: Option<DownloadsWatcher>,
    last_windows: BTreeMap<String, BgWindow>,
    last_active: Option<String>,
    sent_initial: bool,
    last_dl_sig: String,
}

impl WorldObserver {
    pub fn new() -> Self {
        Self {
            proc_cache: ProcCache::new(),
            downloads: DownloadsWatcher::default_downloads(),
            last_windows: BTreeMap::new(),
            last_active: None,
            sent_initial: false,
            last_dl_sig: String::new(),
        }
    }

    /// Refreshes state from the live `Capture` backend and `DownloadsWatcher`.
    pub fn observe(&mut self, capture: &dyn Capture) -> OsSnapshot {
        let displays = capture.displays();
        let raw_wins = capture.windows();
        let dl = self
            .downloads
            .as_mut()
            .map(|w| w.poll())
            .unwrap_or_default();
        self.build_snapshot(&displays, &raw_wins, dl)
    }

    fn build_snapshot(
        &mut self,
        displays: &[DisplayInfo],
        raw_wins: &[WindowInfo],
        dl: DownloadsDelta,
    ) -> OsSnapshot {
        let disp_labels: Vec<String> = displays
            .iter()
            .map(|d| {
                format!(
                    "D{}: {} ({}x{} at {},{})",
                    d.id, d.name, d.width as i64, d.height as i64, d.x as i64, d.y as i64
                )
            })
            .collect();

        let mut windows = Vec::new();
        let mut active_window = None;
        for w in raw_wins {
            if w.title.trim().is_empty() {
                continue;
            }
            let cx = w.rect[0] + w.rect[2] / 2.0;
            let cy = w.rect[1] + w.rect[3] / 2.0;
            let display = displays
                .iter()
                .find(|d| cx >= d.x && cx < d.x + d.width && cy >= d.y && cy < d.y + d.height)
                .map(|d| d.id)
                .unwrap_or(1);
            let (proc_app, cwd) = self.proc_cache.lookup(w.owner.pid, w.owner.start_time);
            // Fall back to X11 WM_CLASS when sandboxed/Flatpak apps report namespace PIDs (e.g. kthreadd).
            let app = if is_kernel_or_sandbox_comm(&proc_app) {
                w.app_class.clone().unwrap_or(proc_app)
            } else {
                proc_app
            };
            let is_shell = matches!(
                app.as_str(),
                "bash" | "zsh" | "fish" | "gnome-terminal-" | "gnome-terminal" | "kitty" | "alacritty" | "wezterm-gui" | "ptyxis"
            ) || w.title.to_ascii_lowercase().contains("terminal");
            if w.active {
                active_window = Some(format!("[D{display} · {app}] {:?}", w.title));
            }
            windows.push(BgWindow {
                pid: w.owner.pid,
                display,
                app,
                title: w.title.clone(),
                cwd: if is_shell { cwd } else { None },
                active: w.active,
                on_screen: w.on_screen,
            });
        }

        OsSnapshot {
            displays: disp_labels,
            active_window,
            windows,
            browser_tabs: scan_cdp_tabs(),
            background_tasks: scan_background_tasks(),
            downloads_active: dl.active,
            downloads_completed: dl.completed,
        }
    }

    /// Returns a compact full summary on first call, and only changed deltas thereafter.
    pub fn render_piggyback(&mut self, capture: &dyn Capture) -> String {
        let snap = self.observe(capture);
        let cur_map: BTreeMap<String, BgWindow> = snap
            .windows
            .iter()
            .map(|w| (format!("{}:{}", w.pid, w.title), w.clone()))
            .collect();

        let dl_sig = format!(
            "A={:?}|C={:?}",
            snap.downloads_active, snap.downloads_completed
        );

        if !self.sent_initial {
            self.sent_initial = true;
            self.last_windows = cur_map;
            self.last_active = snap.active_window.clone();
            self.last_dl_sig = dl_sig;
            return format_full(&snap);
        }

        let mut deltas = Vec::new();
        if snap.active_window != self.last_active
            && let Some(ref aw) = snap.active_window
        {
            deltas.push(format!("active={aw}"));
        }
        for (k, w) in &cur_map {
            if !self.last_windows.contains_key(k) {
                deltas.push(format!("+opened [D{} · {}] {:?}", w.display, w.app, w.title));
            }
        }
        for (k, w) in &self.last_windows {
            if !cur_map.contains_key(k) {
                deltas.push(format!("-closed [D{} · {}] {:?}", w.display, w.app, w.title));
            }
        }
        if dl_sig != self.last_dl_sig {
            if !snap.downloads_active.is_empty() {
                deltas.push(format!("dl_active=[{}]", snap.downloads_active.join(", ")));
            }
            if !snap.downloads_completed.is_empty() {
                deltas.push(format!(
                    "dl_completed=[{}]",
                    snap.downloads_completed.join(", ")
                ));
            }
        }

        self.last_windows = cur_map;
        self.last_active = snap.active_window;
        self.last_dl_sig = dl_sig;

        if deltas.is_empty() {
            "OS_DELTA: no background changes".into()
        } else {
            format!("OS_DELTA: {}", deltas.join(" | "))
        }
    }
}

pub fn format_full(snap: &OsSnapshot) -> String {
    let mut lines = Vec::new();
    if !snap.displays.is_empty() {
        lines.push(format!("DISPLAYS: {}", snap.displays.join(" | ")));
    }
    if let Some(ref aw) = snap.active_window {
        lines.push(format!("ACTIVE_WINDOW: {aw}"));
    }
    if !snap.windows.is_empty() {
        lines.push("BACKGROUND_WINDOWS:".into());
        for w in &snap.windows {
            let cwd_part = w
                .cwd
                .as_deref()
                .map(|c| format!(" cwd={c}"))
                .unwrap_or_default();
            let active_mark = if w.active { " *" } else { "" };
            lines.push(format!(
                "- [D{} · {}{}{}] {:?}",
                w.display, w.app, cwd_part, active_mark, w.title
            ));
        }
    }
    if !snap.browser_tabs.is_empty() {
        lines.push("BROWSER_TABS:".into());
        for tab in &snap.browser_tabs {
            lines.push(format!("- {tab}"));
        }
    }
    if !snap.background_tasks.is_empty() {
        lines.push(format!(
            "BACKGROUND_TASKS: {}",
            snap.background_tasks.join(", ")
        ));
    }
    if !snap.downloads_active.is_empty() || !snap.downloads_completed.is_empty() {
        lines.push(format!(
            "DOWNLOADS: active={:?} completed={:?}",
            snap.downloads_active, snap.downloads_completed
        ));
    }
    lines.join("\n")
}

#[allow(dead_code)]
fn _path_exists(p: &str) -> bool {
    Path::new(p).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_core::privacy::TargetBinding;

    #[test]
    fn piggyback_emits_full_then_compact_deltas() {
        let mut obs = WorldObserver::new();
        obs.downloads = None;
        let disps = vec![DisplayInfo {
            id: 1,
            name: "DP-0".into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
            primary: true,
        }];
        let w1 = WindowInfo {
            owner: TargetBinding { pid: 2, start_time: 1 },
            title: "Brave Browser".into(),
            app_class: Some("brave-browser".into()),
            active: true,
            rect: [10.0, 10.0, 1000.0, 800.0],
            on_screen: true,
        };
        let s1 = obs.build_snapshot(&disps, &[w1.clone()], DownloadsDelta::default());
        assert_eq!(s1.windows.len(), 1);
        assert_eq!(s1.windows[0].display, 1);
        assert_eq!(s1.windows[0].app, "brave-browser");
        assert!(s1.active_window.as_deref().is_some_and(|a| a.contains("brave-browser")));

        // Simulate initial -> delta transition using FakeCapture
        let fake = jarvis_core::backend::fakes::FakeCapture;
        let first = obs.render_piggyback(&fake);
        assert!(first.contains("BACKGROUND_WINDOWS:"));
        let second = obs.render_piggyback(&fake);
        assert_eq!(second, "OS_DELTA: no background changes");

        // Ensure BACKGROUND_TASKS never leaks raw CLI flags or paths.
        for item in scan_background_tasks() {
            assert!(!item.contains('/') && !item.contains("--") && !item.contains('='));
        }
    }
}
