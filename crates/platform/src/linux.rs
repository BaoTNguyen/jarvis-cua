//! Linux backend utilities: X11/Wayland session detection, `/proc` process identity,
//! and AT-SPI2 role normalization.

use crate::PlatformInfo;
use jarvis_core::privacy::ProcessProbe;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayServer {
    X11,
    Wayland,
    Headless,
}

pub fn detect_display_server() -> DisplayServer {
    let kind = std::env::var("XDG_SESSION_TYPE")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let has = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty());
    if kind == "wayland" || has("WAYLAND_DISPLAY") {
        DisplayServer::Wayland
    } else if kind == "x11" || has("DISPLAY") {
        DisplayServer::X11
    } else {
        DisplayServer::Headless
    }
}

pub fn detect_info() -> PlatformInfo {
    match detect_display_server() {
        DisplayServer::Wayland => PlatformInfo {
            os: "Linux",
            session: "Wayland".into(),
            capture_backend: "xdg-portal ScreenCast + PipeWire",
            ax_backend: "AT-SPI2 (D-Bus)",
            input_backend: "xdg-portal RemoteDesktop / AT-SPI",
            killswitch_backend: "evdev / GlobalShortcuts",
        },
        DisplayServer::X11 => PlatformInfo {
            os: "Linux",
            session: "X11".into(),
            capture_backend: "XShm / XComposite (x11rb)",
            ax_backend: "AT-SPI2 (D-Bus)",
            input_backend: "XTest / AT-SPI",
            killswitch_backend: "XInput2 / evdev",
        },
        DisplayServer::Headless => PlatformInfo {
            os: "Linux",
            session: "Headless".into(),
            capture_backend: "none",
            ax_backend: "none",
            input_backend: "none",
            killswitch_backend: "none",
        },
    }
}

/// Parses field 22 (`starttime`) from `/proc/<pid>/stat`.
pub fn start_time_from_stat(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

pub struct LinuxProcProbe;

impl ProcessProbe for LinuxProcProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .as_deref()
                .and_then(start_time_from_stat)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            None
        }
    }
}

/// Maps AT-SPI role names to `(normalized_role, is_secure)`.
pub fn normalize_atspi_role(role: &str) -> (&'static str, bool) {
    match role {
        "password text" => ("field", true),
        "push button" | "toggle button" | "button" => ("button", false),
        "text" | "entry" | "editbar" | "terminal" => ("field", false),
        "link" => ("link", false),
        "page tab" => ("tab", false),
        "menu item" | "check menu item" | "radio menu item" => ("menuitem", false),
        "check box" => ("checkbox", false),
        "radio button" => ("radio", false),
        "combo box" => ("combobox", false),
        "slider" | "spin button" => ("slider", false),
        "label" | "static" | "paragraph" | "heading" => ("text", false),
        "image" | "icon" => ("image", false),
        "frame" | "window" | "dialog" => ("window", false),
        _ => ("group", false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_stat_with_parens_in_name() {
        let sample = "4242 (my (app)) S 1 4242 4242 0 -1 4194560 1000 0 0 0 12 3 0 0 20 0 4 0 987654 123456 2000";
        assert_eq!(start_time_from_stat(sample), Some(987654));
        assert_eq!(normalize_atspi_role("password text"), ("field", true));
    }
}
