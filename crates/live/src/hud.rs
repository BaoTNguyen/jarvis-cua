//! Pure-Rust click-through X11 HUD pill using `x11rb` + XShape.

use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct HudState {
    pub label: String,
    pub state: String,
    pub reticle: Option<(i16, i16, Instant)>,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            label: "Jarvis Live".into(),
            state: "LIVE".into(),
            reticle: None,
        }
    }
}

#[cfg(target_os = "linux")]
pub fn spawn_hud(state: Arc<Mutex<HudState>>, stop: Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::{self, ConnectionExt as _, SO};
    use x11rb::protocol::xproto::*;

    std::thread::Builder::new()
        .name("jarvis-hud".into())
        .spawn(move || {
            let Ok((conn, screen_num)) = x11rb::connect(None) else {
                eprintln!("[jarvis-hud] X11 display unavailable; HUD disabled");
                return;
            };
            let screen = &conn.setup().roots[screen_num];
            let Ok(win) = conn.generate_id() else { return };
            let Ok(gc) = conn.generate_id() else { return };

            let pill_w: u16 = 250;
            let pill_h: u16 = 28;
            let x = (screen.width_in_pixels as i16).saturating_sub(pill_w as i16 + 16);
            let y: i16 = 14;

            let aux = CreateWindowAux::new()
                .background_pixel(0x00141820)
                .border_pixel(0x001FA866)
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE);
            if conn
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    screen.root,
                    x,
                    y,
                    pill_w,
                    pill_h,
                    2,
                    WindowClass::INPUT_OUTPUT,
                    screen.root_visual,
                    &aux,
                )
                .is_err()
            {
                return;
            }
            // Empty input shape => 100% click-through.
            let _ = conn.shape_rectangles(
                SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                win,
                0,
                0,
                &[],
            );
            let gc_aux = CreateGCAux::new()
                .foreground(0x00F0F4F8)
                .background(0x00141820);
            let _ = conn.create_gc(gc, win, &gc_aux);
            let _ = conn.map_window(win);

            // Click-through 24x24 target reticle window (shown 650ms around active clicks)
            let reticle_win = conn.generate_id().ok();
            let mut reticle_mapped = false;
            if let Some(rw) = reticle_win {
                let r_aux = CreateWindowAux::new()
                    .background_pixel(0x0022D3EE)
                    .border_pixel(0x00FFFFFF)
                    .override_redirect(1);
                if conn
                    .create_window(
                        x11rb::COPY_DEPTH_FROM_PARENT,
                        rw,
                        screen.root,
                        0,
                        0,
                        18,
                        18,
                        2,
                        WindowClass::INPUT_OUTPUT,
                        screen.root_visual,
                        &r_aux,
                    )
                    .is_ok()
                {
                    let _ = conn.shape_rectangles(
                        SO::SET,
                        shape::SK::INPUT,
                        ClipOrdering::UNSORTED,
                        rw,
                        0,
                        0,
                        &[],
                    );
                }
            }
            let _ = conn.flush();

            while !stop.load(Ordering::Relaxed) {
                while let Ok(Some(_)) = conn.poll_for_event() {}
                let (st, lbl, ret) = state
                    .lock()
                    .map(|g| (g.state.clone(), g.label.clone(), g.reticle))
                    .unwrap_or_else(|_| ("LIVE".into(), "Jarvis Live".into(), None));
                let text = format!("[{st}] {lbl}");
                let _ = conn.clear_area(false, win, 0, 0, pill_w, pill_h);
                let bytes: Vec<u8> = text.bytes().take(34).collect();
                let _ = conn.image_text8(win, gc, 10, 19, &bytes);

                if let Some(rw) = reticle_win {
                    if let Some((rx, ry, until)) = ret
                        && Instant::now() < until
                    {
                        let cfg = ConfigureWindowAux::new()
                            .x((rx - 9) as i32)
                            .y((ry - 9) as i32);
                        let _ = conn.configure_window(rw, &cfg);
                        if !reticle_mapped {
                            let _ = conn.map_window(rw);
                            reticle_mapped = true;
                        }
                    } else if reticle_mapped {
                        let _ = conn.unmap_window(rw);
                        reticle_mapped = false;
                    }
                }
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(80));
            }
            if let Some(rw) = reticle_win {
                let _ = conn.destroy_window(rw);
            }
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        })
        .ok();
}

#[cfg(not(target_os = "linux"))]
pub fn spawn_hud(_state: Arc<Mutex<HudState>>, _stop: Arc<std::sync::atomic::AtomicBool>) {}
