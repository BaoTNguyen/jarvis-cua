//! Cross-platform isolated background computer-use session manager.
//!
//! On Linux, launches a leased virtual X11 display (`Xvfb` preferred, `Xephyr` fallback)
//! on an unused display (`:99`..`:120`) so Jarvis can capture frames and inject real
//! `XTest` mouse/keyboard events without touching the user's physical cursor, focus, or monitors.
//! Automatically reaps its leased display process on `Drop`.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jarvis_core::backend::{Backends, fakes};
use jarvis_core::background::{BackgroundTier, LeaseKind, ProcessLease};

use crate::lease::{reap_leases, record_lease};

/// Active isolated background session. Dropping it cleanly tears down any leased
/// virtual display it spawned.
pub struct BackgroundSession {
    pub tier: BackgroundTier,
    pub display: Option<String>,
    pub session_id: String,
    pub note: String,
    pub lease: Option<ProcessLease>,
    child: Option<Child>,
    /// Windows: the private desktop; dropping it kills everything on it.
    #[cfg(windows)]
    #[allow(dead_code)] // held for its Drop (kills apps, removes the desktop)
    desktop: Option<crate::windows_bg::DesktopSession>,
}

impl Drop for BackgroundSession {
    fn drop(&mut self) {
        if let Some(ref mut ch) = self.child {
            jarvis_core::background::stop_x_server(ch);
        }
        // Only clean up a display we spawned; an external owner (the harness) does its own.
        if self.child.is_some()
            && let Some(ref disp) = self.display
        {
            stop_apps_on_display(disp);
        }
        let _ = reap_leases(true, Some(&self.session_id));
    }
}

/// Apps opened on the virtual display are detached (own process group) so Ctrl+C never kills them,
/// which also means nothing stops them when the display goes away; a browser kept running headless.
/// Stop every process of ours whose environment points at this session's display.
#[cfg(target_os = "linux")]
pub fn stop_apps_on_display(display: &str) {
    let needle = format!("DISPLAY={display}\0");
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        // environ is only readable for our own processes, so this never touches other users'.
        if pid != me
            && std::fs::read(e.path().join("environ"))
                .is_ok_and(|env| env.windows(needle.len()).any(|w| w == needle.as_bytes()))
        {
            let _ = Command::new("kill").arg(pid.to_string()).stderr(Stdio::null()).status();
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn stop_apps_on_display(_display: &str) {}

/// Starts an isolated background session and returns `(Backends, BackgroundSession)`.
/// Never touches the user's physical display or cursor.
pub fn start_background_session() -> Result<(Backends, BackgroundSession), String> {
    let session_id = format!(
        "bg_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );

    #[cfg(target_os = "linux")]
    {
        start_linux_virtual_display(session_id)
    }

    #[cfg(windows)]
    {
        let (cap, inp, desk) = crate::windows_bg::start(&session_id)?;
        let name = desk.name().to_string();
        let backends = Backends {
            os_summary: format!("Windows Background (private desktop {name}: PrintWindow + window messages)"),
            capture: Box::new(cap),
            ax: Box::new(fakes::FakeAx),
            input: Box::new(inp),
            probe: Box::new(crate::process::SysinfoProbe),
            ref_driver: None,
        };
        let session = BackgroundSession {
            tier: BackgroundTier::VirtualDisplay,
            note: format!("Isolated Windows background desktop active ({name}); your real cursor and focus are never touched"),
            display: Some(name),
            session_id,
            lease: None,
            child: None,
            desktop: Some(desk),
        };
        Ok((backends, session))
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let info = crate::detect_platform();
        let backends = fakes::backends(format!("{} (background stub)", info.os));
        let session = BackgroundSession {
            tier: BackgroundTier::NativeAccessibility,
            display: None,
            session_id,
            note: format!(
                "Native background driver for {} not yet wired; using safe fake backends",
                info.os
            ),
            lease: None,
            child: None,
        };
        Ok((backends, session))
    }
}

#[cfg(target_os = "linux")]
fn start_linux_virtual_display(session_id: String) -> Result<(Backends, BackgroundSession), String> {

    // An outside owner (the harness) created the display and keeps the ground truth on it:
    // attach without spawning, leasing, or tearing anything down on Drop.
    if let Ok(display) = std::env::var("JARVIS_BG_XDISPLAY")
        && !display.trim().is_empty()
    {
        let (cap, inp) = (
            crate::linux_x11::X11Capture::connect_display(Some(&display))?,
            crate::linux_x11::X11Input::connect_display(Some(&display))?,
        );
        let backends = Backends {
            os_summary: format!("Linux Background (external {display}: x11rb + XTest)"),
            capture: Box::new(cap),
            ax: Box::new(fakes::FakeAx),
            input: Box::new(inp),
            probe: Box::new(crate::linux::LinuxProcProbe),
            ref_driver: crate::linux_atspi::AtspiClient::connect()
                .ok()
                .map(|c| Box::new(c) as Box<dyn jarvis_core::backend::RefDriver>),
        };
        let session = BackgroundSession {
            tier: BackgroundTier::VirtualDisplay,
            note: format!("Attached to external virtual display {display}"),
            display: Some(display),
            session_id,
            lease: None,
            child: None,
        };
        return Ok((backends, session));
    }

    // Pick first free X11 display in :99..:120
    let display_num = (99..=120)
        .find(|n| jarvis_core::background::x_display_is_free(*n))
        .ok_or_else(|| "no free virtual X11 display slot in :99..:120".to_string())?;
    let display = format!(":{display_num}");

    // Prefer invisible Xvfb; fall back to Xephyr (nested sandboxed X server).
    let (server_bin, args): (&str, Vec<String>) = if binary_exists("Xvfb") {
        (
            "Xvfb",
            vec![
                display.clone(),
                "-screen".into(),
                "0".into(),
                "1600x900x24".into(),
                "-ac".into(),
                "-nolisten".into(),
                "tcp".into(),
            ],
        )
    } else if binary_exists("Xephyr") {
        (
            "Xephyr",
            vec![
                display.clone(),
                "-screen".into(),
                "1600x900".into(),
                "-ac".into(),
                "-noreset".into(),
                "-title".into(),
                format!("Jarvis Background ({display})"),
            ],
        )
    } else {
        return Err(
            "Neither Xvfb nor Xephyr is installed. Install one with: sudo apt install xvfb".into(),
        );
    };

    let mut child = Command::new(server_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn {server_bin} {display}: {e}"))?;

    let pid = child.id();

    // Wait up to 4 seconds for the X11 socket to become connectable.
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut connected = None;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("{server_bin} {display} exited early with {status}"));
        }
        if let (Ok(cap), Ok(inp)) = (
            crate::linux_x11::X11Capture::connect_display(Some(&display)),
            crate::linux_x11::X11Input::connect_display(Some(&display)),
        ) {
            connected = Some((cap, inp));
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    let Some((cap, inp)) = connected else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("timed out waiting for {server_bin} {display} to accept connections"));
    };

    let lease = record_lease(
        LeaseKind::VirtualDisplay,
        pid,
        Some(display.clone()),
        session_id.clone(),
    )
    .ok();

    let note = format!(
        "Isolated Linux background display active ({server_bin} {display} 1600x900, pid={pid})"
    );
    let backends = Backends {
        os_summary: format!("Linux Background ({server_bin} {display}: x11rb + XTest)"),
        capture: Box::new(cap),
        ax: Box::new(fakes::FakeAx),
        input: Box::new(inp),
        probe: Box::new(crate::linux::LinuxProcProbe),
        ref_driver: crate::linux_atspi::AtspiClient::connect()
            .ok()
            .map(|c| Box::new(c) as Box<dyn jarvis_core::backend::RefDriver>),
    };
    let session = BackgroundSession {
        tier: BackgroundTier::VirtualDisplay,
        display: Some(display),
        session_id,
        note,
        lease,
        child: Some(child),
    };
    Ok((backends, session))
}

#[cfg(target_os = "linux")]
fn binary_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
