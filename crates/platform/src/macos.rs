//! macOS backend descriptor (ScreenCaptureKit, AXUIElement, Quartz CGEvent, CGEventTap).

use crate::PlatformInfo;

pub fn detect_info() -> PlatformInfo {
    PlatformInfo {
        os: "macOS",
        session: "Quartz / AppKit".into(),
        capture_backend: "ScreenCaptureKit",
        ax_backend: "AXUIElement (ApplicationServices)",
        input_backend: "CGEventPost / AXUIElement",
        killswitch_backend: "CGEventTap",
    }
}
