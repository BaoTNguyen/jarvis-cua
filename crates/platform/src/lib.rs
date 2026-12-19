//! Cross-platform OS abstraction layer for Linux, macOS, and Windows.

pub mod background;
pub mod clipboard;
pub mod lease;
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_atspi;
#[cfg(target_os = "linux")]
pub mod linux_x11;
#[cfg(target_os = "linux")]
pub mod live_capture;
pub mod frame;
pub mod keys;
pub mod macos;
pub mod pointer;
pub mod process;
pub mod windows;
#[cfg(windows)]
pub mod windows_bg;
#[cfg(windows)]
pub mod windows_native;

use std::sync::{Arc, Mutex};

use jarvis_core::backend::{Backends, fakes};
use jarvis_core::safety::{KillBindState, KillSwitch};

#[derive(Debug, Clone)]
pub struct PlatformInfo {
    pub os: &'static str,
    pub session: String,
    pub capture_backend: &'static str,
    pub ax_backend: &'static str,
    pub input_backend: &'static str,
    pub killswitch_backend: &'static str,
}

pub fn detect_platform() -> PlatformInfo {
    #[cfg(target_os = "linux")]
    {
        linux::detect_info()
    }
    #[cfg(target_os = "macos")]
    {
        macos::detect_info()
    }
    #[cfg(target_os = "windows")]
    {
        windows::detect_info()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        PlatformInfo {
            os: std::env::consts::OS,
            session: "unknown".into(),
            capture_backend: "fake",
            ax_backend: "fake",
            input_backend: "fake",
            killswitch_backend: "none",
        }
    }
}

/// Deterministic in-memory fake backends (safe on any OS / CI).
pub fn fake_backends() -> Backends {
    let info = detect_platform();
    fakes::backends(format!("{} ({}) [fakes]", info.os, info.session))
}

/// Attempts to initialize live native OS backends for the current platform,
/// returning `(Backends, is_live, note)`. Falls back safely to fakes if unavailable.
pub fn live_or_fake_backends() -> (Backends, bool, String) {
    let (b, is_live, note, _) = live_or_fake_backends_with_stats();
    (b, is_live, note)
}

/// Same as `live_or_fake_backends`, plus an optional live-video stats handle for the GPUI HUD.
#[cfg(target_os = "linux")]
pub fn live_or_fake_backends_with_stats() -> (
    Backends,
    bool,
    String,
    Option<Arc<Mutex<live_capture::LiveVideoStats>>>,
) {
    if linux::detect_display_server() == linux::DisplayServer::X11 {
        match (
            live_capture::LiveX11Capture::connect(),
            linux_x11::X11Input::connect(),
        ) {
            (Ok((cap, stats)), Ok(inp)) => {
                let ref_driver: Option<Box<dyn jarvis_core::backend::RefDriver>> =
                    linux_atspi::AtspiClient::connect()
                        .ok()
                        .map(|c| Box::new(c) as Box<dyn jarvis_core::backend::RefDriver>);
                let b = Backends {
                    os_summary: "Linux (X11 live: 4fps ring + XTest + AT-SPI2)".into(),
                    capture: Box::new(cap),
                    ax: Box::new(fakes::FakeAx),
                    input: Box::new(inp),
                    probe: Box::new(linux::LinuxProcProbe),
                    ref_driver,
                };
                return (
                    b,
                    true,
                    "Live Linux X11 backend active (4fps ring capture + XTest + AT-SPI2)".into(),
                    Some(stats),
                );
            }
            (Err(e), _) | (_, Err(e)) => {
                return (
                    fake_backends(),
                    false,
                    format!("X11 live backend unavailable ({e}); using fakes"),
                    None,
                );
            }
        }
    }
    (
        fake_backends(),
        false,
        "Live backend not yet wired for this OS/session; using fakes".into(),
        None,
    )
}

#[cfg(windows)]
pub fn live_or_fake_backends_with_stats() -> (Backends, bool, String, Option<()>) {
    match (windows_native::WinCapture::connect(), windows_native::WinInput::connect()) {
        (Ok(cap), Ok(inp)) => {
            let b = Backends {
                os_summary: "Windows (GDI capture + SendInput + EnumWindows)".into(),
                capture: Box::new(cap),
                ax: Box::new(fakes::FakeAx),
                input: Box::new(inp),
                probe: Box::new(process::SysinfoProbe),
                ref_driver: None,
            };
            (
                b,
                true,
                "Live Windows backend active (GDI capture + SendInput; Drive mode only)".into(),
                None,
            )
        }
        (Err(e), _) | (_, Err(e)) => (
            fake_backends(),
            false,
            format!("Windows live backend unavailable ({e}); using fakes"),
            None,
        ),
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn live_or_fake_backends_with_stats() -> (Backends, bool, String, Option<()>) {
    (
        fake_backends(),
        false,
        "Live backend not yet wired for this OS/session; using fakes".into(),
        None,
    )
}

/// Starts the global OS-level customizable kill-switch monitor (defaults to M4 / Mouse 8).
pub fn start_global_killswitch(
    kill: Arc<Mutex<KillSwitch>>,
    bind_state: Arc<Mutex<KillBindState>>,
) {
    #[cfg(target_os = "linux")]
    {
        if linux::detect_display_server() == linux::DisplayServer::X11 {
            linux_x11::spawn_killswitch_monitor(kill, bind_state);
        }
    }
    #[cfg(windows)]
    {
        windows_native::spawn_killswitch_monitor(kill, bind_state);
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (kill, bind_state);
    }
}
