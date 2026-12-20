//! Backend conformance suite. Every `Backends` the platform can build (fakes everywhere, the live
//! native backend where an interactive desktop exists) must satisfy the same invariants, so a new
//! OS backend is "done" when this file passes unchanged on it.
//!
//! Env switches:
//! - `JARVIS_REQUIRE_LIVE=1`  fail (instead of skip) when no live backend is available (use in CI
//!   jobs that have a desktop session).
//! - `JARVIS_LIVE_INPUT=1`    additionally move the real pointer (never clicks or types).

use jarvis_core::backend::{Backends, Frame, PlannedEvent};
use jarvis_core::privacy::CapturePlan;
use jarvis_core::safety::Mode;
use jarvis_platform::{fake_backends, live_or_fake_backends};

fn env_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1")
}

fn live() -> Option<Backends> {
    let (b, is_live, note) = live_or_fake_backends();
    if is_live {
        eprintln!("[conformance] live backend: {note}");
        Some(b)
    } else {
        assert!(!env_on("JARVIS_REQUIRE_LIVE"), "JARVIS_REQUIRE_LIVE=1 but no live backend: {note}");
        eprintln!("[conformance] no live backend ({note}); live checks skipped");
        None
    }
}

fn full_plan(b: &Backends) -> CapturePlan {
    let d = b.capture.displays().into_iter().find(|d| d.primary).expect("a primary display");
    CapturePlan { region: [d.x, d.y, d.width, d.height], keep: None, windows: None }
}

fn decode(f: &Frame) -> image::RgbImage {
    image::load_from_memory(&f.jpeg).expect("frame is a decodable JPEG").to_rgb8()
}

fn check_displays(b: &Backends) {
    let ds = b.capture.displays();
    assert!(!ds.is_empty(), "at least one display");
    assert_eq!(ds.iter().filter(|d| d.primary).count(), 1, "exactly one primary display");
    let mut ids: Vec<_> = ds.iter().map(|d| d.id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), ds.len(), "display ids unique");
    for d in &ds {
        assert!(d.width > 0.0 && d.height > 0.0 && d.scale > 0.0, "{d:?}");
    }
}

fn check_windows(b: &Backends) {
    for w in b.capture.windows() {
        assert!(w.owner.pid != 0, "{w:?}");
        assert_eq!(
            b.probe.start_time(w.owner.pid),
            Some(w.owner.start_time),
            "window owner binding must match the process probe (FrameGuard relies on it): {w:?}"
        );
        assert!(w.rect[2] > 0.0 && w.rect[3] > 0.0, "{w:?}");
    }
}

fn check_probe(b: &Backends, expect_self: bool) {
    assert_eq!(b.probe.start_time(u32::MAX - 1), None, "unknown pid has no identity");
    if expect_self {
        let me = std::process::id();
        let t = b.probe.start_time(me).expect("own pid is probeable");
        assert_eq!(b.probe.start_time(me), Some(t), "start_time is stable");
    }
}

fn check_capture_geometry(b: &mut Backends) {
    let plan = full_plan(b);
    let f = b.capture.grab(1, &plan).expect("grab");
    let img = decode(&f);
    assert_eq!((img.width(), img.height()), (f.width, f.height));
    assert!(f.width.max(f.height) <= 1280, "frames are bounded to 1280px: {}x{}", f.width, f.height);
    let want = plan.region[2] / plan.region[3];
    let got = f.width as f64 / f.height as f64;
    assert!((want - got).abs() / want < 0.02, "aspect preserved: want {want}, got {got}");

    let zoom = b.capture.grab_zoom(1, &plan, [0.25, 0.25, 0.75, 0.75]).expect("grab_zoom");
    assert!(zoom.width > 0 && zoom.height > 0);
    let zr = zoom.width as f64 / zoom.height as f64;
    assert!((want - zr).abs() / want < 0.05, "zoom keeps aspect: want {want}, got {zr}");
}

/// Privacy invariant: with an empty keep-list nothing from the screen may reach the model.
fn check_privacy_mask(b: &mut Backends) {
    let mut plan = full_plan(b);
    plan.keep = Some(Vec::new());
    let img = decode(&b.capture.grab(1, &plan).expect("masked grab"));
    let max = img.pixels().map(|p| p.0[0].max(p.0[1]).max(p.0[2])).max().unwrap();
    assert!(max < 24, "masked frame must be black, brightest channel was {max}");
}

fn check_input_refuses_non_drive(b: &mut Backends) {
    let ev = [PlannedEvent::Move { x: 5.0, y: 5.0 }];
    for mode in [Mode::DryRun, Mode::Guide] {
        assert!(b.input.post(&ev, mode, None).is_err(), "live input must refuse {mode:?}");
    }
}

fn check_input_rejects_garbage(b: &mut Backends) {
    let bad = [PlannedEvent::Press { keys: vec!["definitely-not-a-key".into()] }];
    assert!(b.input.post(&bad, Mode::Drive, None).is_err(), "unknown key must error, not be dropped");
}

// ───────────────────────────────── tests ─────────────────────────────────

#[test]
fn fake_backends_conform() {
    let mut b = fake_backends();
    check_displays(&b);
    check_windows(&b);
    check_probe(&b, false);
    // Fakes emit a stub JPEG, so decode-based checks do not apply; the planner path does.
    assert!(b.input.post(&[PlannedEvent::Move { x: 1.0, y: 1.0 }], Mode::DryRun, None).is_ok());
    let _ = &mut b;
}

#[test]
fn live_backend_conforms() {
    let Some(mut b) = live() else { return };
    check_displays(&b);
    check_windows(&b);
    check_probe(&b, true);
    check_capture_geometry(&mut b);
    check_privacy_mask(&mut b);
    check_input_refuses_non_drive(&mut b);
    check_input_rejects_garbage(&mut b);
}

#[test]
fn live_pointer_moves_when_driven() {
    if !env_on("JARVIS_LIVE_INPUT") {
        eprintln!("[conformance] JARVIS_LIVE_INPUT!=1; pointer test skipped");
        return;
    }
    let Some(mut b) = live() else { return };
    let d = b.capture.displays().into_iter().find(|d| d.primary).unwrap();
    let (tx, ty) = (d.x + d.width / 2.0, d.y + d.height / 2.0);
    b.input
        .post(&[PlannedEvent::Move { x: tx, y: ty }], Mode::Drive, None)
        .expect("drive move");
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p).unwrap() };
        assert!(
            (p.x as f64 - tx).abs() <= 2.0 && (p.y as f64 - ty).abs() <= 2.0,
            "cursor at ({}, {}), wanted ({tx}, {ty})",
            p.x,
            p.y
        );
    }
}
