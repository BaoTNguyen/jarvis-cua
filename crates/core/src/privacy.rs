//! Fail-closed privacy guards for screen capture and accessibility trees.

use serde::{Deserialize, Serialize};

pub const CROP_PADDING_PT: f64 = 8.0;
pub const MAX_ELEMENTS: usize = 150;

const CONTROLS: [&str; 11] = [
    "button", "field", "link", "tab", "menuitem", "cell", "row",
    "checkbox", "radio", "combobox", "slider",
];
const CONTENT: [&str; 2] = ["text", "image"];

/// Pins an app instance by PID + OS process start time to prevent PID-reuse spoofing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetBinding {
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureScope {
    FullScreen { display: u32 },
    Private { display: u32, binding: TargetBinding, name: String },
}

impl CaptureScope {
    pub fn binding(&self) -> Option<TargetBinding> {
        match self {
            CaptureScope::Private { binding, .. } => Some(*binding),
            CaptureScope::FullScreen { .. } => None,
        }
    }

    pub fn display(&self) -> u32 {
        match self {
            CaptureScope::FullScreen { display } | CaptureScope::Private { display, .. } => *display,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub owner: TargetBinding,
    pub title: String,
    pub app_class: Option<String>,
    pub active: bool,
    pub rect: [f64; 4],
    pub on_screen: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CapturePlan {
    pub region: [f64; 4],
    pub keep: Option<Vec<[f64; 4]>>,
    pub windows: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureRefusal {
    NoTargetWindow,
}

fn intersect(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = (a[0] + a[2]).min(b[0] + b[2]);
    let y2 = (a[1] + a[3]).min(b[1] + b[3]);
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2 - x1, y2 - y1])
}

pub fn plan_capture(
    scope: &CaptureScope,
    display_bounds: [f64; 4],
    windows: &[WindowInfo],
) -> Result<CapturePlan, CaptureRefusal> {
    let binding = match scope {
        CaptureScope::FullScreen { .. } => {
            return Ok(CapturePlan {
                region: display_bounds,
                keep: None,
                windows: None,
            });
        }
        CaptureScope::Private { binding, .. } => *binding,
    };

    let mine: Vec<[f64; 4]> = windows
        .iter()
        .filter(|w| w.owner == binding && w.on_screen && w.rect[2] > 0.0 && w.rect[3] > 0.0)
        .filter_map(|w| intersect(w.rect, display_bounds))
        .collect();

    if mine.is_empty() {
        return Err(CaptureRefusal::NoTargetWindow);
    }

    let (mut x1, mut y1, mut x2, mut y2) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for r in &mine {
        x1 = x1.min(r[0]);
        y1 = y1.min(r[1]);
        x2 = x2.max(r[0] + r[2]);
        y2 = y2.max(r[1] + r[3]);
    }
    let p = CROP_PADDING_PT;
    let region = intersect([x1 - p, y1 - p, x2 - x1 + 2.0 * p, y2 - y1 + 2.0 * p], display_bounds)
        .ok_or(CaptureRefusal::NoTargetWindow)?;

    Ok(CapturePlan {
        region,
        windows: Some(mine.len() as u32),
        keep: Some(mine),
    })
}

pub trait ProcessProbe: Send + Sync {
    fn start_time(&self, pid: u32) -> Option<u64>;
}

/// Latches permanently if a Private-mode frame originates from another process
/// or if the bound process exits / has its PID reused.
#[derive(Debug, Clone)]
pub struct FrameGuard {
    binding: Option<TargetBinding>,
    tripped: Option<String>,
}

impl FrameGuard {
    pub fn new(scope: &CaptureScope) -> Self {
        Self {
            binding: scope.binding(),
            tripped: None,
        }
    }

    pub fn tripped(&self) -> Option<&str> {
        self.tripped.as_deref()
    }

    pub fn allow(&mut self, owner: Option<TargetBinding>, probe: &dyn ProcessProbe) -> bool {
        if self.tripped.is_some() {
            return false;
        }
        let Some(binding) = self.binding else {
            return true;
        };
        let why = if owner != Some(binding) {
            Some("frame not from bound target")
        } else if probe.start_time(binding.pid) != Some(binding.start_time) {
            Some("target exited or PID was reused")
        } else {
            None
        };
        if let Some(why) = why {
            self.tripped = Some(why.to_string());
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AxNode {
    pub role: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub placeholder: Option<String>,
    pub id: Option<String>,
    pub value: Option<String>,
    pub enabled: bool,
    pub secure: bool,
    pub owner: Option<TargetBinding>,
    pub rect: [i64; 4],
    pub children: Vec<AxNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxElement {
    pub n: u32,
    pub role: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub value: Option<String>,
    pub enabled: bool,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

/// Builds a numbered element table for the bound target, dropping foreign
/// processes, offscreen elements, and secure (password) subtrees.
pub fn element_table(roots: &[AxNode], binding: TargetBinding, frame: [u32; 2]) -> (Vec<AxElement>, bool) {
    let mut found: Vec<(u8, &AxNode)> = Vec::new();
    fn walk<'a>(n: &'a AxNode, binding: TargetBinding, frame: [u32; 2], out: &mut Vec<(u8, &'a AxNode)>) {
        if n.secure || n.owner != Some(binding) {
            return;
        }
        let (cx, cy) = (n.rect[0] + n.rect[2] / 2, n.rect[1] + n.rect[3] / 2);
        let inside = cx >= 0 && cy >= 0 && cx < frame[0] as i64 && cy < frame[1] as i64;
        let group = if CONTROLS.contains(&n.role.as_str()) {
            Some(if n.enabled { 0 } else { 1 })
        } else if CONTENT.contains(&n.role.as_str()) {
            Some(2)
        } else {
            None
        };
        if let (Some(g), true) = (group, inside) {
            out.push((g, n));
        }
        for c in &n.children {
            walk(c, binding, frame, out);
        }
    }
    for r in roots {
        walk(r, binding, frame, &mut found);
    }
    found.sort_by_key(|(g, n)| (*g, n.rect[1], n.rect[0]));
    let truncated = found.len() > MAX_ELEMENTS;
    let table = found
        .into_iter()
        .take(MAX_ELEMENTS)
        .enumerate()
        .map(|(i, (_, n))| AxElement {
            n: i as u32 + 1,
            role: n.role.clone(),
            title: n.title.clone(),
            label: n.label.clone(),
            value: n.value.clone(),
            enabled: n.enabled,
            x: n.rect[0],
            y: n.rect[1],
            w: n.rect[2],
            h: n.rect[3],
        })
        .collect();
    (table, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedProbe(Option<u64>);
    impl ProcessProbe for FixedProbe {
        fn start_time(&self, _: u32) -> Option<u64> {
            self.0
        }
    }

    #[test]
    fn frame_guard_latches_on_pid_reuse() {
        let target = TargetBinding { pid: 42, start_time: 100 };
        let scope = CaptureScope::Private { display: 1, binding: target, name: "App".into() };
        let mut guard = FrameGuard::new(&scope);
        assert!(guard.allow(Some(target), &FixedProbe(Some(100))));
        assert!(!guard.allow(Some(target), &FixedProbe(Some(200))));
        assert!(!guard.allow(Some(target), &FixedProbe(Some(100))));
    }

    #[test]
    fn password_subtrees_are_pruned() {
        let target = TargetBinding { pid: 1, start_time: 1 };
        let mut pw = AxNode {
            role: "field".into(),
            title: Some("Password".into()),
            enabled: true,
            secure: true,
            owner: Some(target),
            rect: [10, 10, 100, 20],
            ..Default::default()
        };
        pw.children.push(AxNode {
            role: "text".into(),
            title: Some("secret".into()),
            enabled: true,
            owner: Some(target),
            rect: [10, 10, 50, 10],
            ..Default::default()
        });
        let btn = AxNode {
            role: "button".into(),
            title: Some("Sign In".into()),
            enabled: true,
            owner: Some(target),
            rect: [10, 50, 80, 25],
            ..Default::default()
        };
        let (table, _) = element_table(&[pw, btn], target, [400, 300]);
        assert_eq!(table.len(), 1);
        assert_eq!(table[0].title.as_deref(), Some("Sign In"));
    }
}
