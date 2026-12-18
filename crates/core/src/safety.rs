//! Client-side safety invariants: operating modes, Esc×2 kill-switch, and user-takeover arbitration.

use serde::{Deserialize, Serialize};

/// Tag attached to synthetic agent input events so the arbiter ignores them.
pub const EVENT_TAG: i64 = 0x05C7_D1FE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    DryRun,
    Background,
    Drive,
    Guide,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::DryRun => "Dry-Run",
            Mode::Background => "Background",
            Mode::Drive => "Drive",
            Mode::Guide => "Guide",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Mode::DryRun => "Plans actions and logs events; injects nothing.",
            Mode::Background => "Acts via Accessibility APIs inside one app without moving your pointer.",
            Mode::Drive => "Full pointer & keyboard control (requires explicit consent).",
            Mode::Guide => "Read-only teaching overlay: explains and points, never acts.",
        }
    }
}

/// Customizable global kill-switch trigger (any mouse button or keyboard key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KillBinding {
    /// OS mouse button number (Linux X11: 8 = M4/Back, 9 = M5/Forward, 2 = Middle).
    MouseButton { button: u32 },
    /// Single keyboard key press (OS keycode + display name).
    Key { keycode: u32, label: String },
    /// Double-tap keyboard key within 1s (e.g. Esc×2).
    DoubleKey { keycode: u32, label: String },
}

impl Default for KillBinding {
    fn default() -> Self {
        Self::MouseButton { button: 8 } // M4 side button
    }
}

impl KillBinding {
    pub fn label(&self) -> String {
        match self {
            KillBinding::MouseButton { button: 1 } => "M1".into(),
            KillBinding::MouseButton { button: 2 } => "M3 (Middle)".into(),
            KillBinding::MouseButton { button: 3 } => "M2".into(),
            KillBinding::MouseButton { button: 8 } => "M4".into(),
            KillBinding::MouseButton { button: 9 } => "M5".into(),
            KillBinding::MouseButton { button } => format!("Mouse {button}"),
            KillBinding::Key { label, .. } => label.clone(),
            KillBinding::DoubleKey { label, .. } => format!("{label}×2"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KillBindState {
    pub binding: KillBinding,
    pub capturing: bool,
}

#[derive(Debug, Clone)]
pub struct KillSwitch {
    window_s: f64,
    last_escape: Option<f64>,
    reason: Option<String>,
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self::new()
    }
}

impl KillSwitch {
    pub fn new() -> Self {
        Self {
            window_s: 1.0,
            last_escape: None,
            reason: None,
        }
    }

    pub fn stopped(&self) -> bool {
        self.reason.is_some()
    }

    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    pub fn on_escape(&mut self, t: f64) -> bool {
        if let Some(last) = self.last_escape
            && t - last >= 0.0
            && t - last <= self.window_s
        {
            self.trigger("Esc pressed twice");
            self.last_escape = None;
            return true;
        }
        self.last_escape = Some(t);
        false
    }

    pub fn trigger(&mut self, why: &str) {
        if self.reason.is_none() {
            self.reason = Some(why.to_string());
        }
    }

    pub fn reset(&mut self) {
        self.reason = None;
        self.last_escape = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserEventKind {
    KeyDown { escape: bool },
    KeyUp,
    MouseDown,
    MouseUp,
    MouseMove,
    Scroll,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UserEvent {
    pub kind: UserEventKind,
    pub tag: i64,
    pub t: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Ignore,
    Interrupt,
    KillAll,
}

#[derive(Debug, Clone, Default)]
pub struct InputArbiter {
    pub kill: KillSwitch,
    moves: Vec<f64>,
}

impl InputArbiter {
    pub fn new() -> Self {
        Self {
            kill: KillSwitch::new(),
            moves: Vec::new(),
        }
    }

    pub fn observe(&mut self, e: UserEvent, agent_busy: bool) -> Decision {
        if e.tag == EVENT_TAG {
            return Decision::Ignore;
        }
        if let UserEventKind::KeyDown { escape: true } = e.kind {
            if self.kill.on_escape(e.t) {
                return Decision::KillAll;
            }
            return if agent_busy {
                Decision::Interrupt
            } else {
                Decision::Ignore
            };
        }
        if !agent_busy {
            return Decision::Ignore;
        }
        match e.kind {
            UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll => {
                Decision::Interrupt
            }
            UserEventKind::MouseMove => {
                self.moves.retain(|t| e.t - t <= 0.25);
                self.moves.push(e.t);
                if self.moves.len() >= 3 {
                    Decision::Interrupt
                } else {
                    Decision::Ignore
                }
            }
            UserEventKind::KeyUp | UserEventKind::MouseUp => Decision::Ignore,
        }
    }
}

pub fn check_mode(mode: Mode, drive_consent: bool, bound: bool) -> Result<(), String> {
    match mode {
        Mode::DryRun | Mode::Guide => Ok(()),
        Mode::Background if !bound => Err("background mode requires a bound target app".into()),
        Mode::Background => Ok(()),
        Mode::Drive if !drive_consent => Err("drive mode requires explicit user consent".into()),
        Mode::Drive => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_escape_triggers_kill() {
        let mut a = InputArbiter::new();
        let esc = |t| UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 0, t };
        assert_eq!(a.observe(esc(0.0), false), Decision::Ignore);
        assert_eq!(a.observe(esc(0.4), false), Decision::KillAll);
        assert!(a.kill.stopped());
    }

    #[test]
    fn agent_tagged_events_ignored() {
        let mut a = InputArbiter::new();
        let ours = UserEvent { kind: UserEventKind::MouseDown, tag: EVENT_TAG, t: 0.1 };
        assert_eq!(a.observe(ours, true), Decision::Ignore);
    }
}
