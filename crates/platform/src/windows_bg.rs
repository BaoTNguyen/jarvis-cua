//! Windows isolated background session: a private Win32 desktop (`CreateDesktopW`).
//!
//! Apps launched with `STARTUPINFO.lpDesktop` set render on that desktop, which is never shown
//! to the user and has its own window/input state, so the real cursor, keyboard focus and
//! foreground window are never touched.
//!
//! Why this is not `SendInput` + GDI like live mode: both only operate on the *input desktop*
//! (the one the user is looking at). On a hidden desktop we therefore
//! - capture by composing each top-level window with `PrintWindow(PW_RENDERFULLCONTENT)`, and
//! - inject input as window messages (`WM_LBUTTON*`, `WM_CHAR`, `WM_KEYDOWN`, ...).
//!
//! Known limits (documented, not hidden): apps that ignore posted input (some Chromium/Electron
//! builds, UWP apps) need the browser-bridge tier instead; modifier chords (`ctrl+c`) are
//! unreliable because posted messages do not change the async key state; `open` only accepts
//! program names (URL/file handlers would launch on the user's desktop).

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use jarvis_core::backend::{Capture, DisplayInfo, Frame, Input, PlannedEvent};
use jarvis_core::commands::Button;
use jarvis_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use jarvis_core::safety::Mode;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, ScreenToClient, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS, EnumDesktopWindows, HDESK, SetThreadDesktop,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, CREATE_NEW_CONSOLE, CreateProcessW, GetCurrentThreadId, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, ChildWindowFromPointEx, GUITHREADINFO, GetGUIThreadInfo,
    GetSystemMetrics, GetWindowRect, PostMessageW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    SM_CXSCREEN, SM_CYSCREEN, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetWindowPos,
    HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::keys::{Key, parse_key};
use crate::pointer::lerp_path;
use crate::process::SysinfoProbe;
use crate::windows_native::key_to_vk;

const MSG_TIMEOUT_MS: u32 = 500;

// ───────────────────────── worker thread (owns the desktop) ─────────────────────────

struct SendDesk(HDESK);
// SAFETY: an HDESK is a process-wide kernel handle usable from any thread.
unsafe impl Send for SendDesk {}
// SAFETY: as above; the handle value is immutable.
unsafe impl Sync for SendDesk {}

type Job = Box<dyn FnOnce(HDESK) + Send>;

/// All desktop-bound Win32 calls run on one dedicated thread that called `SetThreadDesktop`.
/// (A thread that already owns windows, like the egui UI thread, cannot switch desktops, and
/// GDI/message calls resolve windows against the *calling thread's* desktop.)
pub struct Worker {
    tx: Mutex<Option<Sender<Job>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
    desk: SendDesk,
    pids: Mutex<Vec<u32>>,
    name: String,
}

impl Worker {
    fn start(name: String) -> Result<Arc<Self>, String> {
        // SAFETY: valid NUL-terminated name; default security; full access for this process.
        let desk = unsafe {
            CreateDesktopW(
                PCWSTR(wide(&name).as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x1000_0000, // GENERIC_ALL
                None,
            )
        }
        .map_err(|e| format!("CreateDesktopW failed: {e}"))?;
        let (tx, rx) = channel::<Job>();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let sd = SendDesk(desk);
        let handle = std::thread::Builder::new()
            .name("jarvis-bg-desktop".into())
            .spawn(move || {
                let sd = sd;
                // SAFETY: this thread owns no windows, so it may change desktop.
                let r = unsafe { SetThreadDesktop(sd.0) }.map_err(|e| format!("SetThreadDesktop failed: {e}"));
                let ok = r.is_ok();
                let _ = ready_tx.send(r);
                if !ok {
                    return;
                }
                while let Ok(job) = rx.recv() {
                    job(sd.0);
                }
            })
            .map_err(|e| format!("cannot start desktop worker: {e}"))?;
        ready_rx.recv().map_err(|_| "desktop worker died".to_string())??;
        Ok(Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            handle: Mutex::new(Some(handle)),
            desk: SendDesk(desk),
            pids: Mutex::new(Vec::new()),
            name,
        }))
    }

    /// Runs `f` on the desktop thread and returns its result.
    fn call<R: Send + 'static>(&self, f: impl FnOnce(HDESK) -> R + Send + 'static) -> Result<R, String> {
        let (rtx, rrx) = channel();
        let job: Job = Box::new(move |d| {
            let _ = rtx.send(f(d));
        });
        self.tx
            .lock()
            .map_err(|_| "worker poisoned")?
            .as_ref()
            .ok_or("background session has ended")?
            .send(job)
            .map_err(|_| "background session has ended".to_string())?;
        rrx.recv().map_err(|_| "desktop worker died".to_string())
    }

    /// Kills every process with a window on the desktop plus every process we launched,
    /// stops the worker, and closes the desktop. Idempotent.
    pub fn shutdown(&self) {
        let mut victims = self.call(|d| desktop_window_pids(d)).unwrap_or_default();
        victims.extend(self.pids.lock().map(|p| p.clone()).unwrap_or_default());
        victims.sort_unstable();
        victims.dedup();
        let me = std::process::id();
        for pid in victims.into_iter().filter(|&p| p != me && p != 0) {
            // Only processes we launched or that own a window on OUR private desktop get here.
            if let Some(id) = crate::process::live_identity(pid) {
                let _ = crate::process::kill_if_start_matches(pid, &id.start_time);
            }
        }
        if let Ok(mut tx) = self.tx.lock() {
            tx.take(); // ends the worker loop
        }
        if let Ok(mut h) = self.handle.lock()
            && let Some(h) = h.take()
        {
            let _ = h.join();
        }
        // SAFETY: the worker thread has exited and every process on the desktop was terminated.
        unsafe {
            let _ = CloseDesktop(self.desk.0);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ─────────────────────────────── window helpers ───────────────────────────────

#[derive(Clone)]
struct Top {
    hwnd: isize,
    title: String,
    pid: u32,
    tid: u32,
    rect: [i32; 4], // left, top, right, bottom
}

unsafe extern "system" fn collect_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    // SAFETY: lp is `&mut Vec<Top>` for the duration of EnumDesktopWindows.
    let out = unsafe { &mut *(lp.0 as *mut Vec<Top>) };
    // SAFETY: plain queries on a window handle just handed to us.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() || r.right <= r.left || r.bottom <= r.top {
            return BOOL(1);
        }
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        out.push(Top {
            hwnd: hwnd.0 as isize,
            title: String::from_utf16_lossy(&buf[..n]),
            pid,
            tid,
            rect: [r.left, r.top, r.right, r.bottom],
        });
    }
    BOOL(1)
}

/// Visible top-level windows, topmost first (EnumDesktopWindows order is Z-order).
fn tops(desk: HDESK) -> Vec<Top> {
    let mut out: Vec<Top> = Vec::new();
    // SAFETY: callback only dereferences lp during this call.
    unsafe {
        let _ = EnumDesktopWindows(Some(desk), Some(collect_cb), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

fn desktop_window_pids(desk: HDESK) -> Vec<u32> {
    // Include invisible windows too: a hidden helper window still pins the desktop.
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        // SAFETY: lp is `&mut Vec<u32>` for the duration of the call.
        let out = unsafe { &mut *(lp.0 as *mut Vec<u32>) };
        let mut pid = 0u32;
        // SAFETY: valid hwnd from the enumeration.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        out.push(pid);
        BOOL(1)
    }
    let mut out: Vec<u32> = Vec::new();
    // SAFETY: as above.
    unsafe {
        let _ = EnumDesktopWindows(Some(desk), Some(cb), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

fn screen_size() -> (i32, i32) {
    // SAFETY: no preconditions.
    unsafe { (GetSystemMetrics(SM_CXSCREEN).max(1), GetSystemMetrics(SM_CYSCREEN).max(1)) }
}

// ───────────────────────────────── capture ─────────────────────────────────

pub struct BgCapture {
    worker: Arc<Worker>,
    probe: SysinfoProbe,
}

impl Capture for BgCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        let (w, h) = self.worker.call(|_| screen_size()).unwrap_or((1366, 768));
        vec![DisplayInfo {
            id: 1,
            name: self.worker.name.clone(),
            x: 0.0,
            y: 0.0,
            width: w as f64,
            height: h as f64,
            scale: 1.0,
            primary: true,
        }]
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let list = self.worker.call(tops).unwrap_or_default();
        let top_hwnd = list.first().map(|t| t.hwnd);
        list.into_iter()
            // Untitled windows are helper/IME windows, not something an agent can act on.
            .filter(|t| !t.title.is_empty())
            .filter_map(|t| {
                Some(WindowInfo {
                    owner: TargetBinding { pid: t.pid, start_time: self.probe.start_time(t.pid)? },
                    app_class: crate::process::process_name(t.pid),
                    active: Some(t.hwnd) == top_hwnd,
                    rect: [
                        t.rect[0] as f64,
                        t.rect[1] as f64,
                        (t.rect[2] - t.rect[0]) as f64,
                        (t.rect[3] - t.rect[1]) as f64,
                    ],
                    title: t.title,
                    on_screen: true,
                })
            })
            .collect()
    }

    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let plan = plan.clone();
        self.worker.call(move |desk| grab_desktop(desk, &plan))?
    }
}

/// Composes the desktop bottom-to-top into one canvas via `PrintWindow`.
fn grab_desktop(desk: HDESK, plan: &CapturePlan) -> Result<Frame, String> {
    let (sw, sh) = screen_size();
    let mut canvas = vec![0u8; sw as usize * sh as usize * 4];
    for px in canvas.chunks_exact_mut(4) {
        px.copy_from_slice(&[0x40, 0x30, 0x20, 0xFF]); // desktop backdrop (BGRA)
    }
    let mut list = tops(desk);
    list.reverse(); // bottom -> top
    // SAFETY: standard GDI compose; every handle is released on all paths.
    unsafe {
        let screen = GetDC(None);
        for t in &list {
            let (w, h) = (t.rect[2] - t.rect[0], t.rect[3] - t.rect[1]);
            if w <= 0 || h <= 0 || w > 8192 || h > 8192 {
                continue;
            }
            let mem = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp.into());
            // PW_RENDERFULLCONTENT (2) renders DWM/composited content too.
            let printed = PrintWindow(HWND(t.hwnd as *mut _), mem, PRINT_WINDOW_FLAGS(2)).as_bool();
            if printed {
                let mut bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut buf = vec![0u8; w as usize * h as usize * 4];
                let lines = GetDIBits(mem, bmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
                if lines != 0 {
                    for row in 0..h {
                        let dy = t.rect[1] + row;
                        if dy < 0 || dy >= sh {
                            continue;
                        }
                        for col in 0..w {
                            let dx = t.rect[0] + col;
                            if dx < 0 || dx >= sw {
                                continue;
                            }
                            let s = (row as usize * w as usize + col as usize) * 4;
                            let d = (dy as usize * sw as usize + dx as usize) * 4;
                            canvas[d..d + 3].copy_from_slice(&buf[s..s + 3]);
                        }
                    }
                }
            }
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem);
        }
        ReleaseDC(None, screen);
    }
    // Crop to the requested region (display coordinates == canvas coordinates).
    let x = (plan.region[0].round() as i32).clamp(0, sw - 1);
    let y = (plan.region[1].round() as i32).clamp(0, sh - 1);
    let w = (plan.region[2].round() as i32).clamp(1, sw - x);
    let h = (plan.region[3].round() as i32).clamp(1, sh - y);
    let mut crop = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let start = (row as usize * sw as usize + x as usize) * 4;
        crop.extend_from_slice(&canvas[start..start + w as usize * 4]);
    }
    crate::frame::encode_bgra(&crop, w as u32, h as u32, 4, (x as f64, y as f64), plan.keep.as_deref())
}

// ─────────────────────────────────── input ───────────────────────────────────

pub struct BgInput {
    worker: Arc<Worker>,
    /// Leaf window that last received a click: the default keyboard target.
    focus: Arc<Mutex<Option<isize>>>,
}

fn make_lparam(x: i32, y: i32) -> LPARAM {
    LPARAM((((y & 0xFFFF) << 16) | (x & 0xFFFF)) as isize)
}

fn send_msg(hwnd: isize, msg: u32, w: usize, l: LPARAM) {
    // SAFETY: SendMessageTimeoutW with a bounded timeout never blocks on a hung app.
    unsafe {
        let mut out = 0usize;
        let _ = SendMessageTimeoutW(
            HWND(hwnd as *mut _),
            msg,
            WPARAM(w),
            l,
            SMTO_ABORTIFHUNG,
            MSG_TIMEOUT_MS,
            Some(&mut out),
        );
    }
}

/// Keyboard input must go through the target's message queue (not a synchronous send) so the
/// app's own loop sees it: dialogs turn Enter into their default button in `IsDialogMessage`,
/// and accelerators/TranslateMessage only run for queued messages.
fn post_msg(hwnd: isize, msg: u32, w: usize, l: LPARAM) {
    // SAFETY: PostMessageW never blocks.
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(w), l);
    }
}

/// Deepest child window under a screen point inside top-level `top`, with client coordinates.
fn leaf_at(top: &Top, sx: i32, sy: i32) -> (isize, i32, i32) {
    let mut hwnd = HWND(top.hwnd as *mut _);
    let mut p = POINT { x: sx, y: sy };
    // SAFETY: handle queries only.
    unsafe {
        let _ = ScreenToClient(hwnd, &mut p);
        for _ in 0..16 {
            let child = ChildWindowFromPointEx(hwnd, p, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED);
            if child.0.is_null() || child == hwnd {
                break;
            }
            // Re-express the point in the child's client space.
            let mut q = POINT { x: sx, y: sy };
            let _ = ScreenToClient(child, &mut q);
            hwnd = child;
            p = q;
        }
    }
    (hwnd.0 as isize, p.x, p.y)
}

fn top_at(list: &[Top], sx: i32, sy: i32) -> Option<&Top> {
    list.iter()
        .find(|t| sx >= t.rect[0] && sx < t.rect[2] && sy >= t.rect[1] && sy < t.rect[3])
}

fn mouse_msgs(button: Button, down: bool) -> (u32, usize) {
    match (button, down) {
        (Button::Left, true) => (WM_LBUTTONDOWN, 0x0001),
        (Button::Left, false) => (WM_LBUTTONUP, 0),
        (Button::Right, true) => (WM_RBUTTONDOWN, 0x0002),
        (Button::Right, false) => (WM_RBUTTONUP, 0),
        (Button::Middle, true) => (WM_MBUTTONDOWN, 0x0010),
        (Button::Middle, false) => (WM_MBUTTONUP, 0),
    }
}

/// Keyboard target: the focused child of the topmost window's GUI thread, else the window.
fn keyboard_target(desk: HDESK, _remembered: Option<isize>) -> Option<isize> {
    let list = tops(desk);
    // Skip untitled helper/IME windows: they are often topmost but are never what the user means.
    let top = list.iter().find(|t| !t.title.is_empty()).or(list.first())?;
    let query = |tid: u32| {
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        // SAFETY: valid out-struct with cbSize set.
        unsafe { GetGUIThreadInfo(tid, &mut gti) }.ok().map(|_| gti)
    };
    let mut gti = query(top.tid);
    let want = top.hwnd as usize;
    if gti.is_none_or(|g| g.hwndFocus.0.is_null() || g.hwndActive.0 as usize != want) {
        // Nothing ever activates windows on a non-input desktop, so give the top window focus by
        // briefly sharing its thread's input queue.
        // SAFETY: attach/detach are paired; handles come from the enumeration above.
        unsafe {
            let me = GetCurrentThreadId();
            if AttachThreadInput(me, top.tid, true).as_bool() {
                let h = HWND(top.hwnd as *mut _);
                let _ = SetActiveWindow(h);
                let _ = SetFocus(Some(h));
                let _ = AttachThreadInput(me, top.tid, false);
            }
        }
        gti = query(top.tid);
    }
    Some(match gti {
        Some(g) if !g.hwndFocus.0.is_null() => g.hwndFocus.0 as isize,
        Some(g) if !g.hwndActive.0.is_null() => g.hwndActive.0 as isize,
        _ => top.hwnd,
    })
}

fn vk_for(name: &str) -> Result<u16, String> {
    let key = parse_key(name).ok_or_else(|| format!("unknown key name '{name}'"))?;
    key_to_vk(key).map(|(vk, _)| vk).ok_or_else(|| format!("key '{name}' unavailable on this layout"))
}

impl Input for BgInput {
    fn name(&self) -> &'static str {
        "windows-bg-desktop"
    }

    fn post(&mut self, events: &[PlannedEvent], mode: Mode, _t: Option<TargetBinding>) -> Result<&'static str, String> {
        if !matches!(mode, Mode::Background | Mode::Drive) {
            return Err(format!("background desktop input needs Background mode (got {mode:?})"));
        }
        let focus = self.focus.clone();
        let evs = events.to_vec();
        let worker = self.worker.clone();
        self.worker.call(move |desk| -> Result<(), String> {
            for ev in &evs {
                match ev {
                    PlannedEvent::Move { x, y } => {
                        let list = tops(desk);
                        if let Some(t) = top_at(&list, *x as i32, *y as i32) {
                            let (h, cx, cy) = leaf_at(t, *x as i32, *y as i32);
                            send_msg(h, WM_MOUSEMOVE, 0, make_lparam(cx, cy));
                        }
                    }
                    PlannedEvent::Click { x, y, button, count } => {
                        let list = tops(desk);
                        let t = top_at(&list, *x as i32, *y as i32)
                            .ok_or_else(|| format!("no window at ({x:.0}, {y:.0}) on the background desktop"))?;
                        let (h, cx, cy) = leaf_at(t, *x as i32, *y as i32);
                        let lp = make_lparam(cx, cy);
                        send_msg(h, WM_MOUSEMOVE, 0, lp);
                        for n in 0..(*count).max(1) {
                            let (down, mk) = mouse_msgs(*button, true);
                            let (up, _) = mouse_msgs(*button, false);
                            let down = if n > 0 && *button == Button::Left { WM_LBUTTONDBLCLK } else { down };
                            send_msg(h, down, mk, lp);
                            send_msg(h, up, 0, lp);
                        }
                        *focus.lock().unwrap() = Some(h);
                    }
                    PlannedEvent::Drag { x1, y1, x2, y2 } => {
                        let list = tops(desk);
                        let t = top_at(&list, *x1 as i32, *y1 as i32).ok_or("no window at drag start")?;
                        let (h, cx, cy) = leaf_at(t, *x1 as i32, *y1 as i32);
                        send_msg(h, WM_LBUTTONDOWN, 1, make_lparam(cx, cy));
                        for (px, py) in lerp_path((*x1, *y1), (*x2, *y2), 10) {
                            let (cx, cy) = (cx + (px - x1) as i32, cy + (py - y1) as i32);
                            send_msg(h, WM_MOUSEMOVE, 1, make_lparam(cx, cy));
                        }
                        let (ex, ey) = (cx + (x2 - x1) as i32, cy + (y2 - y1) as i32);
                        send_msg(h, WM_LBUTTONUP, 0, make_lparam(ex, ey));
                    }
                    PlannedEvent::Scroll { x, y, dx, dy } => {
                        let list = tops(desk);
                        if let Some(t) = top_at(&list, *x as i32, *y as i32) {
                            let (h, _, _) = leaf_at(t, *x as i32, *y as i32);
                            let screen = make_lparam(*x as i32, *y as i32);
                            if *dy != 0 {
                                send_msg(h, WM_MOUSEWHEEL, ((*dy as i16 as u16 as usize) << 16), screen);
                            }
                            if *dx != 0 {
                                send_msg(h, WM_MOUSEHWHEEL, ((*dx as i16 as u16 as usize) << 16), screen);
                            }
                        }
                    }
                    PlannedEvent::ScrollHere { .. } => {}
                    PlannedEvent::Type { text } => {
                        let target = keyboard_target(desk, *focus.lock().unwrap())
                            .ok_or("no window to type into on the background desktop")?;
                        for ch in text.chars() {
                            let mut units = [0u16; 2];
                            for &u in ch.encode_utf16(&mut units).iter() {
                                post_msg(target, WM_CHAR, u as usize, LPARAM(1));
                            }
                        }
                    }
                    PlannedEvent::Press { keys } => {
                        let target = keyboard_target(desk, *focus.lock().unwrap())
                            .ok_or("no window to send keys to on the background desktop")?;
                        let vks = keys.iter().map(|k| vk_for(k)).collect::<Result<Vec<_>, _>>()?;
                        for &vk in &vks {
                            post_msg(target, WM_KEYDOWN, vk as usize, LPARAM(1));
                        }
                        // Enter/Tab/Escape also need their character message for console and
                        // edit controls, which read WM_CHAR rather than WM_KEYDOWN.
                        if let [Some(Key::Enter)] = keys.iter().map(|k| parse_key(k)).collect::<Vec<_>>()[..] {
                            post_msg(target, WM_CHAR, 0x0D, LPARAM(1));
                        }
                        for &vk in vks.iter().rev() {
                            post_msg(target, WM_KEYUP, vk as usize, LPARAM(0xC000_0001u32 as isize));
                        }
                    }
                    PlannedEvent::Hold { key } => {
                        if let Some(t) = keyboard_target(desk, *focus.lock().unwrap()) {
                            post_msg(t, WM_KEYDOWN, vk_for(key)? as usize, LPARAM(1));
                        }
                    }
                    PlannedEvent::Release { key } => {
                        if let Some(t) = keyboard_target(desk, *focus.lock().unwrap()) {
                            post_msg(t, WM_KEYUP, vk_for(key)? as usize, LPARAM(0xC000_0001u32 as isize));
                        }
                    }
                    PlannedEvent::Open { target } => {
                        let pid = spawn_on_desktop(&worker.name, target)?;
                        worker.pids.lock().unwrap().push(pid);
                        let _ = crate::lease::record_lease(
                            jarvis_core::background::LeaseKind::Helper,
                            pid,
                            Some(worker.name.clone()),
                            worker.name.clone(),
                        );
                    }
                    PlannedEvent::FocusWindow { query } => {
                        let q = query.to_lowercase();
                        let list = tops(desk);
                        let t = list
                            .iter()
                            .find(|t| t.title.to_lowercase().contains(&q))
                            .ok_or_else(|| format!("no window on the background desktop matches '{query}'"))?;
                        // SAFETY: handle from the enumeration above.
                        unsafe {
                            let _ = SetWindowPos(HWND(t.hwnd as *mut _), Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                        }
                        *focus.lock().unwrap() = None;
                    }
                    PlannedEvent::Stroke { .. } => return Err("stroke is not supported on the background desktop yet".into()),
                    PlannedEvent::WatchRegion { .. } => return Err("watch_region is not supported on the background desktop yet".into()),
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            Ok(())
        })??;
        Ok("windows-bg-desktop")
    }
}

/// Launches a program on the private desktop. Only program names/paths: file and URL handlers
/// go through the shell, which would open on the user's real desktop.
fn spawn_on_desktop(desktop: &str, target: &str) -> Result<u32, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("open target cannot be empty".into());
    }
    if t.starts_with("http://") || t.starts_with("https://") {
        return Err("URLs cannot open on the background desktop (the default browser would use your real desktop); use a browser program name or the CDP browser bridge".into());
    }
    let mut cmd = wide(t);
    let mut desk = wide(&format!("WinSta0\\{desktop}"));
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desk.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: all buffers are NUL-terminated, mutable where required, and outlive the call.
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NEW_CONSOLE,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
    }
    .map_err(|e| format!("cannot launch '{t}' on the background desktop: {e}"))?;
    // SAFETY: handles returned by CreateProcessW.
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

// ───────────────────────────────── session ─────────────────────────────────

/// Owns the desktop; dropping it kills everything on it and removes the desktop.
pub struct DesktopSession {
    worker: Arc<Worker>,
}

impl DesktopSession {
    pub fn name(&self) -> &str {
        &self.worker.name
    }
}

impl Drop for DesktopSession {
    fn drop(&mut self) {
        self.worker.shutdown();
    }
}

/// Creates the desktop and returns `(capture, input, session)`.
pub fn start(session_id: &str) -> Result<(BgCapture, BgInput, DesktopSession), String> {
    let name = format!("jarvis_{}", session_id.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
    let worker = Worker::start(name)?;
    let t0 = Instant::now();
    let _ = t0;
    Ok((
        BgCapture { worker: worker.clone(), probe: SysinfoProbe },
        BgInput { worker: worker.clone(), focus: Arc::new(Mutex::new(None)) },
        DesktopSession { worker },
    ))
}
