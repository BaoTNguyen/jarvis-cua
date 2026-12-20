//! Native Windows backend: GDI screen capture + `EnumWindows`, `SendInput` mouse/keyboard,
//! and a polling global kill-switch. Compiled only on Windows; every shared decision (key names,
//! pointer math, frame encoding, process identity) lives in portable modules.
//!
//! Scope: Drive mode on the user's real desktop. Isolated Background mode (`CreateDesktopW`)
//! and UI Automation refs are not implemented yet; the input backend refuses Background mode
//! instead of silently driving the user's foreground.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use jarvis_core::backend::{Capture, DisplayInfo, Frame, Input, PlannedEvent};
use jarvis_core::commands::Button;
use jarvis_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use jarvis_core::safety::{KillBindState, KillBinding, KillSwitch, Mode};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetDIBits, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
    VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME,
    VK_LEFT, VK_LWIN, VK_MBUTTON, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP, VK_XBUTTON1, VK_XBUTTON2, VkKeyScanW, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC_EX,
    MapVirtualKeyW,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    BringWindowToTop, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow, SetProcessDPIAware,
    ShowWindow, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR};

const TRUE: BOOL = BOOL(1);

use crate::frame::encode_bgra;
use crate::keys::{Key, parse_key};
use crate::pointer::{is_user_takeover, lerp_path, to_absolute_65535};
use crate::process::{SysinfoProbe, process_name};

/// Makes this process DPI-aware so every coordinate we see and emit is a physical pixel.
/// Idempotent; call before any capture or input.
pub fn enable_dpi_awareness() {
    // SAFETY: plain Win32 call with no arguments.
    unsafe {
        let _ = SetProcessDPIAware();
    }
}

fn virtual_desktop() -> (i32, i32, i32, i32) {
    // SAFETY: GetSystemMetrics has no preconditions.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ─────────────────────────────── Capture ───────────────────────────────

pub struct WinCapture {
    probe: SysinfoProbe,
}

impl WinCapture {
    pub fn connect() -> Result<Self, String> {
        enable_dpi_awareness();
        let c = Self { probe: SysinfoProbe };
        if c.displays().is_empty() {
            return Err("no monitors found (is this a non-interactive session?)".into());
        }
        Ok(c)
    }
}

unsafe extern "system" fn monitor_cb(m: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
    // SAFETY: lp is the `&mut Vec<DisplayInfo>` passed by `displays()` for the duration of the call.
    let out = unsafe { &mut *(lp.0 as *mut Vec<DisplayInfo>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: cbSize is set; MONITORINFOEXW begins with a MONITORINFO.
    if unsafe { GetMonitorInfoW(m, &mut info as *mut _ as *mut MONITORINFO) }.as_bool() {
        let r = info.monitorInfo.rcMonitor;
        let name_len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        out.push(DisplayInfo {
            id: out.len() as u32 + 1,
            name: String::from_utf16_lossy(&info.szDevice[..name_len]),
            x: r.left as f64,
            y: r.top as f64,
            width: (r.right - r.left) as f64,
            height: (r.bottom - r.top) as f64,
            scale: 1.0,
            primary: info.monitorInfo.dwFlags & 1 != 0,
        });
    }
    TRUE
}

struct RawWindow {
    hwnd: HWND,
    title: String,
    pid: u32,
    rect: [f64; 4],
    active: bool,
}

unsafe extern "system" fn window_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    // SAFETY: lp is the `&mut Vec<RawWindow>` passed by `list_windows()`.
    let out = unsafe { &mut *(lp.0 as *mut Vec<RawWindow>) };
    // SAFETY: all calls below take a valid HWND from EnumWindows and plain out-params.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return TRUE;
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return TRUE;
        }
        // Skip cloaked windows (UWP ghosts, windows on other virtual desktops).
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return TRUE;
        }
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        if n == 0 {
            return TRUE;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() || r.right <= r.left || r.bottom <= r.top {
            return TRUE;
        }
        out.push(RawWindow {
            hwnd,
            title: String::from_utf16_lossy(&buf[..n]),
            pid,
            rect: [
                r.left as f64,
                r.top as f64,
                (r.right - r.left) as f64,
                (r.bottom - r.top) as f64,
            ],
            active: hwnd == GetForegroundWindow(),
        });
    }
    TRUE
}

fn list_windows() -> Vec<RawWindow> {
    let mut out: Vec<RawWindow> = Vec::new();
    // SAFETY: the callback only dereferences `lp` while this call is running.
    unsafe {
        let _ = EnumWindows(Some(window_cb), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

impl Capture for WinCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        let mut out: Vec<DisplayInfo> = Vec::new();
        // SAFETY: callback only dereferences `lp` during this call.
        unsafe {
            let _ = EnumDisplayMonitors(None, None, Some(monitor_cb), LPARAM(&mut out as *mut _ as isize));
        }
        out
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let mut starts: HashMap<u32, Option<u64>> = HashMap::new();
        list_windows()
            .into_iter()
            .filter_map(|w| {
                let start = *starts.entry(w.pid).or_insert_with(|| self.probe.start_time(w.pid));
                Some(WindowInfo {
                    owner: TargetBinding { pid: w.pid, start_time: start? },
                    title: w.title,
                    app_class: process_name(w.pid),
                    active: w.active,
                    rect: w.rect,
                    on_screen: true,
                })
            })
            .collect()
    }

    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let (vx, vy, vw, vh) = virtual_desktop();
        let x = (plan.region[0].round() as i32).clamp(vx, vx + vw - 1);
        let y = (plan.region[1].round() as i32).clamp(vy, vy + vh - 1);
        let w = (plan.region[2].round() as i32).clamp(1, vx + vw - x);
        let h = (plan.region[3].round() as i32).clamp(1, vy + vh - y);

        let mut buf = vec![0u8; w as usize * h as usize * 4];
        // SAFETY: standard GDI screen-capture sequence; every handle is released on all paths below.
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err("GetDC failed (no interactive desktop?)".into());
            }
            let mem = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp.into());
            let blt = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY | CAPTUREBLT);
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let lines = GetDIBits(mem, bmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            blt.map_err(|e| format!("BitBlt failed: {e}"))?;
            if lines == 0 {
                return Err("GetDIBits returned no scanlines".into());
            }
        }
        encode_bgra(&buf, w as u32, h as u32, 4, (x as f64, y as f64), plan.keep.as_deref())
    }

    fn grab_zoom(&mut self, display: u32, plan: &CapturePlan, norm: [f64; 4]) -> Result<Frame, String> {
        let [nx1, ny1, nx2, ny2] = norm;
        let (x1, y1) = (nx1.clamp(0.0, 0.95), ny1.clamp(0.0, 0.95));
        let (x2, y2) = (nx2.clamp(x1 + 0.05, 1.0), ny2.clamp(y1 + 0.05, 1.0));
        let zoomed = CapturePlan {
            region: [
                plan.region[0] + x1 * plan.region[2],
                plan.region[1] + y1 * plan.region[3],
                (x2 - x1) * plan.region[2],
                (y2 - y1) * plan.region[3],
            ],
            keep: plan.keep.clone(),
            windows: plan.windows,
        };
        self.grab(display, &zoomed)
    }
}

// ───────────────────────── window-switch takeover guard ─────────────────────────

/// True while (and shortly after) this process injects input, so its own Alt+Tab / Win presses
/// are never mistaken for the user switching windows.
static AGENT_ACTIVE_UNTIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Set by the monitor when the *user* pressed Alt+Tab or the Windows key; consumed by the next post.
static USER_SWITCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SWITCH_MONITOR: std::sync::OnceLock<()> = std::sync::OnceLock::new();

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Pure: does this key state look like the user switching windows? Alt+Tab (Tab pressed while Alt
/// is held) or the Windows key (Start menu, Win+Tab, Win+number all move focus).
pub fn is_switch_gesture(alt_down: bool, tab_pressed: bool, win_pressed: bool) -> bool {
    (alt_down && tab_pressed) || win_pressed
}

/// Marks that the agent is injecting input now and for a short grace period afterwards (key state
/// reads lag the injected events slightly).
fn agent_is_sending() {
    AGENT_ACTIVE_UNTIL_MS.store(now_ms() + 250, std::sync::atomic::Ordering::Relaxed);
}

/// Records a user window switch unless the agent itself was just sending input.
fn note_switch_gesture(at_ms: u64) {
    if at_ms >= AGENT_ACTIVE_UNTIL_MS.load(std::sync::atomic::Ordering::Relaxed) {
        USER_SWITCHED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Consumes a pending user window switch (reported once, so control is handed back once).
fn take_user_switch() -> bool {
    USER_SWITCHED.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// Starts (once per process) a 100 Hz poll of Alt+Tab / Windows-key presses.
fn ensure_switch_monitor() {
    SWITCH_MONITOR.get_or_init(|| {
        thread::spawn(|| {
            let (mut tab_prev, mut lwin_prev, mut rwin_prev) = (false, false, false);
            loop {
                thread::sleep(Duration::from_millis(10));
                let (tab, lwin, rwin, alt) = (key_down(0x09), key_down(0x5B), key_down(0x5C), key_down(VK_MENU.0));
                let gesture = is_switch_gesture(alt, tab && !tab_prev, (lwin && !lwin_prev) || (rwin && !rwin_prev));
                (tab_prev, lwin_prev, rwin_prev) = (tab, lwin, rwin);
                if gesture {
                    note_switch_gesture(now_ms());
                }
            }
        });
    });
}

// ──────────────────────────────── Input ────────────────────────────────

const TAKEOVER_PX: i32 = 12;

pub struct WinInput {
    last_agent_pointer: Option<(i32, i32, Instant)>,
}

fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    // SAFETY: valid out-pointer.
    unsafe { GetCursorPos(&mut p).ok()? };
    Some((p.x, p.y))
}

fn send(inputs: &[INPUT]) -> Result<(), String> {
    // SAFETY: slice of fully-initialised INPUT structs.
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err("SendInput was blocked (is the target window running as administrator? UIPI blocks input to elevated windows)".into())
    }
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

/// Maps a portable [`Key`] to `(virtual-key, is_extended)`.
pub fn key_to_vk(key: Key) -> Option<(u16, bool)> {
    Some(match key {
        Key::Enter => (VK_RETURN.0, false),
        Key::Tab => (VK_TAB.0, false),
        Key::Escape => (VK_ESCAPE.0, false),
        Key::Backspace => (VK_BACK.0, false),
        Key::Delete => (VK_DELETE.0, true),
        Key::Space => (VK_SPACE.0, false),
        Key::Left => (VK_LEFT.0, true),
        Key::Up => (VK_UP.0, true),
        Key::Right => (VK_RIGHT.0, true),
        Key::Down => (VK_DOWN.0, true),
        Key::Home => (VK_HOME.0, true),
        Key::End => (VK_END.0, true),
        Key::PageUp => (VK_PRIOR.0, true),
        Key::PageDown => (VK_NEXT.0, true),
        Key::Ctrl => (VK_CONTROL.0, false),
        Key::Shift => (VK_SHIFT.0, false),
        Key::Alt => (VK_MENU.0, false),
        Key::Super => (VK_LWIN.0, true),
        Key::F(n) if (1..=24).contains(&n) => (VK_F1.0 + (n as u16 - 1), false),
        Key::F(_) => return None,
        Key::Char(c) => {
            let mut units = [0u16; 2];
            let u = c.encode_utf16(&mut units);
            if u.len() != 1 {
                return None;
            }
            // SAFETY: pure lookup against the active keyboard layout.
            let r = unsafe { VkKeyScanW(u[0]) };
            if r == -1 {
                return None;
            }
            ((r & 0xff) as u16, false)
        }
    })
}

/// Hardware scan code for a virtual key on the active layout, plus whether it is an extended
/// (`E0`-prefixed) key such as the arrows, Home/End, PageUp/PageDown and Delete.
pub fn scan_for(vk: u16) -> Option<(u16, bool)> {
    // SAFETY: pure lookup against the active keyboard layout.
    let r = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
    if r & 0xFF == 0 {
        return None;
    }
    Some(((r & 0xFF) as u16, (r >> 8) & 0xFF == 0xE0))
}

/// A key press/release the way a physical keyboard delivers it: with a hardware scan code.
/// Browsers derive `KeyboardEvent.code` from the scan code, and many web apps (e.g. games) match
/// on `e.code == "ArrowDown"`: a virtual-key-only event gives them an empty `code`, so the key
/// is silently ignored even though shortcuts such as Ctrl+T (which use the virtual key) work.
fn key_event(vk: u16, extended: bool, down: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    match scan_for(vk) {
        Some((scan, ext)) => {
            flags |= KEYEVENTF_SCANCODE;
            if ext || extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            key_input(vk, scan, flags)
        }
        // No scan code on this layout: fall back to a virtual-key-only event.
        None => {
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            key_input(vk, 0, flags)
        }
    }
}

fn resolve_key(name: &str) -> Result<(u16, bool), String> {
    let key = parse_key(name).ok_or_else(|| format!("unknown key name '{name}'"))?;
    key_to_vk(key).ok_or_else(|| format!("key '{name}' is not available on this keyboard layout"))
}

impl WinInput {
    pub fn connect() -> Result<Self, String> {
        enable_dpi_awareness();
        cursor_pos().ok_or("cannot read cursor position (no interactive desktop?)")?;
        ensure_switch_monitor();
        Ok(Self { last_agent_pointer: None })
    }

    fn check_user_takeover(&mut self) -> Result<(), String> {
        if take_user_switch() {
            self.last_agent_pointer = None;
            return Err("USER_TAKEOVER: you switched windows (Alt+Tab / Windows key); handing control back so keystrokes do not land in the wrong window".into());
        }
        let Some((lx, ly, at)) = self.last_agent_pointer else {
            return Ok(());
        };
        if at.elapsed() > Duration::from_secs(5) {
            self.last_agent_pointer = None;
            return Ok(());
        }
        if let Some(now) = cursor_pos()
            && is_user_takeover((lx, ly), now, TAKEOVER_PX)
        {
            self.last_agent_pointer = None;
            return Err(format!(
                "USER_TAKEOVER: mouse moved by user ({}px, {}px > {TAKEOVER_PX}px); handing control back",
                (now.0 - lx).abs(),
                (now.1 - ly).abs()
            ));
        }
        Ok(())
    }

    fn move_pointer(&mut self, x: f64, y: f64) -> Result<(), String> {
        let (vx, vy, vw, vh) = virtual_desktop();
        let (ax, ay) = to_absolute_65535(x, y, vx, vy, vw, vh);
        send(&[mouse_input(
            ax,
            ay,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )])?;
        thread::sleep(Duration::from_millis(8));
        // Record the post-clamp position so edge clamping never causes a false takeover.
        let (cx, cy) = cursor_pos().unwrap_or((x.round() as i32, y.round() as i32));
        self.last_agent_pointer = Some((cx, cy, Instant::now()));
        Ok(())
    }

    fn button(&self, button: Button, down: bool) -> Result<(), String> {
        let flag = match (button, down) {
            (Button::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (Button::Left, false) => MOUSEEVENTF_LEFTUP,
            (Button::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (Button::Right, false) => MOUSEEVENTF_RIGHTUP,
            (Button::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (Button::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        };
        send(&[mouse_input(0, 0, 0, flag)])
    }

    /// `dy`/`dx` follow the Linux convention (units of 120 = one notch; dy>0 = up, dx>0 = right),
    /// which matches `WHEEL_DELTA` semantics exactly.
    fn scroll_here(&self, dx: i64, dy: i64) -> Result<(), String> {
        let v = (dy / 120).clamp(-20, 20) as i32;
        for _ in 0..v.abs() {
            send(&[mouse_input(0, 0, 120 * v.signum(), MOUSEEVENTF_WHEEL)])?;
            thread::sleep(Duration::from_millis(6));
        }
        let h = (dx / 120).clamp(-20, 20) as i32;
        for _ in 0..h.abs() {
            send(&[mouse_input(0, 0, 120 * h.signum(), MOUSEEVENTF_HWHEEL)])?;
            thread::sleep(Duration::from_millis(6));
        }
        Ok(())
    }

    fn drag_path(&mut self, path: &[(f64, f64)], step_ms: u64) -> Result<(), String> {
        let Some(&(sx, sy)) = path.first() else {
            return Ok(());
        };
        self.move_pointer(sx, sy)?;
        thread::sleep(Duration::from_millis(20));
        self.button(Button::Left, true)?;
        thread::sleep(Duration::from_millis(30));
        for (i, &(px, py)) in path.iter().enumerate().skip(1) {
            if i % 12 == 0
                && let Err(e) = self.check_user_takeover()
            {
                let _ = self.button(Button::Left, false); // never leave the button stuck down
                return Err(e);
            }
            self.move_pointer(px, py)?;
            thread::sleep(Duration::from_millis(step_ms));
        }
        thread::sleep(Duration::from_millis(20));
        self.button(Button::Left, false)
    }

    fn type_text(&mut self, text: &str) -> Result<(), String> {
        for (idx, ch) in text.chars().enumerate() {
            if idx > 0 && idx % 12 == 0 {
                self.check_user_takeover()?;
            }
            match ch {
                '\n' | '\r' => {
                    send(&[key_event(VK_RETURN.0, false, true), key_event(VK_RETURN.0, false, false)])?
                }
                '\t' => send(&[key_event(VK_TAB.0, false, true), key_event(VK_TAB.0, false, false)])?,
                c => {
                    let mut units = [0u16; 2];
                    for &u in c.encode_utf16(&mut units).iter() {
                        send(&[
                            key_input(0, u, KEYEVENTF_UNICODE),
                            key_input(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                        ])?;
                    }
                }
            }
            thread::sleep(Duration::from_millis(3));
        }
        Ok(())
    }

    fn press_chord(&self, keys: &[String]) -> Result<(), String> {
        let codes = keys.iter().map(|k| resolve_key(k)).collect::<Result<Vec<_>, _>>()?;
        let downs: Vec<INPUT> = codes.iter().map(|&(vk, ext)| key_event(vk, ext, true)).collect();
        let ups: Vec<INPUT> = codes.iter().rev().map(|&(vk, ext)| key_event(vk, ext, false)).collect();
        send(&downs)?;
        thread::sleep(Duration::from_millis(25));
        send(&ups)?;
        thread::sleep(Duration::from_millis(if codes.len() > 1 { 140 } else { 25 }));
        Ok(())
    }

    fn focus_window(&self, query: &str) -> Result<(), String> {
        let q = query.to_lowercase();
        let w = list_windows()
            .into_iter()
            .find(|w| w.title.to_lowercase().contains(&q))
            .ok_or_else(|| format!("no visible window title contains '{query}'"))?;
        if focus_hwnd(w.hwnd) {
            Ok(())
        } else {
            Err(format!("Windows refused to focus '{}'", w.title))
        }
    }
}

/// Brings `hwnd` to the foreground WITHOUT injecting any keystroke. (The old workaround for the
/// foreground lock tapped Alt; with a real scan code Chromium reads a bare Alt as "open the menu",
/// and the next arrow keys then navigated Brave's menu instead of the page.)
///
/// Order: plain `SetForegroundWindow`; then share the current foreground thread's input queue,
/// which is what the lock actually checks; last, a tap of F24 (an unassigned key no application
/// reacts to). Success means the window really is in front afterwards.
fn focus_hwnd(hwnd: HWND) -> bool {
    let in_front = || unsafe { GetForegroundWindow() } == hwnd;
    // SAFETY: handles come from EnumWindows; each attach is paired with a detach.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if in_front() {
            return true;
        }
        let _ = SetForegroundWindow(hwnd);
        if in_front() {
            return true;
        }
        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        if fg_tid != 0 && fg_tid != me && AttachThreadInput(me, fg_tid, true).as_bool() {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(me, fg_tid, false);
        }
        if in_front() {
            return true;
        }
        let _ = send(&[key_input(0x87, 0, KEYBD_EVENT_FLAGS(0)), key_input(0x87, 0, KEYEVENTF_KEYUP)]); // F24
        let _ = SetForegroundWindow(hwnd);
        thread::sleep(Duration::from_millis(60));
        in_front()
    }
}

fn open_target(target: &str) -> Result<(), String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("open target cannot be empty".into());
    }
    let w = wide(t);
    let verb = wide("open");
    // SAFETY: both buffers are NUL-terminated and outlive the call. ShellExecuteW does not go
    // through cmd.exe, so URL metacharacters (&, |) are not interpreted.
    let r = unsafe {
        ShellExecuteW(None, PCWSTR(verb.as_ptr()), PCWSTR(w.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL)
    };
    if r.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("no installed application, file, or URL handler matches '{t}' (ShellExecute code {})", r.0 as isize))
    }
}

impl Input for WinInput {
    fn name(&self) -> &'static str {
        "windows-sendinput"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        _target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        if mode != Mode::Drive {
            return Err(format!(
                "WinInput only posts in Drive mode (got {mode:?}); isolated Background desktops are not implemented on Windows yet"
            ));
        }
        // A window switch since the last command must stop the run before anything is sent.
        self.check_user_takeover()?;
        agent_is_sending();
        for ev in events {
            self.check_user_takeover()?;
            agent_is_sending();
            match ev {
                PlannedEvent::Move { x, y } => self.move_pointer(*x, *y)?,
                PlannedEvent::Click { x, y, button, count } => {
                    self.move_pointer(*x, *y)?;
                    thread::sleep(Duration::from_millis(8));
                    for _ in 0..(*count).max(1) {
                        self.button(*button, true)?;
                        thread::sleep(Duration::from_millis(8));
                        self.button(*button, false)?;
                        thread::sleep(Duration::from_millis(12));
                    }
                }
                PlannedEvent::Drag { x1, y1, x2, y2 } => {
                    let mut path = vec![(*x1, *y1)];
                    path.extend(lerp_path((*x1, *y1), (*x2, *y2), 10));
                    self.drag_path(&path, 8)?;
                }
                PlannedEvent::Stroke { points } => {
                    let mut path = Vec::new();
                    for pair in points.windows(2) {
                        if path.is_empty() {
                            path.push(pair[0]);
                        }
                        path.extend(lerp_path(pair[0], pair[1], 6));
                    }
                    self.drag_path(&path, 4)?;
                }
                PlannedEvent::WatchRegion { .. } => {
                    return Err("watch_region is not implemented on Windows yet".into());
                }
                PlannedEvent::Scroll { x, y, dx, dy } => {
                    self.move_pointer(*x, *y)?;
                    self.scroll_here(*dx, *dy)?;
                }
                PlannedEvent::ScrollHere { dx, dy } => self.scroll_here(*dx, *dy)?,
                PlannedEvent::Type { text } => self.type_text(text)?,
                PlannedEvent::Press { keys } => self.press_chord(keys)?,
                PlannedEvent::Hold { key } => {
                    let (vk, ext) = resolve_key(key)?;
                    send(&[key_event(vk, ext, true)])?;
                }
                PlannedEvent::Release { key } => {
                    let (vk, ext) = resolve_key(key)?;
                    send(&[key_event(vk, ext, false)])?;
                }
                PlannedEvent::Open { target } => {
                    open_target(target)?;
                    thread::sleep(Duration::from_millis(300));
                }
                PlannedEvent::FocusWindow { query } => self.focus_window(query)?,
            }
        }
        Ok("windows-sendinput")
    }
}

// ───────────────────────────── Kill switch ─────────────────────────────

fn key_down(vk: u16) -> bool {
    // SAFETY: pure state query.
    unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
}

/// Polls global key/button state at ~100 Hz (no hooks, so no message loop is needed).
/// Esc×2 always works; the configurable binding supports mouse M3/M4/M5 and any single key.
pub fn spawn_killswitch_monitor(kill: Arc<Mutex<KillSwitch>>, bind_state: Arc<Mutex<KillBindState>>) {
    thread::spawn(move || {
        let start = Instant::now();
        let mut prev = [false; 256];
        loop {
            thread::sleep(Duration::from_millis(10));
            let now = start.elapsed().as_secs_f64();
            for vk in 1u16..255 {
                let down = key_down(vk);
                let pressed = down && !prev[vk as usize];
                prev[vk as usize] = down;
                if !pressed || vk == 1 || vk == 2 {
                    continue; // left/right click never bind (they drive the UI)
                }
                let mouse_button = match vk {
                    v if v == VK_MBUTTON.0 => Some(2u32),
                    v if v == VK_XBUTTON1.0 => Some(8),
                    v if v == VK_XBUTTON2.0 => Some(9),
                    _ => None,
                };
                let label = format!("VK{vk:#04x}");
                let mut fire: Option<String> = None;
                if let Ok(mut st) = bind_state.lock() {
                    if st.capturing {
                        st.binding = match (mouse_button, vk) {
                            (Some(b), _) => KillBinding::MouseButton { button: b },
                            (None, v) if v == VK_ESCAPE.0 => {
                                KillBinding::DoubleKey { keycode: vk as u32, label: "Esc".into() }
                            }
                            _ => KillBinding::Key { keycode: vk as u32, label: label.clone() },
                        };
                        st.capturing = false;
                        continue;
                    }
                    match &st.binding {
                        KillBinding::MouseButton { button } if Some(*button) == mouse_button => {
                            fire = Some(format!("Kill-switch button M{button}"));
                        }
                        KillBinding::Key { keycode, label } if *keycode == vk as u32 => {
                            fire = Some(format!("Kill-switch key {label}"));
                        }
                        _ => {}
                    }
                }
                if let Some(why) = fire {
                    if let Ok(mut k) = kill.lock() {
                        k.trigger(&why);
                    }
                } else if vk == VK_ESCAPE.0
                    && let Ok(mut k) = kill.lock()
                {
                    k.on_escape(now);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_keys_map_to_expected_virtual_keys() {
        assert_eq!(key_to_vk(Key::Enter), Some((0x0D, false)));
        assert_eq!(key_to_vk(Key::Escape), Some((0x1B, false)));
        assert_eq!(key_to_vk(Key::Left), Some((0x25, true)));
        assert_eq!(key_to_vk(Key::F(1)), Some((0x70, false)));
        assert_eq!(key_to_vk(Key::F(12)), Some((0x7B, false)));
        assert_eq!(key_to_vk(Key::F(25)), None);
        assert_eq!(key_to_vk(Key::Ctrl), Some((0x11, false)));
        assert_eq!(key_to_vk(Key::Super), Some((0x5B, true)));
    }

    #[test]
    fn keys_carry_hardware_scan_codes_so_browsers_report_event_code() {
        // Set-1 scan codes, identical on all standard layouts for these keys.
        // (Arrow scan codes are shared with numpad 8/2/4/6; the EXTENDED flag is what tells them
        // apart, and `key_to_vk` supplies it, so only the scan code is asserted here.)
        for (vk, sc) in [(VK_DOWN.0, 0x50), (VK_UP.0, 0x48), (VK_LEFT.0, 0x4B), (VK_RIGHT.0, 0x4D), (VK_RETURN.0, 0x1C), (VK_CONTROL.0, 0x1D), (VK_ESCAPE.0, 0x01)] {
            assert_eq!(scan_for(vk).map(|(s, _)| s), Some(sc), "vk {vk:#x}");
        }
        // Every arrow is declared extended by the key table.
        for k in [Key::Up, Key::Down, Key::Left, Key::Right, Key::Home, Key::End, Key::PageUp, Key::PageDown, Key::Delete] {
            assert!(key_to_vk(k).unwrap().1, "{k:?} must be an extended key");
        }
        // The emitted INPUT really uses the scan code and marks arrows as extended.
        let down = key_event(VK_DOWN.0, true, true);
        // SAFETY: we just built a keyboard INPUT.
        let ki = unsafe { down.Anonymous.ki };
        assert_eq!(ki.wScan, 0x50);
        assert!(ki.dwFlags.contains(KEYEVENTF_SCANCODE) && ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(!ki.dwFlags.contains(KEYEVENTF_KEYUP));
        let up = key_event(VK_DOWN.0, true, false);
        assert!(unsafe { up.Anonymous.ki }.dwFlags.contains(KEYEVENTF_KEYUP));
    }

    #[test]
    fn switch_gesture_truth_table() {
        assert!(is_switch_gesture(true, true, false), "Alt+Tab");
        assert!(is_switch_gesture(false, false, true), "Windows key");
        assert!(is_switch_gesture(true, false, true), "Alt held + Windows key");
        assert!(!is_switch_gesture(false, true, false), "Tab alone (browser tab switch, field focus) is not a window switch");
        assert!(!is_switch_gesture(true, false, false), "Alt alone is not");
        assert!(!is_switch_gesture(false, false, false));
    }

    /// One test owns the process-global guard state (the flags are statics).
    #[test]
    fn a_user_window_switch_stops_the_next_command_once_but_the_agents_own_switch_does_not() {
        use std::sync::atomic::Ordering;
        USER_SWITCHED.store(false, Ordering::Relaxed);
        AGENT_ACTIVE_UNTIL_MS.store(0, Ordering::Relaxed);

        // The agent pressing Alt+Tab itself (inside a post) is ignored.
        agent_is_sending();
        note_switch_gesture(now_ms());
        assert!(!take_user_switch(), "agent-originated gesture must not count");

        // After the grace period, the same gesture is the user's.
        AGENT_ACTIVE_UNTIL_MS.store(0, Ordering::Relaxed);
        note_switch_gesture(now_ms());
        let mut input = WinInput { last_agent_pointer: None };
        let err = input.post(&[], Mode::Drive, None).expect_err("must hand control back");
        assert!(err.starts_with("USER_TAKEOVER:") && err.contains("switched windows"), "{err}");
        // Reported once: the next command goes through (empty batch: nothing is sent).
        assert!(input.post(&[], Mode::Drive, None).is_ok());
    }

    /// Regression: `focus` used to tap Alt to beat the foreground lock. With a real scan code that
    /// opens Chromium's menu, and the agent's next arrow keys then navigated the menu. A low-level
    /// keyboard hook records every key event while `focus` runs; none may be Alt.
    #[test]
    fn focusing_a_window_never_injects_an_alt_key() {
        use std::sync::Mutex;
        use windows::Win32::Foundation::{LRESULT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, MSG, PostMessageW, PostThreadMessageW, SetWindowsHookExW,
            UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_CLOSE, WM_QUIT,
        };
        if std::env::var("JARVIS_LIVE_INPUT").as_deref() != Ok("1") {
            eprintln!("JARVIS_LIVE_INPUT!=1: focus/Alt test skipped (it briefly opens two system dialogs)");
            return;
        }
        static SEEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
            if code >= 0 {
                // SAFETY: for WH_KEYBOARD_LL, lParam points at a KBDLLHOOKSTRUCT.
                let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
                if let Ok(mut v) = SEEN.lock() {
                    v.push(k.vkCode);
                }
            }
            // SAFETY: standard hook chaining.
            unsafe { CallNextHookEx(None, code, w, l) }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let hook_thread = std::thread::spawn(move || unsafe {
            let h = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0).expect("install hook");
            tx.send(GetCurrentThreadId()).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            let _ = UnhookWindowsHookEx(h);
        });
        let tid = rx.recv().unwrap();

        let input = WinInput::connect().expect("interactive desktop");
        // Positive control: a harmless injected key must be visible to the hook.
        send(&[key_input(0x87, 0, KEYBD_EVENT_FLAGS(0)), key_input(0x87, 0, KEYEVENTF_KEYUP)]).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(SEEN.lock().unwrap().contains(&0x87), "hook must see injected keys, or this test proves nothing");
        SEEN.lock().unwrap().clear();

        open_target("winver").unwrap();
        open_target("charmap").unwrap();
        std::thread::sleep(Duration::from_millis(2500));
        for _ in 0..3 {
            input.focus_window("About Windows").expect("focus winver");
            assert!(list_windows().iter().any(|w| w.active && w.title.contains("About Windows")), "winver must be in front");
            input.focus_window("Character Map").expect("focus charmap");
            assert!(list_windows().iter().any(|w| w.active && w.title.contains("Character Map")), "charmap must be in front");
        }
        std::thread::sleep(Duration::from_millis(300));
        let seen = SEEN.lock().unwrap().clone();

        for w in list_windows() {
            if w.title.contains("About Windows") || w.title.contains("Character Map") {
                unsafe {
                    let _ = PostMessageW(Some(w.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = hook_thread.join();
        assert!(
            !seen.iter().any(|vk| matches!(*vk, 0x12 | 0xA4 | 0xA5)),
            "focus injected an Alt key (vk codes seen: {seen:x?})"
        );
    }

    #[test]
    fn letters_resolve_via_keyboard_layout() {
        let (vk, ext) = key_to_vk(Key::Char('t')).expect("t exists on every layout");
        assert_eq!(vk, b'T' as u16);
        assert!(!ext);
        assert_eq!(key_to_vk(Key::Char('\u{1F600}')), None, "astral chars have no VK");
    }

    #[test]
    fn open_rejects_empty_and_unknown_targets() {
        assert!(open_target("   ").is_err());
        assert!(open_target("definitely-not-an-app-xyz-123").is_err());
    }
}
