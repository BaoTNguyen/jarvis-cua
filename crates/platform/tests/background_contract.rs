//! Background-mode contract, identical on every OS that implements an isolated session:
//!
//! 1. a session starts and reports an isolated display;
//! 2. capture works and sees the app we launch inside it;
//! 3. mouse + keyboard reach that app (`xterm`: type `exit` + Enter; Windows `winver`: Enter closes it);
//! 4. the user's REAL pointer never moves;
//! 5. tearing the session down leaves no processes or display behind.
//!
//! Skipped unless `JARVIS_REQUIRE_BACKGROUND=1` (CI) or the platform can run it. Linux needs
//! `Xvfb` + `xterm`; Windows needs nothing extra (uses `cmd.exe` on a private desktop).

use std::time::{Duration, Instant};

use jarvis_core::backend::{Backends, PlannedEvent};
use jarvis_core::privacy::WindowInfo;
use jarvis_core::safety::Mode;
use jarvis_platform::background::start_background_session;

#[cfg(target_os = "linux")]
const TERMINAL: &str = "xterm";
// A classic dialog: Enter activates its default OK button and closes it. (Console apps are not
// usable here: their window is hosted by Windows Terminal outside the private desktop.)
#[cfg(windows)]
const TERMINAL: &str = "winver";
#[cfg(not(any(windows, target_os = "linux")))]
const TERMINAL: &str = ""; // no isolated-session backend yet: the test returns early

fn required() -> bool {
    std::env::var("JARVIS_REQUIRE_BACKGROUND").is_ok_and(|v| v == "1")
}

/// The user's real pointer position, if this OS lets a test observe it.
fn real_pointer() -> Option<(i32, i32)> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p).ok()? };
        Some((p.x, p.y))
    }
    #[cfg(target_os = "linux")]
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        // The "real" display is whatever $DISPLAY pointed at when the test started (CI: xvfb-run).
        let (conn, n) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[n].root;
        let r = conn.query_pointer(root).ok()?.reply().ok()?;
        Some((r.root_x as i32, r.root_y as i32))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

/// The user's real foreground window (Windows only), to prove background work never steals focus.
fn real_foreground() -> Option<isize> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        Some(unsafe { GetForegroundWindow() }.0 as isize)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn windows_of(b: &Backends) -> Vec<WindowInfo> {
    b.capture.windows()
}

fn wait_for<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

#[test]
fn background_session_contract() {
    if !cfg!(any(windows, target_os = "linux")) {
        eprintln!("[bg-contract] no isolated-session backend on this OS yet; skipped");
        return;
    }
    let pointer_before = real_pointer();
    let foreground_before = real_foreground();
    let (mut b, session) = match start_background_session() {
        Ok(v) => v,
        Err(e) => {
            assert!(!required(), "JARVIS_REQUIRE_BACKGROUND=1 but session failed: {e}");
            eprintln!("[bg-contract] cannot start a session here ({e}); skipped");
            return;
        }
    };
    eprintln!("[bg-contract] {}", session.note);
    let display = session.display.clone();
    assert!(display.is_some(), "an isolated session must name its display/desktop: {}", session.note);

    // 1. Capture sanity on the empty session.
    let displays = b.capture.displays();
    assert_eq!(displays.len(), 1, "isolated session exposes exactly one display: {displays:?}");
    let d = &displays[0];
    let plan = jarvis_core::privacy::CapturePlan {
        region: [d.x, d.y, d.width, d.height],
        keep: None,
        windows: None,
    };
    let empty = b.capture.grab(1, &plan).expect("grab empty session");
    assert!(image::load_from_memory(&empty.jpeg).is_ok(), "frame is a decodable JPEG");
    let before: Vec<u32> = windows_of(&b).iter().map(|w| w.owner.pid).collect();

    // 2. Launch the app inside the session and see its window.
    if let Err(e) = b.input.post(&[PlannedEvent::Open { target: TERMINAL.into() }], Mode::Background, None) {
        assert!(!required(), "JARVIS_REQUIRE_BACKGROUND=1 but cannot launch {TERMINAL}: {e}");
        eprintln!("[bg-contract] test app '{TERMINAL}' unavailable ({e}); skipped");
        return;
    }
    let win = wait_for(Duration::from_secs(10), || {
        windows_of(&b).into_iter().find(|w| !before.contains(&w.owner.pid))
    })
    .expect("launched terminal never appeared in the session's window list");
    eprintln!("[bg-contract] window: {:?} {:?}", win.title, win.rect);
    assert_eq!(
        b.probe.start_time(win.owner.pid),
        Some(win.owner.start_time),
        "window owner binding must match the probe"
    );

    // 3. Capture sees it: the frame changed and is not uniform.
    let with_app = wait_for(Duration::from_secs(5), || {
        let f = b.capture.grab(1, &plan).ok()?;
        (f.jpeg != empty.jpeg).then_some(f)
    })
    .expect("frame never changed after the app opened");
    let img = image::load_from_memory(&with_app.jpeg).unwrap().to_rgb8();
    let (mut lo, mut hi) = (255u8, 0u8);
    for p in img.pixels() {
        lo = lo.min(p.0[1]);
        hi = hi.max(p.0[1]);
    }
    assert!(hi - lo > 30, "frame with a terminal in it should have contrast (lo={lo}, hi={hi})");

    // 4. Input reaches the app: click it, then type `exit` + Enter and it must close.
    let (cx, cy) = (win.rect[0] + win.rect[2] / 2.0, win.rect[1] + win.rect[3] / 2.0);
    b.input
        .post(
            &[
                PlannedEvent::Click { x: cx, y: cy, button: jarvis_core::commands::Button::Left, count: 1 },
                PlannedEvent::Type { text: "exit".into() },
                PlannedEvent::Press { keys: vec!["enter".into()] },
            ],
            Mode::Background,
            None,
        )
        .expect("drive the background app");
    let closed = wait_for(Duration::from_secs(10), || {
        (!windows_of(&b).iter().any(|w| w.owner.pid == win.owner.pid)).then_some(())
    });
    assert!(closed.is_some(), "typing `exit`+Enter did not close the terminal: input did not reach it");

    // 5. The user's real pointer never moved.
    assert_eq!(real_pointer(), pointer_before, "background input must never move the real pointer");
    assert_eq!(real_foreground(), foreground_before, "background work must never steal the real foreground window");

    // 6. Teardown leaves nothing behind: leave a SECOND terminal running and make the session
    //    kill it, and release the display.
    let known: Vec<u32> = windows_of(&b).iter().map(|w| w.owner.pid).collect();
    b.input
        .post(&[PlannedEvent::Open { target: TERMINAL.into() }], Mode::Background, None)
        .expect("open second terminal");
    let second = wait_for(Duration::from_secs(10), || {
        windows_of(&b).into_iter().find(|w| !known.contains(&w.owner.pid))
    })
    .expect("second terminal never appeared");
    let identity = jarvis_platform::process::live_identity(second.owner.pid).expect("second app is alive");
    #[cfg(target_os = "linux")]
    let lock = display.as_deref().map(|d| format!("/tmp/.X{}-lock", d.trim_start_matches(':')));
    drop(b);
    drop(session);
    #[cfg(target_os = "linux")]
    if let Some(lock) = lock {
        assert!(
            wait_for(Duration::from_secs(5), || (!std::path::Path::new(&lock).exists()).then_some(())).is_some(),
            "virtual display lock {lock} still present after teardown"
        );
    }
    let gone = wait_for(Duration::from_secs(10), || {
        match jarvis_platform::process::live_identity(second.owner.pid) {
            None => Some(()),
            Some(l) if l.start_time != identity.start_time => Some(()), // pid reused
            _ => None,
        }
    });
    assert!(gone.is_some(), "app process {} survived session teardown", second.owner.pid);
}
