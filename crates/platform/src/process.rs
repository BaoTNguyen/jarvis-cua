//! Cross-platform process identity via `sysinfo` (Windows, macOS, and any non-`/proc` Unix).
//! Linux keeps its exact `/proc` implementation in `linux.rs` / `lease.rs`.

use jarvis_core::privacy::ProcessProbe;
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

/// `ProcessProbe` backed by `sysinfo`. `start_time` is epoch seconds, stable for the life of a PID.
pub struct SysinfoProbe;

fn refresh_one(pid: u32) -> Option<(System, Pid)> {
    let mut sys = System::new();
    let p = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[p]),
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_user(UpdateKind::Always),
    );
    sys.process(p)?;
    Some((sys, p))
}

impl ProcessProbe for SysinfoProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        let (sys, p) = refresh_one(pid)?;
        Some(sys.process(p)?.start_time())
    }
}

/// Process image file stem for `pid` (e.g. `notepad`), if resolvable.
pub fn process_name(pid: u32) -> Option<String> {
    let (sys, p) = refresh_one(pid)?;
    let name = sys.process(p)?.name().to_string_lossy().into_owned();
    Some(name.strip_suffix(".exe").map(str::to_owned).unwrap_or(name))
}

/// Identity of a live process, used by the lease reaper off Linux.
#[derive(Debug, Clone)]
pub struct LiveIdentity {
    pub start_time: String,
    pub cmdline: String,
    /// Executable name from the OS (not parsed from `cmdline`, which breaks on paths with spaces).
    pub exe: String,
    /// 0 where the OS has no numeric uid (Windows SIDs).
    pub uid: u32,
}

pub fn live_identity(pid: u32) -> Option<LiveIdentity> {
    let (sys, p) = refresh_one(pid)?;
    let proc_ = sys.process(p)?;
    // A killed-but-unreaped child is a zombie: it still has a /proc entry but is not running.
    // (Matches the Linux `/proc` path, which already treats state Z as gone.)
    if matches!(proc_.status(), ProcessStatus::Zombie) {
        return None;
    }
    let name = proc_.name().to_string_lossy().into_owned();
    let cmd = proc_
        .cmd()
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let uid = proc_
        .user_id()
        .and_then(|u| u.to_string().parse::<u32>().ok())
        .unwrap_or(0);
    Some(LiveIdentity {
        start_time: proc_.start_time().to_string(),
        cmdline: if cmd.is_empty() { name.clone() } else { cmd },
        exe: name,
        uid,
    })
}

/// Terminates `pid` only if its start time still equals `expected_start` (PID-reuse safe).
/// Windows has no SIGTERM, so this is `TerminateProcess`; Unix callers use TERM→KILL in `lease`.
pub fn kill_if_start_matches(pid: u32, expected_start: &str) -> bool {
    let Some((sys, p)) = refresh_one(pid) else {
        return true; // already gone
    };
    let Some(proc_) = sys.process(p) else {
        return true;
    };
    if proc_.start_time().to_string() != expected_start {
        return true; // PID was reused by someone else: never touch it
    }
    proc_.kill();
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        match live_identity(pid) {
            None => return true,
            Some(l) if l.start_time != expected_start => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_is_inspectable_on_every_os() {
        let me = std::process::id();
        let t = SysinfoProbe.start_time(me).expect("own start_time");
        assert!(t > 1_000_000_000, "epoch seconds expected, got {t}");
        // Stable across calls (PID-reuse detection relies on this).
        assert_eq!(SysinfoProbe.start_time(me), Some(t));
        let id = live_identity(me).expect("own identity");
        assert_eq!(id.start_time, t.to_string());
        assert!(!id.cmdline.is_empty() && !id.exe.is_empty());
        assert!(process_name(me).is_some());
    }

    #[test]
    fn dead_pid_has_no_identity() {
        assert!(SysinfoProbe.start_time(u32::MAX - 1).is_none());
        assert!(live_identity(u32::MAX - 1).is_none());
    }
}
