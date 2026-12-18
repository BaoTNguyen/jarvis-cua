//! Cross-platform process lease registry and PID-reuse-safe reaper,
//! inspired by `lean-computer-use`'s `desk-reap` (`_lease.py`).
//!
//! Guarantees that Jarvis only ever terminates helper/virtual-display processes
//! that it spawned itself and can still prove match `(pid, start_time, cmdline, uid)`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jarvis_core::background::{LeaseKind, ProcessLease, ReapReport, is_protected_browser_exe};

const TERM_WAIT_MS: u64 = 3_000;
const POLL_MS: u64 = 100;

/// Returns the user-private lease directory (`~/.local/state/jarvis-cua/leases` or `JARVIS_LEASE_DIR`).
pub fn lease_dir() -> Result<PathBuf, String> {
    let dir = if let Ok(custom) = std::env::var("JARVIS_LEASE_DIR")
        && !custom.trim().is_empty()
    {
        PathBuf::from(custom)
    } else if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        PathBuf::from(xdg).join("jarvis-cua").join("leases")
    } else if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("jarvis-cua")
            .join("leases")
    } else {
        std::env::temp_dir().join("jarvis-cua-leases")
    };
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create lease dir failed: {e}"))?;
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("stat lease dir failed: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("unsafe lease directory (symlink or non-dir)".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("chmod 0700 lease dir failed: {e}"))?;
        }
    }
    Ok(())
}

/// Live process identity snapshot used to prevent PID-reuse kills.
#[derive(Debug, Clone)]
pub struct LiveProc {
    pub pid: u32,
    pub start_time: String,
    pub cmdline: String,
    pub uid: u32,
}

#[cfg(target_os = "linux")]
pub fn inspect_live_proc(pid: u32) -> Option<LiveProc> {
    let stat_text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat_text.rfind(')')?;
    let fields: Vec<&str> = stat_text[rparen + 2..].split_whitespace().collect();
    if fields.len() <= 19 || fields[0] == "Z" {
        return None;
    }
    let start_time = fields[19].to_string();

    let raw_cmd = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let cmdline = raw_cmd
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect::<Vec<_>>()
        .join(" ");

    let status_text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let uid = status_text
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);

    Some(LiveProc {
        pid,
        start_time,
        cmdline,
        uid,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn inspect_live_proc(pid: u32) -> Option<LiveProc> {
    // Portable fallback for macOS/Unix via `ps`; Windows returns None until Win32 adapter is wired.
    #[cfg(unix)]
    {
        let out = Command::new("ps")
            .args(["-ww", "-p", &pid.to_string(), "-o", "uid=,lstart=,command="])
            .env("LC_ALL", "C")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if line.is_empty() {
            return None;
        }
        let mut parts = line.split_whitespace();
        let uid = parts.next()?.parse::<u32>().ok()?;
        let start_parts: Vec<&str> = parts.by_ref().take(5).collect();
        if start_parts.len() < 5 {
            return None;
        }
        let start_time = start_parts.join(" ");
        let cmdline = parts.collect::<Vec<_>>().join(" ");
        Some(LiveProc {
            pid,
            start_time,
            cmdline,
            uid,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// Records a new lease for a spawned helper or virtual display process.
pub fn record_lease(
    kind: LeaseKind,
    pid: u32,
    display: Option<String>,
    session_id: String,
) -> Result<ProcessLease, String> {
    let live = inspect_live_proc(pid)
        .ok_or_else(|| format!("cannot inspect spawned pid {pid} to create lease"))?;
    let exe = live
        .cmdline
        .split_whitespace()
        .next()
        .and_then(|p| Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if is_protected_browser_exe(exe) {
        return Err(format!("refusing to lease protected browser executable '{exe}'"));
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let id = format!("{now:x}_{pid}");
    let lease = ProcessLease {
        id: id.clone(),
        kind,
        pid,
        start_time: live.start_time,
        cmdline: live.cmdline,
        uid: live.uid,
        display,
        session_id,
        created_unix_s: now,
    };

    let dir = lease_dir()?;
    let path = dir.join(format!("{id}.json"));
    let body = serde_json::to_string_pretty(&lease)
        .map_err(|e| format!("serialize lease failed: {e}"))?;
    fs::write(&path, body).map_err(|e| format!("write lease file failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(lease)
}

/// Removes a lease file without killing (used after graceful stop).
pub fn remove_lease_file(lease_id: &str) {
    if let Ok(dir) = lease_dir() {
        let _ = fs::remove_file(dir.join(format!("{lease_id}.json")));
    }
}

/// Inspects all recorded leases (optionally filtered by `session_id`) and, when `apply` is true,
/// terminates only processes whose live `(pid, start_time, cmdline, uid)` still match the lease.
pub fn reap_leases(apply: bool, session_filter: Option<&str>) -> Result<ReapReport, String> {
    let dir = lease_dir()?;
    let mut report = ReapReport {
        dry_run: !apply,
        ..Default::default()
    };

    let entries = fs::read_dir(&dir).map_err(|e| format!("read lease dir failed: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(lease) = serde_json::from_str::<ProcessLease>(&raw) else {
            continue;
        };
        if let Some(sf) = session_filter
            && lease.session_id != sf
        {
            continue;
        }
        report.inspected += 1;

        let Some(live) = inspect_live_proc(lease.pid) else {
            // Process already exited; clean up stale lease file when applying.
            if apply {
                let _ = fs::remove_file(&path);
            }
            continue;
        };

        // Strict PID-reuse & ownership check.
        let exe = live
            .cmdline
            .split_whitespace()
            .next()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if live.start_time != lease.start_time
            || live.cmdline != lease.cmdline
            || live.uid != lease.uid
            || is_protected_browser_exe(exe)
        {
            report.skipped_mismatch += 1;
            if apply {
                let _ = fs::remove_file(&path);
            }
            continue;
        }

        let label = format!("{:?}:{}", lease.kind, lease.pid);
        if !apply {
            report.ended.push(label);
            continue;
        }

        if terminate_verified_pid(lease.pid, &lease.start_time) {
            report.ended.push(label);
            let _ = fs::remove_file(&path);
        } else {
            report.still_alive += 1;
        }
    }

    Ok(report)
}

#[cfg(unix)]
fn terminate_verified_pid(pid: u32, expected_start: &str) -> bool {
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();

    let steps = (TERM_WAIT_MS / POLL_MS).max(1);
    for _ in 0..steps {
        std::thread::sleep(Duration::from_millis(POLL_MS));
        match inspect_live_proc(pid) {
            None => return true,
            Some(p) if p.start_time != expected_start => return true,
            _ => {}
        }
    }

    // Still alive with same start_time -> escalate to SIGKILL.
    if let Some(p) = inspect_live_proc(pid)
        && p.start_time == expected_start
    {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
        std::thread::sleep(Duration::from_millis(200));
    }

    match inspect_live_proc(pid) {
        None => true,
        Some(p) => p.start_time != expected_start,
    }
}

#[cfg(not(unix))]
fn terminate_verified_pid(_pid: u32, _expected_start: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_inspectable_on_linux() {
        #[cfg(target_os = "linux")]
        {
            let me = inspect_live_proc(std::process::id()).expect("self proc inspectable");
            assert_eq!(me.pid, std::process::id());
            assert!(!me.start_time.is_empty());
        }
    }
}
