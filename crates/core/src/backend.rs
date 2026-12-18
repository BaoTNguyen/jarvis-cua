//! Cross-platform OS seams (`Capture`, `Accessibility`, `Input`, `ProcessProbe`)
//! plus deterministic fakes so every test and dry-run works on any OS.

use crate::commands::{Button, Command};
use crate::privacy::{AxElement, AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::refs::Snapshot;
use crate::safety::Mode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub primary: bool,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub owner: Option<TargetBinding>,
}

#[derive(Debug, Clone, Copy)]
pub struct Mapping {
    pub region: [f64; 4],
    pub frame: [u32; 2],
}

impl Mapping {
    pub fn to_screen(&self, fx: i64, fy: i64) -> (f64, f64) {
        let fw = self.frame[0].max(1) as f64;
        let fh = self.frame[1].max(1) as f64;
        let cx = (fx as f64).clamp(0.0, (fw - 1.0).max(0.0));
        let cy = (fy as f64).clamp(0.0, (fh - 1.0).max(0.0));
        let sx = self.region[0] + (cx / fw) * self.region[2];
        let sy = self.region[1] + (cy / fh) * self.region[3];
        (sx, sy)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlannedEvent {
    Move { x: f64, y: f64 },
    Click { x: f64, y: f64, button: Button, count: u32 },
    Drag { x1: f64, y1: f64, x2: f64, y2: f64 },
    Stroke { points: Vec<(f64, f64)> },
    WatchRegion { x1: f64, y1: f64, x2: f64, y2: f64, key: String, duration_ms: u64 },
    Scroll { x: f64, y: f64, dx: i64, dy: i64 },
    ScrollHere { dx: i64, dy: i64 },
    Type { text: String },
    Press { keys: Vec<String> },
    Hold { key: String },
    Release { key: String },
    Open { target: String },
    FocusWindow { query: String },
}

pub fn plan_events(cmd: &Command, m: &Mapping) -> Vec<PlannedEvent> {
    match cmd {
        Command::Move { x, y } => {
            let (sx, sy) = m.to_screen(*x, *y);
            vec![PlannedEvent::Move { x: sx, y: sy }]
        }
        Command::Click { x, y, button, count } => {
            let (sx, sy) = m.to_screen(*x, *y);
            vec![PlannedEvent::Click { x: sx, y: sy, button: *button, count: *count }]
        }
        Command::Double { x, y } => {
            let (sx, sy) = m.to_screen(*x, *y);
            vec![PlannedEvent::Click { x: sx, y: sy, button: Button::Left, count: 2 }]
        }
        Command::Drag { x1, y1, x2, y2 } => {
            let (sx1, sy1) = m.to_screen(*x1, *y1);
            let (sx2, sy2) = m.to_screen(*x2, *y2);
            vec![PlannedEvent::Drag { x1: sx1, y1: sy1, x2: sx2, y2: sy2 }]
        }
        Command::Stroke { points } => {
            let mapped = points.iter().map(|&(x, y)| m.to_screen(x, y)).collect();
            vec![PlannedEvent::Stroke { points: mapped }]
        }
        Command::WatchRegion { x1, y1, x2, y2, key, duration_ms } => {
            let (sx1, sy1) = m.to_screen(*x1, *y1);
            let (sx2, sy2) = m.to_screen(*x2, *y2);
            vec![PlannedEvent::WatchRegion {
                x1: sx1.min(sx2),
                y1: sy1.min(sy2),
                x2: sx1.max(sx2),
                y2: sy1.max(sy2),
                key: key.clone(),
                duration_ms: *duration_ms,
            }]
        }
        Command::Scroll { x, y, dx, dy } => {
            let (sx, sy) = m.to_screen(*x, *y);
            vec![PlannedEvent::Scroll { x: sx, y: sy, dx: *dx, dy: *dy }]
        }
        Command::Type { text } => vec![PlannedEvent::Type { text: text.clone() }],
        Command::Press { keys } => vec![PlannedEvent::Press { keys: keys.clone() }],
        Command::Hold { key } => vec![PlannedEvent::Hold { key: key.clone() }],
        Command::Release { key } => vec![PlannedEvent::Release { key: key.clone() }],
        Command::Open { target } => vec![PlannedEvent::Open { target: target.clone() }],
        Command::FocusWindow { query } => vec![PlannedEvent::FocusWindow { query: query.clone() }],
        _ => Vec::new(),
    }
}

pub trait Capture: Send {
    fn displays(&self) -> Vec<DisplayInfo>;
    fn windows(&self) -> Vec<WindowInfo>;
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;

    /// Full-resolution zoomed crop of a normalized sub-rectangle `[nx1, ny1, nx2, ny2]`
    /// inside the display (Optimus `look` zoom pattern). Defaults to full `grab`.
    fn grab_zoom(
        &mut self,
        display: u32,
        plan: &CapturePlan,
        _norm_rect: [f64; 4],
    ) -> Result<Frame, String> {
        self.grab(display, plan)
    }
}

pub trait Accessibility: Send {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String>;
}

pub trait Input: Send {
    fn name(&self) -> &'static str;
    fn post(&mut self, events: &[PlannedEvent], mode: Mode, target: Option<TargetBinding>) -> Result<&'static str, String>;
}

/// Cross-platform semantic accessibility snapshot & ref-action driver
/// (Linux AT-SPI2 via `zbus`, macOS AXUIElement, Windows UI Automation).
pub trait RefDriver: Send {
    fn snapshot(&mut self, app_query: Option<&str>, interactive_only: bool) -> Result<Snapshot, String>;
    fn invoke_action(&mut self, address: &str) -> Result<bool, String>;
    fn set_text(&mut self, address: &str, text: &str) -> Result<bool, String>;
}

pub struct Backends {
    pub os_summary: String,
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility>,
    pub input: Box<dyn Input>,
    pub probe: Box<dyn ProcessProbe>,
    pub ref_driver: Option<Box<dyn RefDriver>>,
}

/// Deterministic in-memory fakes for safe dry-run & cross-OS testing.
pub mod fakes {
    use super::*;

    pub const FAKE_TARGET: TargetBinding = TargetBinding { pid: 4242, start_time: 1 };

    pub struct FakeCapture;
    impl Capture for FakeCapture {
        fn displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                id: 1,
                name: "Virtual Display 1".into(),
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
                primary: true,
            }]
        }

        fn windows(&self) -> Vec<WindowInfo> {
            vec![WindowInfo {
                owner: FAKE_TARGET,
                title: "Virtual Window".into(),
                app_class: Some("virtual".into()),
                active: true,
                rect: [120.0, 100.0, 960.0, 640.0],
                on_screen: true,
            }]
        }

        fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            Ok(Frame {
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 1280,
                height: 720,
                owner: plan.keep.as_ref().map(|_| FAKE_TARGET),
            })
        }
    }

    pub struct FakeAx;
    impl Accessibility for FakeAx {
        fn tree(&mut self, target: TargetBinding, _region: [f64; 4], _frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
            Ok(vec![
                AxNode {
                    role: "field".into(),
                    title: Some("Search".into()),
                    enabled: true,
                    owner: Some(target),
                    rect: [40, 40, 320, 32],
                    ..Default::default()
                },
                AxNode {
                    role: "button".into(),
                    title: Some("Submit".into()),
                    enabled: true,
                    owner: Some(target),
                    rect: [380, 40, 100, 32],
                    ..Default::default()
                },
            ])
        }

        fn act(&mut self, _target: TargetBinding, _element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
            Ok(match action {
                AxAction::Press => "fake-ax-press",
                AxAction::Focus => "fake-ax-focus",
                AxAction::Insert(_) => "fake-ax-insert",
            })
        }
    }

    pub struct FakeInput;
    impl Input for FakeInput {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn post(&mut self, _events: &[PlannedEvent], _mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
            Ok("fake-input")
        }
    }

    pub struct FakeProbe;
    impl ProcessProbe for FakeProbe {
        fn start_time(&self, pid: u32) -> Option<u64> {
            (pid == FAKE_TARGET.pid).then_some(FAKE_TARGET.start_time)
        }
    }

    pub fn backends(os_summary: impl Into<String>) -> Backends {
        Backends {
            os_summary: os_summary.into(),
            capture: Box::new(FakeCapture),
            ax: Box::new(FakeAx),
            input: Box::new(FakeInput),
            probe: Box::new(FakeProbe),
            ref_driver: None,
        }
    }
}
