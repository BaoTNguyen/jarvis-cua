//! Native Linux X11 backends using pure-Rust `x11rb` (RandR, EWMH, ZPixmap, XTest).

use std::collections::HashMap;
use std::io::Cursor;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use jarvis_core::backend::{Capture, DisplayInfo, Frame, Input, PlannedEvent};
use jarvis_core::commands::Button;
use jarvis_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use jarvis_core::safety::{KillBindState, KillBinding, KillSwitch, Mode};
use x11rb::connection::Connection;
use x11rb::protocol::Event as X11Event;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xinput::{
    ConnectionExt as XinputExt, Device, EventMask as XiEventMask, XIEventMask,
};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as XprotoExt, ImageFormat, MapState, Window,
};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

use crate::linux::LinuxProcProbe;

const MAX_EDGE: u32 = 1280;
const JPEG_QUALITY: u8 = 75;

pub struct X11Capture {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    atom_client_list: Atom,
    atom_active_window: Atom,
    atom_wm_pid: Atom,
    atom_net_wm_name: Atom,
    atom_utf8_string: Atom,
    probe: LinuxProcProbe,
}

impl X11Capture {
    pub fn connect() -> Result<Self, String> {
        Self::connect_display(None)
    }

    pub fn connect_display(display: Option<&str>) -> Result<Self, String> {
        let (conn, screen_num) =
            x11rb::connect(display).map_err(|e| format!("X11 connect failed: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        let atom_client_list = intern(&conn, b"_NET_CLIENT_LIST")?;
        let atom_active_window = intern(&conn, b"_NET_ACTIVE_WINDOW")?;
        let atom_wm_pid = intern(&conn, b"_NET_WM_PID")?;
        let atom_net_wm_name = intern(&conn, b"_NET_WM_NAME")?;
        let atom_utf8_string = intern(&conn, b"UTF8_STRING")?;
        Ok(Self {
            conn,
            screen_num,
            root,
            atom_client_list,
            atom_active_window,
            atom_wm_pid,
            atom_net_wm_name,
            atom_utf8_string,
            probe: LinuxProcProbe,
        })
    }

    fn root_size(&self) -> (u16, u16) {
        let s = &self.conn.setup().roots[self.screen_num];
        (s.width_in_pixels, s.height_in_pixels)
    }
}

/// Top-level app windows: the window manager's `_NET_CLIENT_LIST`, or, on a bare Xephyr/Xvfb
/// display with no WM (the harness's background sessions), the root's mapped children that carry
/// a `_NET_WM_PID`, which is what a WM would have listed.
fn client_windows(conn: &RustConnection, root: u32, client_list: Atom, wm_pid: Atom) -> Vec<u32> {
    let listed: Vec<u32> = conn
        .get_property(false, root, client_list, AtomEnum::WINDOW, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default();
    if !listed.is_empty() {
        return listed;
    }
    let Some(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    tree.children
        .into_iter()
        .filter(|&w| {
            conn.get_window_attributes(w)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE)
                && conn
                    .get_property(false, w, wm_pid, AtomEnum::CARDINAL, 0, 1)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.value_len > 0)
        })
        .collect()
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<Atom, String> {
    conn.intern_atom(false, name)
        .map_err(|e| format!("intern_atom send failed: {e}"))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| format!("intern_atom reply failed: {e}"))
}

impl Capture for X11Capture {
    fn displays(&self) -> Vec<DisplayInfo> {
        let mut out = Vec::new();
        if let Ok(res_cookie) = self.conn.randr_get_screen_resources_current(self.root)
            && let Ok(res) = res_cookie.reply()
        {
            for (idx, &crtc) in res.crtcs.iter().enumerate() {
                if let Ok(info_cookie) = self.conn.randr_get_crtc_info(crtc, res.config_timestamp)
                    && let Ok(info) = info_cookie.reply()
                    && info.width > 0
                    && info.height > 0
                {
                    out.push(DisplayInfo {
                        id: (idx + 1) as u32,
                        name: format!("X11 Monitor {}", idx + 1),
                        x: info.x as f64,
                        y: info.y as f64,
                        width: info.width as f64,
                        height: info.height as f64,
                        scale: 1.0,
                        primary: idx == 0,
                    });
                }
            }
        }
        if out.is_empty() {
            let (w, h) = self.root_size();
            out.push(DisplayInfo {
                id: 1,
                name: "X11 Root".into(),
                x: 0.0,
                y: 0.0,
                width: w as f64,
                height: h as f64,
                scale: 1.0,
                primary: true,
            });
        }
        out
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let mut out = Vec::new();
        let win_ids = client_windows(&self.conn, self.root, self.atom_client_list, self.atom_wm_pid);

        let active_win = self
            .conn
            .get_property(false, self.root, self.atom_active_window, AtomEnum::WINDOW, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .unwrap_or(0);

        for win in win_ids {
            let Some(attr) = self.conn.get_window_attributes(win).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            let on_screen = attr.map_state == MapState::VIEWABLE;
            let Some(geom) = self.conn.get_geometry(win).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            let Some(trans) = self
                .conn
                .translate_coordinates(win, self.root, 0, 0)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            let pid = self
                .conn
                .get_property(false, win, self.atom_wm_pid, AtomEnum::CARDINAL, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut v| v.next()))
                .unwrap_or(0);
            if pid == 0 {
                continue;
            }
            let Some(start_time) = self.probe.start_time(pid) else {
                continue;
            };
            let title = read_window_title(&self.conn, win, self.atom_net_wm_name, self.atom_utf8_string);
            let app_class = read_wm_class(&self.conn, win);
            out.push(WindowInfo {
                owner: TargetBinding { pid, start_time },
                title,
                app_class,
                active: active_win != 0 && win == active_win,
                rect: [
                    trans.dst_x as f64,
                    trans.dst_y as f64,
                    geom.width as f64,
                    geom.height as f64,
                ],
                on_screen,
            });
        }
        out
    }

    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let (rw, rh) = self.root_size();
        let x = (plan.region[0].round() as i32).clamp(0, rw.saturating_sub(1) as i32) as i16;
        let y = (plan.region[1].round() as i32).clamp(0, rh.saturating_sub(1) as i32) as i16;
        let w = (plan.region[2].round() as u32)
            .min(rw as u32 - x as u32)
            .max(1) as u16;
        let h = (plan.region[3].round() as u32)
            .min(rh as u32 - y as u32)
            .max(1) as u16;

        let reply = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, w, h, u32::MAX)
            .map_err(|e| format!("X11 get_image send failed: {e}"))?
            .reply()
            .map_err(|e| format!("X11 get_image reply failed: {e}"))?;

        let raw = &reply.data;
        let width = w as u32;
        let height = h as u32;
        let bpp = (raw.len() / (width as usize * height as usize)).max(3);

        // Fast single-pass downscale directly from X11 ZPixmap into <=1280px RgbImage
        // (avoids allocating & resizing a full 1920x1080/2560x1440 intermediate buffer).
        let (out_w, out_h) = if width > MAX_EDGE || height > MAX_EDGE {
            let scale = MAX_EDGE as f64 / width.max(height) as f64;
            (
                ((width as f64 * scale).round() as u32).max(1),
                ((height as f64 * scale).round() as u32).max(1),
            )
        } else {
            (width, height)
        };

        let mut final_img = RgbImage::new(out_w, out_h);
        let buf = final_img.as_mut();
        for oy in 0..out_h {
            let sy = ((oy as u64 * height as u64) / out_h as u64) as u32;
            let gy = y as f64 + sy as f64;
            let row_src = (sy * width) as usize;
            let row_dst = (oy * out_w) as usize * 3;
            for ox in 0..out_w {
                let sx = ((ox as u64 * width as u64) / out_w as u64) as u32;
                let dst_idx = row_dst + (ox as usize) * 3;
                if let Some(keep) = &plan.keep {
                    let gx = x as f64 + sx as f64;
                    let allowed = keep.iter().any(|r| {
                        gx >= r[0] && gx < r[0] + r[2] && gy >= r[1] && gy < r[1] + r[3]
                    });
                    if !allowed {
                        continue;
                    }
                }
                let offset = (row_src + sx as usize) * bpp;
                if offset + 2 < raw.len() {
                    // X11 ZPixmap on little-endian is BGRX / BGRA
                    buf[dst_idx] = raw[offset + 2];
                    buf[dst_idx + 1] = raw[offset + 1];
                    buf[dst_idx + 2] = raw[offset];
                }
            }
        }

        let mut jpeg = Vec::with_capacity(64 * 1024);
        let mut enc = JpegEncoder::new_with_quality(Cursor::new(&mut jpeg), JPEG_QUALITY);
        enc.encode_image(&final_img)
            .map_err(|e| format!("JPEG encode failed: {e}"))?;

        Ok(Frame {
            jpeg,
            width: out_w,
            height: out_h,
            owner: None,
        })
    }

    fn grab_zoom(
        &mut self,
        display: u32,
        plan: &CapturePlan,
        norm_rect: [f64; 4],
    ) -> Result<Frame, String> {
        let [nx1, ny1, nx2, ny2] = norm_rect;
        let x1 = nx1.clamp(0.0, 0.95);
        let y1 = ny1.clamp(0.0, 0.95);
        let x2 = nx2.clamp(x1 + 0.05, 1.0);
        let y2 = ny2.clamp(y1 + 0.05, 1.0);
        let zoomed = CapturePlan {
            region: [
                plan.region[0] + x1 * plan.region[2],
                plan.region[1] + y1 * plan.region[3],
                (x2 - x1) * plan.region[2],
                (y2 - y1) * plan.region[3],
            ],
            keep: plan.keep.clone(),
            windows: plan.windows.clone(),
        };
        self.grab(display, &zoomed)
    }
}

pub struct X11Input {
    conn: RustConnection,
    display_name: Option<String>,
    root: Window,
    atom_active_window: Atom,
    atom_wm_pid: Atom,
    own_pid: u32,
    keymap: HashMap<u32, (u8, bool)>,
    shift_keycode: u8,
    last_agent_pointer: Option<(i32, i32, Instant)>,
}

impl X11Input {
    pub fn connect() -> Result<Self, String> {
        Self::connect_display(None)
    }

    pub fn connect_display(display: Option<&str>) -> Result<Self, String> {
        let (conn, screen_num) =
            x11rb::connect(display).map_err(|e| format!("X11 input connect failed: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        // Verify XTest extension is available
        conn.xtest_get_version(2, 1)
            .map_err(|e| format!("XTest query failed: {e}"))?
            .reply()
            .map_err(|e| format!("XTest unavailable: {e}"))?;

        let atom_active_window = intern(&conn, b"_NET_ACTIVE_WINDOW")?;
        let atom_wm_pid = intern(&conn, b"_NET_WM_PID")?;
        let keymap = build_keymap(&conn);
        let shift_keycode = keymap.get(&0xffe1).map(|(kc, _)| *kc).unwrap_or(50);

        Ok(Self {
            conn,
            display_name: display.map(ToString::to_string),
            root,
            atom_active_window,
            atom_wm_pid,
            own_pid: std::process::id(),
            keymap,
            shift_keycode,
            last_agent_pointer: None,
        })
    }

    /// If Jarvis CUA itself currently owns X11 focus, activate the topmost non-Jarvis
    /// client window so keyboard shortcuts (`ctrl+t`, `type`) land in the target app.
    fn yield_focus_if_own(&self) {
        let active = self
            .conn
            .get_property(false, self.root, self.atom_active_window, AtomEnum::WINDOW, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()));
        let Some(active_win) = active else {
            return;
        };
        let active_pid = self
            .conn
            .get_property(false, active_win, self.atom_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .unwrap_or(0);
        if active_pid != self.own_pid {
            return;
        }
        // Lower Jarvis window and activate the most recent non-Jarvis window via EWMH.
        let Ok(stack_atom) = intern(&self.conn, b"_NET_CLIENT_LIST_STACKING") else {
            return;
        };
        let Some(wins) = self
            .conn
            .get_property(false, self.root, stack_atom, AtomEnum::WINDOW, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect::<Vec<_>>()))
        else {
            return;
        };
        for &w in wins.iter().rev() {
            if w == active_win {
                continue;
            }
            let pid = self
                .conn
                .get_property(false, w, self.atom_wm_pid, AtomEnum::CARDINAL, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut v| v.next()))
                .unwrap_or(0);
            if pid > 1 && pid != self.own_pid {
                let _ = ProcessCommand::new("xdotool")
                    .args(["windowactivate", &w.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                thread::sleep(Duration::from_millis(120));
                break;
            }
        }
    }

    fn key_event(&self, keycode: u8, press: bool) -> Result<(), String> {
        let ev = if press {
            x11rb::protocol::xproto::KEY_PRESS_EVENT
        } else {
            x11rb::protocol::xproto::KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(ev, keycode, 0, self.root, 0, 0, 0)
            .map_err(|e| format!("XTest key failed: {e}"))?;
        Ok(())
    }

    fn tap_keysym(&self, keysym: u32) -> Result<(), String> {
        let &(kc, needs_shift) = self
            .keymap
            .get(&keysym)
            .ok_or_else(|| format!("unmapped X11 keysym 0x{keysym:x}"))?;
        if needs_shift {
            self.key_event(self.shift_keycode, true)?;
        }
        self.key_event(kc, true)?;
        self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
        thread::sleep(Duration::from_millis(12));
        self.key_event(kc, false)?;
        if needs_shift {
            self.key_event(self.shift_keycode, false)?;
        }
        self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
        thread::sleep(Duration::from_millis(12));
        Ok(())
    }

    /// Optimus-style grab-the-mouse takeover: if the user physically nudged the mouse
    /// >12px away from where Jarvis left it during an active run, halt immediately.
    fn check_user_takeover(&mut self) -> Result<(), String> {
        if self.display_name.is_some() {
            return Ok(());
        }
        let Some((lx, ly, at)) = self.last_agent_pointer else {
            return Ok(());
        };
        if at.elapsed() > Duration::from_secs(5) {
            self.last_agent_pointer = None;
            return Ok(());
        }
        if let Ok(cookie) = self.conn.query_pointer(self.root)
            && let Ok(reply) = cookie.reply()
        {
            let dx = (reply.root_x as i32 - lx).abs();
            let dy = (reply.root_y as i32 - ly).abs();
            if dx > 12 || dy > 12 {
                self.last_agent_pointer = None;
                return Err(format!(
                    "USER_TAKEOVER: mouse moved by user ({dx}px, {dy}px > 12px); handing control back"
                ));
            }
        }
        Ok(())
    }

    fn move_pointer(&mut self, x: f64, y: f64) -> Result<(), String> {
        let rx = x.round() as i16;
        let ry = y.round() as i16;
        // Quadratic ease-out travel (DeskDive pattern) for smooth visual motion on moves > 40px.
        if let Ok(cookie) = self.conn.query_pointer(self.root)
            && let Ok(reply) = cookie.reply()
        {
            let sx = reply.root_x as f64;
            let sy = reply.root_y as f64;
            let dist = ((x - sx).powi(2) + (y - sy).powi(2)).sqrt();
            if dist > 40.0 {
                let steps = 5;
                for i in 1..steps {
                    let t = i as f64 / steps as f64;
                    let ease = 1.0 - (1.0 - t) * (1.0 - t);
                    let ix = (sx + (x - sx) * ease).round() as i16;
                    let iy = (sy + (y - sy) * ease).round() as i16;
                    let _ = self.conn.xtest_fake_input(
                        x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                        0,
                        0,
                        self.root,
                        ix,
                        iy,
                        0,
                    );
                    let _ = self.conn.flush();
                    thread::sleep(Duration::from_millis(4));
                }
            }
        }
        self.conn
            .xtest_fake_input(
                x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                0,
                0,
                self.root,
                rx,
                ry,
                0,
            )
            .map_err(|e| format!("XTest motion failed: {e}"))?;
        self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
        thread::sleep(Duration::from_millis(8));
        // Record the actual post-clamp pointer position so monitor-edge clamping
        // never triggers a false `USER_TAKEOVER` on the next command.
        let (actual_x, actual_y) = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.root_x as i32, r.root_y as i32))
            .unwrap_or((rx as i32, ry as i32));
        self.last_agent_pointer = Some((actual_x, actual_y, Instant::now()));
        Ok(())
    }

    fn button_event(&self, button: u8, press: bool) -> Result<(), String> {
        let ev = if press {
            x11rb::protocol::xproto::BUTTON_PRESS_EVENT
        } else {
            x11rb::protocol::xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(ev, button, 0, self.root, 0, 0, 0)
            .map_err(|e| format!("XTest button failed: {e}"))?;
        self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
        Ok(())
    }

    fn scroll_here(&self, dx: i64, dy: i64) -> Result<(), String> {
        let v_steps = (dy / 120).abs().clamp(0, 20);
        let v_btn = if dy >= 0 { 4 } else { 5 };
        for _ in 0..v_steps {
            self.button_event(v_btn, true)?;
            thread::sleep(Duration::from_millis(6));
            self.button_event(v_btn, false)?;
            thread::sleep(Duration::from_millis(10));
        }
        let h_steps = (dx / 120).abs().clamp(0, 20);
        let h_btn = if dx >= 0 { 7 } else { 6 };
        for _ in 0..h_steps {
            self.button_event(h_btn, true)?;
            thread::sleep(Duration::from_millis(6));
            self.button_event(h_btn, false)?;
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Input for X11Input {
    fn name(&self) -> &'static str {
        "x11-xtest"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        _target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        let allowed =
            mode == Mode::Drive || (mode == Mode::Background && self.display_name.is_some());
        if !allowed {
            return Err(format!(
                "X11Input only posts in Drive mode or isolated Background display (got {mode:?})"
            ));
        }
        for ev in events {
            self.check_user_takeover()?;
            match ev {
                PlannedEvent::Move { x, y } => self.move_pointer(*x, *y)?,
                PlannedEvent::Click { x, y, button, count } => {
                    self.move_pointer(*x, *y)?;
                    // Brief hover settle so hover-triggered menus/download buttons register.
                    thread::sleep(Duration::from_millis(8));
                    let code = match button {
                        Button::Left => 1,
                        Button::Middle => 2,
                        Button::Right => 3,
                    };
                    for _ in 0..(*count).max(1) {
                        self.button_event(code, true)?;
                        thread::sleep(Duration::from_millis(8));
                        self.button_event(code, false)?;
                        thread::sleep(Duration::from_millis(12));
                    }
                }
                PlannedEvent::Drag { x1, y1, x2, y2 } => {
                    // Multi-step smooth interpolated drag so HTML5 drag-and-drop
                    // (dragstart -> dragover -> drop) and sliders register reliably.
                    self.move_pointer(*x1, *y1)?;
                    thread::sleep(Duration::from_millis(20));
                    self.button_event(1, true)?;
                    thread::sleep(Duration::from_millis(30));
                    let steps = 10;
                    for i in 1..=steps {
                        let t = i as f64 / steps as f64;
                        let ix = *x1 + (*x2 - *x1) * t;
                        let iy = *y1 + (*y2 - *y1) * t;
                        let rx = ix.round() as i16;
                        let ry = iy.round() as i16;
                        self.conn
                            .xtest_fake_input(
                                x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                                0,
                                0,
                                self.root,
                                rx,
                                ry,
                                0,
                            )
                            .map_err(|e| format!("XTest drag motion failed: {e}"))?;
                        self.conn
                            .flush()
                            .map_err(|e| format!("X11 flush failed: {e}"))?;
                        self.last_agent_pointer = Some((rx as i32, ry as i32, Instant::now()));
                        thread::sleep(Duration::from_millis(8));
                    }
                    thread::sleep(Duration::from_millis(20));
                    self.button_event(1, false)?;
                    thread::sleep(Duration::from_millis(20));
                }
                PlannedEvent::Stroke { points } => {
                    if points.len() >= 2 {
                        let curve = sample_catmull_rom(points, 6);
                        self.move_pointer(curve[0].0, curve[0].1)?;
                        thread::sleep(Duration::from_millis(15));
                        self.button_event(1, true)?;
                        thread::sleep(Duration::from_millis(20));
                        for (idx, &(ix, iy)) in curve.iter().enumerate().skip(1) {
                            if idx % 12 == 0 {
                                self.check_user_takeover()?;
                            }
                            let rx = ix.round() as i16;
                            let ry = iy.round() as i16;
                            self.conn
                                .xtest_fake_input(
                                    x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                                    0,
                                    0,
                                    self.root,
                                    rx,
                                    ry,
                                    0,
                                )
                                .map_err(|e| format!("XTest stroke motion failed: {e}"))?;
                            self.conn
                                .flush()
                                .map_err(|e| format!("X11 flush failed: {e}"))?;
                            self.last_agent_pointer = Some((rx as i32, ry as i32, Instant::now()));
                            thread::sleep(Duration::from_millis(4));
                        }
                        thread::sleep(Duration::from_millis(20));
                        self.button_event(1, false)?;
                        thread::sleep(Duration::from_millis(20));
                    }
                }
                PlannedEvent::WatchRegion { x1, y1, x2, y2, key, duration_ms } => {
                    self.yield_focus_if_own();
                    let sym = name_to_keysym(key)
                        .ok_or_else(|| format!("unknown watch key '{key}'"))?;
                    let &(kc, _) = self
                        .keymap
                        .get(&sym)
                        .ok_or_else(|| format!("watch key '{key}' not in X11 keymap"))?;
                    let rx = x1.round().max(0.0) as i16;
                    let ry = y1.round().max(0.0) as i16;
                    let rw = (x2 - x1).round().clamp(4.0, 400.0) as u16;
                    let rh = (y2 - y1).round().clamp(4.0, 400.0) as u16;

                    let grab_bgra = |conn: &RustConnection, root: Window| -> Option<Vec<u8>> {
                        conn.get_image(ImageFormat::Z_PIXMAP, root, rx, ry, rw, rh, !0)
                            .ok()?
                            .reply()
                            .ok()
                            .map(|r| r.data)
                    };

                    if let Some(base) = grab_bgra(&self.conn, self.root) {
                        let total_sampled = (base.len() / 8).max(1);
                        let deadline = Instant::now() + Duration::from_millis((*duration_ms).min(15_000));
                        let mut last_fire = Instant::now() - Duration::from_secs(1);
                        while Instant::now() < deadline {
                            self.check_user_takeover()?;
                            if let Some(cur) = grab_bgra(&self.conn, self.root)
                                && cur.len() == base.len()
                            {
                                let mut changed = 0usize;
                                for (bp, cp) in base
                                    .chunks_exact(4)
                                    .step_by(2)
                                    .zip(cur.chunks_exact(4).step_by(2))
                                {
                                    let d = (cp[2] as i32 - bp[2] as i32).abs()
                                        + (cp[1] as i32 - bp[1] as i32).abs()
                                        + (cp[0] as i32 - bp[0] as i32).abs();
                                    if d >= 90 {
                                        changed += 1;
                                    }
                                }
                                let changed_pct = (changed as f64 / total_sampled as f64) * 100.0;
                                if changed_pct >= 2.0
                                    && last_fire.elapsed() >= Duration::from_millis(240)
                                {
                                    self.key_event(kc, true)?;
                                    self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
                                    thread::sleep(Duration::from_millis(20));
                                    self.key_event(kc, false)?;
                                    self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
                                    last_fire = Instant::now();
                                }
                            }
                            thread::sleep(Duration::from_millis(14));
                        }
                    }
                }
                PlannedEvent::Scroll { x, y, dx, dy } => {
                    self.move_pointer(*x, *y)?;
                    self.scroll_here(*dx, *dy)?;
                }
                PlannedEvent::ScrollHere { dx, dy } => {
                    self.scroll_here(*dx, *dy)?;
                }
                PlannedEvent::Type { text } => {
                    self.yield_focus_if_own();
                    for (idx, ch) in text.chars().enumerate() {
                        if idx > 0 && idx % 12 == 0 {
                            self.check_user_takeover()?;
                        }
                        let sym = char_to_keysym(ch);
                        if sym != 0 {
                            self.tap_keysym(sym)?;
                        }
                    }
                }
                PlannedEvent::Press { keys } => {
                    self.yield_focus_if_own();
                    let mut codes = Vec::new();
                    for k in keys {
                        let sym = name_to_keysym(k)
                            .ok_or_else(|| format!("unknown key name '{k}'"))?;
                        let &(kc, _) = self
                            .keymap
                            .get(&sym)
                            .ok_or_else(|| format!("key '{k}' (0x{sym:x}) not in X11 keymap"))?;
                        codes.push(kc);
                    }
                    for &kc in &codes {
                        self.key_event(kc, true)?;
                    }
                    self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
                    thread::sleep(Duration::from_millis(25));
                    for &kc in codes.iter().rev() {
                        self.key_event(kc, false)?;
                    }
                    self.conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
                    // Give browsers/WMs time to open tabs or switch windows after modifier chords.
                    let settle_ms = if codes.len() > 1 { 140 } else { 25 };
                    thread::sleep(Duration::from_millis(settle_ms));
                }
                PlannedEvent::Hold { key } => {
                    if let Some(sym) = name_to_keysym(key)
                        && let Some(&(kc, _)) = self.keymap.get(&sym)
                    {
                        self.key_event(kc, true)?;
                    }
                }
                PlannedEvent::Release { key } => {
                    if let Some(sym) = name_to_keysym(key)
                        && let Some(&(kc, _)) = self.keymap.get(&sym)
                    {
                        self.key_event(kc, false)?;
                    }
                }
                PlannedEvent::Open { target } => {
                    launch_target(target, self.display_name.as_deref())?;
                    thread::sleep(Duration::from_millis(300));
                }
                PlannedEvent::FocusWindow { query } => {
                    self.focus_window_by_query(query)?;
                }
            }
        }
        self.conn
            .flush()
            .map_err(|e| format!("X11 flush failed: {e}"))?;
        Ok("x11-xtest")
    }
}

fn sample_catmull_rom(points: &[(f64, f64)], sub_steps: usize) -> Vec<(f64, f64)> {
    if points.len() < 2 {
        return points.to_vec();
    }
    let steps = sub_steps.max(1);
    let n = points.len();
    let mut out = Vec::with_capacity((n - 1) * steps + 1);
    out.push(points[0]);
    for i in 0..(n - 1) {
        let p0 = points[i.saturating_sub(1)];
        let p1 = points[i];
        let p2 = points[i + 1];
        let p3 = points[(i + 2).min(n - 1)];
        for s in 1..=steps {
            let t = s as f64 / steps as f64;
            let t2 = t * t;
            let t3 = t2 * t;
            let x = 0.5
                * ((2.0 * p1.0)
                    + (-p0.0 + p2.0) * t
                    + (2.0 * p0.0 - 5.0 * p1.0 + 4.0 * p2.0 - p3.0) * t2
                    + (-p0.0 + 3.0 * p1.0 - 3.0 * p2.0 + p3.0) * t3);
            let y = 0.5
                * ((2.0 * p1.1)
                    + (-p0.1 + p2.1) * t
                    + (2.0 * p0.1 - 5.0 * p1.1 + 4.0 * p2.1 - p3.1) * t2
                    + (-p0.1 + 3.0 * p1.1 - 3.0 * p2.1 + p3.1) * t3);
            out.push((x, y));
        }
    }
    out
}

fn read_wm_class(conn: &RustConnection, win: Window) -> Option<String> {
    let reply = conn
        .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
        .ok()?
        .reply()
        .ok()?;
    let parts: Vec<&str> = reply
        .value
        .split(|&b| b == 0)
        .filter_map(|s| std::str::from_utf8(s).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    parts
        .last()
        .or_else(|| parts.first())
        .map(|s| s.to_ascii_lowercase())
}

fn read_window_title(conn: &RustConnection, win: Window, net_wm_name: Atom, utf8: Atom) -> String {
    if let Some(reply) = conn
        .get_property(false, win, net_wm_name, utf8, 0, 128)
        .ok()
        .and_then(|c| c.reply().ok())
        && !reply.value.is_empty()
    {
        return String::from_utf8_lossy(&reply.value).trim().to_string();
    }
    if let Some(reply) = conn
        .get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 128)
        .ok()
        .and_then(|c| c.reply().ok())
        && !reply.value.is_empty()
    {
        return String::from_utf8_lossy(&reply.value).trim().to_string();
    }
    String::new()
}

impl X11Input {
    fn focus_window_by_query(&mut self, query: &str) -> Result<(), String> {
        let q = query.trim().to_ascii_lowercase();
        let client_list = intern(&self.conn, b"_NET_CLIENT_LIST")?;
        let net_wm_name = intern(&self.conn, b"_NET_WM_NAME")?;
        let utf8 = intern(&self.conn, b"UTF8_STRING")?;
        let wins = client_windows(&self.conn, self.root, client_list, self.atom_wm_pid);

        for win in wins {
            let pid = self
                .conn
                .get_property(false, win, self.atom_wm_pid, AtomEnum::CARDINAL, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut v| v.next()))
                .unwrap_or(0);
            if pid == self.own_pid {
                continue;
            }
            let title = read_window_title(&self.conn, win, net_wm_name, utf8);
            let wm_class = read_wm_class(&self.conn, win);
            let matched = title.to_ascii_lowercase().contains(&q)
                || wm_class.as_deref().is_some_and(|c| c.contains(&q));
            if matched {
                let mut cmd = ProcessCommand::new("xdotool");
                if let Some(ref disp) = self.display_name {
                    cmd.env("DISPLAY", disp);
                }
                let _ = cmd
                    .args(["windowactivate", &win.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                // Also move pointer to the center of the focused window so a follow-up scroll lands on it.
                if let (Some(geom), Some(trans)) = (
                    self.conn.get_geometry(win).ok().and_then(|c| c.reply().ok()),
                    self.conn
                        .translate_coordinates(win, self.root, 0, 0)
                        .ok()
                        .and_then(|c| c.reply().ok()),
                ) {
                    let cx = trans.dst_x as f64 + geom.width as f64 / 2.0;
                    let cy = trans.dst_y as f64 + geom.height as f64 / 2.0;
                    let _ = self.move_pointer(cx, cy);
                }
                thread::sleep(Duration::from_millis(150));
                return Ok(());
            }
        }
        Err(format!("no open window matching '{query}'"))
    }
}

#[derive(Debug, Clone, Default)]
struct DesktopEntry {
    id: String,
    name: String,
    generic_name: String,
    startup_wm_class: String,
    keywords: Vec<String>,
    no_display: bool,
    hidden: bool,
    is_application: bool,
}

fn parse_desktop_entry(id: &str, content: &str) -> DesktopEntry {
    let mut ent = DesktopEntry {
        id: id.to_string(),
        is_application: true,
        ..Default::default()
    };
    let mut in_main = false;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "Name" => ent.name = val.to_string(),
            "GenericName" => ent.generic_name = val.to_string(),
            "StartupWMClass" => ent.startup_wm_class = val.to_string(),
            "Keywords" => {
                ent.keywords = val
                    .split(';')
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "NoDisplay" => ent.no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => ent.hidden = val.eq_ignore_ascii_case("true"),
            "Type" => ent.is_application = val.eq_ignore_ascii_case("Application"),
            _ => {}
        }
    }
    ent
}

fn score_desktop_entry(ent: &DesktopEntry, query_low: &str) -> u32 {
    if ent.no_display || ent.hidden || !ent.is_application || query_low.is_empty() {
        return 0;
    }
    let name = ent.name.to_ascii_lowercase();
    let id = ent.id.to_ascii_lowercase();
    let wm = ent.startup_wm_class.to_ascii_lowercase();
    let generic = ent.generic_name.to_ascii_lowercase();

    if name == query_low || id == query_low || (!wm.is_empty() && wm == query_low) {
        return 100;
    }
    if name.starts_with(query_low)
        && name
            .as_bytes()
            .get(query_low.len())
            .is_some_and(|b| !b.is_ascii_alphanumeric())
    {
        return 92;
    }
    if id
        .split(['.', '-', '_'])
        .any(|seg| seg == query_low)
    {
        return 85;
    }
    if !generic.is_empty() && generic == query_low {
        return 78;
    }
    if !name.is_empty() && name.contains(query_low) {
        return 68;
    }
    if !generic.is_empty() && generic.contains(query_low) {
        return 58;
    }
    if !wm.is_empty() && wm.contains(query_low) {
        return 54;
    }
    if id.contains(query_low) {
        return 48;
    }
    if ent.keywords.iter().any(|kw| kw == query_low) {
        return 42;
    }
    0
}

fn desktop_app_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: std::path::PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Ok(home) = std::env::var("HOME") {
        let h = std::path::PathBuf::from(home);
        push_unique(h.join(".local/share/applications"));
        push_unique(h.join(".local/share/flatpak/exports/share/applications"));
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_DIRS") {
        for part in xdg.split(':').filter(|s| !s.is_empty()) {
            push_unique(std::path::PathBuf::from(part).join("applications"));
        }
    }
    push_unique(std::path::PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    push_unique(std::path::PathBuf::from("/usr/local/share/applications"));
    push_unique(std::path::PathBuf::from("/usr/share/applications"));
    dirs
}

/// Dynamically resolves a desktop application query against installed XDG `.desktop` entries
/// (native & Flatpak), returning the best-matching desktop ID for `gtk-launch`.
pub fn resolve_desktop_id(query: &str) -> Option<String> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    let mut best: Option<(u32, usize, usize, String)> = None;
    for dir in desktop_app_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let path = ent.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let parsed = parse_desktop_entry(stem, &content);
            let score = score_desktop_entry(&parsed, &q);
            if score == 0 {
                continue;
            }
            let cand = (score, parsed.name.len(), parsed.id.len(), parsed.id);
            let is_better = match &best {
                None => true,
                Some(cur) => {
                    cand.0 > cur.0
                        || (cand.0 == cur.0 && cand.1 < cur.1)
                        || (cand.0 == cur.0 && cand.1 == cur.1 && cand.2 < cur.2)
                }
            };
            if is_better {
                best = Some(cand);
            }
        }
    }
    best.map(|(_, _, _, id)| id)
}

fn find_executable_in_path(name: &str) -> Option<std::path::PathBuf> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if cand
                    .metadata()
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
                {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Safely launches an `http(s)://` URL, existing local path, installed XDG `.desktop` app
/// (native or Flatpak via `gtk-launch`), or `$PATH` binary without shell interpolation.
fn launch_target(target: &str, display_override: Option<&str>) -> Result<(), String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("open target cannot be empty".into());
    }
    let is_url = t.starts_with("https://") || t.starts_with("http://");
    if let Some(disp) = display_override
        && let Some((bin, args)) = isolated_browser(t, is_url, disp)
    {
        return spawn_detached(&bin, &args, Some(disp));
    }
    let (bin, args): (String, Vec<String>) = if is_url
    {
        ("xdg-open".into(), vec![t.to_string()])
    } else if std::path::Path::new(t).exists() {
        ("xdg-open".into(), vec![t.to_string()])
    } else if let Some(desktop_id) = resolve_desktop_id(t)
        // `gtk-launch` ships in libgtk-3-bin, which minimal/server images lack even when the app
        // itself (and its .desktop file) is installed: fall through to running the binary.
        && find_executable_in_path("gtk-launch").is_some()
    {
        ("gtk-launch".into(), vec![desktop_id])
    } else if let Some(exe) = find_executable_in_path(&t.to_ascii_lowercase()) {
        (exe.to_string_lossy().into_owned(), Vec::new())
    } else {
        return Err(format!(
            "no installed desktop application or binary matching '{t}'"
        ));
    };
    spawn_detached(&bin, &args, display_override)
}

/// Browsers are single-instance across displays: launched on a background display (via
/// `xdg-open`/`gtk-launch`, or even directly), they hand the URL to the user's running browser,
/// which opens it on the *real* desktop. A per-display throwaway profile keeps them on the
/// virtual display; later URLs reach that same isolated instance through per-profile remoting.
const FIREFOX_NO_FIRST_RUN: &str = r#"user_pref("browser.aboutwelcome.enabled", false);
user_pref("trailhead.firstrun.didSeeAboutWelcome", true);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("startup.homepage_welcome_url", "");
user_pref("startup.homepage_welcome_url.additional", "");
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.tabs.warnOnClose", false);
"#;

fn isolated_browser(t: &str, is_url: bool, disp: &str) -> Option<(String, Vec<String>)> {
    const BROWSERS: [&str; 6] = [
        "firefox", "chromium", "chromium-browser", "google-chrome", "brave-browser", "microsoft-edge",
    ];
    let low = t.to_ascii_lowercase();
    let candidates: Vec<&str> = if is_url {
        BROWSERS.to_vec()
    } else if let Some(b) = BROWSERS.iter().find(|b| low == **b || (low == "chrome" && **b == "google-chrome")) {
        vec![*b]
    } else {
        return None;
    };
    let name = candidates.into_iter().find(|b| find_executable_in_path(b).is_some())?;
    let profile = std::env::temp_dir().join(format!(
        "jarvis-bg-{name}-{}",
        disp.trim_start_matches(':').replace(['/', '.'], "_")
    ));
    let _ = std::fs::create_dir_all(&profile);
    let mut args = if name == "firefox" {
        // A fresh profile otherwise opens the onboarding flow, which eats agent turns.
        let _ = std::fs::write(profile.join("user.js"), FIREFOX_NO_FIRST_RUN);
        vec!["--profile".to_string(), profile.display().to_string()]
    } else {
        vec![
            format!("--user-data-dir={}", profile.display()),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
        ]
    };
    if is_url {
        args.push(t.to_string());
    }
    Some((name.to_string(), args))
}

fn spawn_detached(bin: &str, args: &[String], display_override: Option<&str>) -> Result<(), String> {
    let mut cmd = ProcessCommand::new(bin);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach launched desktop apps into their own process group so Ctrl+C in the
        // terminal running jarvis-live / jarvis-mcp never kills apps Jarvis opened.
        cmd.process_group(0);
    }
    if let Some(disp) = display_override {
        // Without this, Wayland-capable apps ignore DISPLAY and open on the user's real session.
        cmd.env("DISPLAY", disp)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("MOZ_NO_REMOTE"); // would break the isolated browser's per-profile remoting
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to launch {bin}: {e}"))?;
    // Dropping a `Child` never reaps it, so every app the agent opened and later closed would stay
    // a zombie for the life of this (long-running) server. One parked thread per app reaps it.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn build_keymap(conn: &RustConnection) -> HashMap<u32, (u8, bool)> {
    let mut map = HashMap::new();
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let Ok(reply) = conn
        .get_keyboard_mapping(min_kc, count)
        .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError))
    else {
        return map;
    };
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return map;
    }
    for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
        let kc = min_kc.saturating_add(i as u8);
        if let Some(&sym0) = chunk.first()
            && sym0 != 0
        {
            map.entry(sym0).or_insert((kc, false));
        }
        if let Some(&sym1) = chunk.get(1)
            && sym1 != 0
        {
            map.entry(sym1).or_insert((kc, true));
        }
    }
    map
}

fn char_to_keysym(ch: char) -> u32 {
    match ch {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        c if (0x20..=0x7e).contains(&(c as u32)) => c as u32,
        _ => 0,
    }
}

fn name_to_keysym(name: &str) -> Option<u32> {
    let low = name.to_ascii_lowercase();
    let sym = match low.as_str() {
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "escape" | "esc" => 0xff1b,
        "backspace" => 0xff08,
        "delete" | "forwarddelete" => 0xffff,
        "space" => 0x0020,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" | "option" => 0xffe9,
        "cmd" | "super" | "meta" | "win" => 0xffeb,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        s if s.chars().count() == 1 => char_to_keysym(s.chars().next().unwrap()),
        _ => return None,
    };
    (sym != 0).then_some(sym)
}

/// Spawns a background XInput2 listener on the root window for global kill-switch
/// detection (any mouse button such as M4=8, M5=9, or any keyboard key) plus live rebinding.
/// Also keeps `Esc×2` as an always-available emergency fallback.
pub fn spawn_killswitch_monitor(
    kill: Arc<Mutex<KillSwitch>>,
    bind_state: Arc<Mutex<KillBindState>>,
) {
    std::thread::spawn(move || {
        let Ok((conn, screen_num)) = x11rb::connect(None) else {
            return;
        };
        let root = conn.setup().roots[screen_num].root;
        let _ = conn.xinput_xi_query_version(2, 0).and_then(|c| {
            c.reply()
                .map_err(|_| x11rb::errors::ConnectionError::UnknownError)
        });

        let mask = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_BUTTON_PRESS;
        let event_mask = XiEventMask {
            deviceid: Device::ALL_MASTER.into(),
            mask: vec![mask],
        };
        if conn.xinput_xi_select_events(root, &[event_mask]).is_err() {
            return;
        }
        let _ = conn.flush();

        let keymap = build_keymap(&conn);
        let esc_kc = keymap.get(&0xff1b).map(|(kc, _)| *kc as u32).unwrap_or(9);
        let reverse_keys = build_reverse_keymap(&conn);
        let start = Instant::now();

        while let Ok(event) = conn.wait_for_event() {
            let now = start.elapsed().as_secs_f64();
            match event {
                X11Event::XinputRawButtonPress(ev) => {
                    let btn = ev.detail;
                    // Ignore scroll wheel pseudo-buttons (4, 5, 6, 7).
                    if (4..=7).contains(&btn) {
                        continue;
                    }
                    let mut triggered = false;
                    if let Ok(mut st) = bind_state.lock() {
                        if st.capturing {
                            st.binding = KillBinding::MouseButton { button: btn };
                            st.capturing = false;
                            continue;
                        }
                        if matches!(st.binding, KillBinding::MouseButton { button } if button == btn)
                        {
                            triggered = true;
                        }
                    }
                    if triggered && let Ok(mut k) = kill.lock() {
                        k.trigger(&format!("Kill-switch button M{btn}"));
                    }
                }
                X11Event::XinputRawKeyPress(ev) => {
                    let kc = ev.detail;
                    let key_label = reverse_keys
                        .get(&(kc as u8))
                        .cloned()
                        .unwrap_or_else(|| format!("Key#{kc}"));

                    let mut trigger_single = false;
                    let mut trigger_double = false;
                    if let Ok(mut st) = bind_state.lock() {
                        if st.capturing {
                            st.binding = if kc == esc_kc {
                                KillBinding::DoubleKey {
                                    keycode: kc,
                                    label: "Esc".into(),
                                }
                            } else {
                                KillBinding::Key {
                                    keycode: kc,
                                    label: key_label.clone(),
                                }
                            };
                            st.capturing = false;
                            continue;
                        }
                        match &st.binding {
                            KillBinding::Key { keycode, .. } if *keycode == kc => {
                                trigger_single = true;
                            }
                            KillBinding::DoubleKey { keycode, .. } if *keycode == kc => {
                                trigger_double = true;
                            }
                            _ => {}
                        }
                    }

                    if trigger_single {
                        if let Ok(mut k) = kill.lock() {
                            k.trigger(&format!("Kill-switch key {key_label}"));
                        }
                    } else if trigger_double || kc == esc_kc {
                        if let Ok(mut k) = kill.lock() {
                            k.on_escape(now);
                        }
                    }
                }
                _ => {}
            }
        }
    });
}

fn build_reverse_keymap(conn: &RustConnection) -> HashMap<u8, String> {
    let mut rev = HashMap::new();
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let Ok(reply) = conn
        .get_keyboard_mapping(min_kc, count)
        .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError))
    else {
        return rev;
    };
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return rev;
    }
    for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
        let kc = min_kc.saturating_add(i as u8);
        if let Some(&sym) = chunk.first()
            && sym != 0
        {
            let label = keysym_to_label(sym);
            rev.insert(kc, label);
        }
    }
    rev
}

fn keysym_to_label(sym: u32) -> String {
    match sym {
        0xff1b => "Esc".into(),
        0xff0d => "Enter".into(),
        0xff09 => "Tab".into(),
        0xff08 => "Backspace".into(),
        0xffff => "Delete".into(),
        0x0020 => "Space".into(),
        0xff13 => "Pause".into(),
        0xff67 => "Menu".into(),
        0xffbe..=0xffc9 => format!("F{}", sym - 0xffbe + 1),
        0x21..=0x7e => (sym as u8 as char).to_ascii_uppercase().to_string(),
        other => format!("0x{other:x}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_keymap_resolves_common_keys_when_display_present() {
        if std::env::var("DISPLAY").is_err() {
            return;
        }
        let inp = X11Input::connect().expect("X11Input connect");
        assert!(inp.keymap.contains_key(&0xff0d), "enter missing from keymap");
        assert!(inp.keymap.contains_key(&0xffe3), "ctrl missing from keymap");
        assert!(inp.keymap.contains_key(&(b'a' as u32)), "'a' missing from keymap");
        assert!(inp.keymap.contains_key(&(b'A' as u32)), "'A' missing from keymap");
        assert!(inp.keymap.contains_key(&0x0020), "space missing from keymap");
    }

    #[test]
    fn desktop_entry_scoring_prefers_main_app_over_pwa_and_respects_nodisplay() {
        let brave = parse_desktop_entry(
            "com.brave.Browser",
            "[Desktop Entry]\nType=Application\nName=Brave Web Browser\nGenericName=Web Browser\nKeywords=browser;internet;\n[Desktop Action new-window]\nName=New Window\n",
        );
        let pwa = parse_desktop_entry(
            "com.brave.Browser.flextop.brave-abcdef-Default",
            "[Desktop Entry]\nType=Application\nName=Some PWA\n",
        );
        let hidden = parse_desktop_entry(
            "brave-hidden",
            "[Desktop Entry]\nType=Application\nName=Brave\nNoDisplay=true\n",
        );
        assert!(score_desktop_entry(&brave, "brave") > score_desktop_entry(&pwa, "brave"));
        assert_eq!(score_desktop_entry(&hidden, "brave"), 0);
        assert!(score_desktop_entry(&brave, "web browser") > 0);
    }

    #[test]
    fn catmull_rom_interpolates_smoothly_through_endpoints() {
        let pts = [(100.0, 200.0), (150.0, 150.0), (200.0, 200.0)];
        let curve = sample_catmull_rom(&pts, 4);
        assert_eq!(curve.len(), 9);
        assert_eq!(curve.first().copied(), Some((100.0, 200.0)));
        assert_eq!(curve.last().copied(), Some((200.0, 200.0)));
        // Midpoint passes through the middle control point
        assert!((curve[4].0 - 150.0).abs() < 1e-6 && (curve[4].1 - 150.0).abs() < 1e-6);
    }
}
