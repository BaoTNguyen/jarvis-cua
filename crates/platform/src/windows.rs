//! Windows backend descriptor (Windows.Graphics.Capture, UI Automation, SendInput, Win32 hooks).

use crate::PlatformInfo;

pub fn detect_info() -> PlatformInfo {
    PlatformInfo {
        os: "Windows",
        session: "Win32 / DWM".into(),
        capture_backend: "Windows.Graphics.Capture",
        ax_backend: "UI Automation (COM)",
        input_backend: "SendInput / UIA Patterns",
        killswitch_backend: "WH_KEYBOARD_LL / WH_MOUSE_LL",
    }
}
