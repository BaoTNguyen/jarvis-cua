//! Live input switches: the two sensors Jarvis can use, the microphone (hands-free voice) and the
//! screen. They are plain atomics shared by the capture threads, the Control Panel, the native UI
//! and the MCP client, so a toggle takes effect within one capture tick and never needs a restart.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct InputFlags {
    /// Hands-free voice: microphone capture + VAD + STT. Off = the device is closed.
    pub mic: AtomicBool,
    /// Screen: continuous frames AND every tool that reads the screen (look/snapshot/context).
    pub screen: AtomicBool,
}

impl InputFlags {
    pub fn new(mic: bool, screen: bool) -> Arc<Self> {
        Arc::new(Self { mic: AtomicBool::new(mic), screen: AtomicBool::new(screen) })
    }
    pub fn mic_on(&self) -> bool {
        self.mic.load(Ordering::Relaxed)
    }
    pub fn screen_on(&self) -> bool {
        self.screen.load(Ordering::Relaxed)
    }
    pub fn set(&self, mic: Option<bool>, screen: Option<bool>) {
        if let Some(m) = mic {
            self.mic.store(m, Ordering::Relaxed);
        }
        if let Some(s) = screen {
            self.screen.store(s, Ordering::Relaxed);
        }
    }
}

/// MCP tools that expose what is on screen (pixels, window titles, UI tree). With the screen
/// input off, none of them may reach a model.
pub fn tool_reads_screen(name: &str) -> bool {
    matches!(name, "desktop_look" | "desktop_snapshot" | "desktop_context")
}

const PREFIX: &str = "@@inputs";

/// `@@inputs mic=on screen=off`: how a parent process (the native UI) toggles a running session
/// over its stdin without a restart. Never mistaken for a typed task.
pub fn control_line(mic: Option<bool>, screen: Option<bool>) -> String {
    let mut s = String::from(PREFIX);
    let f = |b: bool| if b { "on" } else { "off" };
    if let Some(m) = mic {
        s.push_str(&format!(" mic={}", f(m)));
    }
    if let Some(v) = screen {
        s.push_str(&format!(" screen={}", f(v)));
    }
    s
}

/// Parses a control line; `None` when the line is not a control line (it is a normal command).
pub fn parse_control(line: &str) -> Option<(Option<bool>, Option<bool>)> {
    let rest = line.trim().strip_prefix(PREFIX)?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let (mut mic, mut screen) = (None, None);
    for kv in rest.split_whitespace() {
        let (k, v) = kv.split_once('=')?;
        let on = match v.to_ascii_lowercase().as_str() {
            "on" | "true" | "1" => true,
            "off" | "false" | "0" => false,
            _ => return None,
        };
        match k {
            "mic" => mic = Some(on),
            "screen" => screen = Some(on),
            _ => return None,
        }
    }
    Some((mic, screen))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_lines_round_trip() {
        for (m, s) in [(Some(true), None), (None, Some(false)), (Some(false), Some(true))] {
            assert_eq!(parse_control(&control_line(m, s)), Some((m, s)));
        }
    }

    #[test]
    fn normal_commands_are_never_control_lines() {
        assert_eq!(parse_control("open notepad"), None);
        assert_eq!(parse_control("@@inputsmic=on"), None);
        assert_eq!(parse_control("@@inputs mic=maybe"), None);
        assert_eq!(parse_control("@@inputs camera=on"), None, "only mic and screen exist");
    }

    #[test]
    fn flags_apply_independently() {
        let f = InputFlags::new(true, true);
        f.set(Some(false), None);
        assert!(!f.mic_on() && f.screen_on());
        f.set(None, Some(false));
        assert!(!f.mic_on() && !f.screen_on());
    }

    #[test]
    fn every_screen_reading_tool_is_gated_and_actions_are_not() {
        for t in ["desktop_look", "desktop_snapshot", "desktop_context"] {
            assert!(tool_reads_screen(t), "{t}");
        }
        for t in ["desktop_act", "desktop_clipboard", "desktop_background"] {
            assert!(!tool_reads_screen(t), "{t}");
        }
    }
}
