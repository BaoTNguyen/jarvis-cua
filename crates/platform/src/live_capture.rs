//! Continuous background live-video capture ring buffer (Skydive Live Perception Actor).
//!
//! Runs a dedicated OS capture thread at ~4 fps so `Engine::run_prompt` reads a hot
//! encoded JPEG frame in <0.5 ms (`obs_ms ≈ 0 ms`) instead of blocking on X11 `get_image`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use jarvis_core::backend::{Capture, DisplayInfo, Frame};
use jarvis_core::privacy::{CapturePlan, CaptureScope, WindowInfo, plan_capture};

use crate::linux_x11::X11Capture;

/// Live telemetry exposed to the GPUI Skydive HUD bar.
#[derive(Debug, Clone, Default)]
pub struct LiveVideoStats {
    pub fps: f32,
    pub frame_seq: u64,
    pub last_kb: f32,
    pub dims: (u32, u32),
    pub active: bool,
}

struct RingState {
    frames: VecDeque<(u32, u64, Frame, Instant)>,
    stats: LiveVideoStats,
}

/// Wraps `X11Capture` with a continuous ~4 fps background ring buffer.
pub struct LiveX11Capture {
    direct: X11Capture,
    ring: Arc<Mutex<RingState>>,
    target_display: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    last_returned_seq: u64,
    pub stats_handle: Arc<Mutex<LiveVideoStats>>,
}

impl Drop for LiveX11Capture {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

impl LiveX11Capture {
    pub fn connect() -> Result<(Self, Arc<Mutex<LiveVideoStats>>), String> {
        let direct = X11Capture::connect()?;
        let bg_cap = X11Capture::connect()?;

        let stats_handle = Arc::new(Mutex::new(LiveVideoStats::default()));
        let ring = Arc::new(Mutex::new(RingState {
            frames: VecDeque::with_capacity(4),
            stats: LiveVideoStats::default(),
        }));
        let target_display = Arc::new(AtomicU32::new(1));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let ring_bg = ring.clone();
        let disp_bg = target_display.clone();
        let stop_bg = stop_flag.clone();
        let stats_bg = stats_handle.clone();

        thread::Builder::new()
            .name("jarvis-live-video".into())
            .spawn(move || {
                let mut cap = bg_cap;
                let mut frame_seq: u64 = 0;
                let mut fps_window_start = Instant::now();
                let mut fps_window_frames: u32 = 0;
                let mut current_fps: f32 = 0.0;

                while !stop_bg.load(Ordering::Relaxed) {
                    let tick_start = Instant::now();
                    let disp_id = disp_bg.load(Ordering::Relaxed).max(1);
                    let displays = cap.displays();
                    if let Some(d) = displays.iter().find(|d| d.id == disp_id).or_else(|| displays.first()) {
                        let scope = CaptureScope::FullScreen { display: d.id };
                        let bounds = [d.x, d.y, d.width, d.height];
                        if let Ok(plan) = plan_capture(&scope, bounds, &[])
                            && let Ok(frame) = cap.grab(d.id, &plan)
                        {
                            frame_seq += 1;
                            fps_window_frames += 1;
                            let elapsed = fps_window_start.elapsed().as_secs_f32();
                            if elapsed >= 1.0 {
                                current_fps = fps_window_frames as f32 / elapsed;
                                fps_window_frames = 0;
                                fps_window_start = Instant::now();
                            } else if current_fps == 0.0 && elapsed > 0.1 {
                                current_fps = fps_window_frames as f32 / elapsed;
                            }

                            let stats = LiveVideoStats {
                                fps: current_fps,
                                frame_seq,
                                last_kb: frame.jpeg.len() as f32 / 1024.0,
                                dims: (frame.width, frame.height),
                                active: true,
                            };

                            if let Ok(mut g) = ring_bg.lock() {
                                if g.frames.len() >= 4 {
                                    g.frames.pop_front();
                                }
                                g.frames.push_back((d.id, frame_seq, frame, Instant::now()));
                                g.stats = stats.clone();
                            }
                            if let Ok(mut s) = stats_bg.lock() {
                                *s = stats;
                            }
                        }
                    }

                    // Target ~4 fps (250 ms cadence) without hogging CPU.
                    let spent = tick_start.elapsed();
                    if spent < Duration::from_millis(250) {
                        thread::sleep(Duration::from_millis(250) - spent);
                    }
                }
            })
            .map_err(|e| format!("failed to spawn live video thread: {e}"))?;

        Ok((
            Self {
                direct,
                ring,
                target_display,
                stop_flag,
                last_returned_seq: 0,
                stats_handle: stats_handle.clone(),
            },
            stats_handle,
        ))
    }
}

impl Capture for LiveX11Capture {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.direct.displays()
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.direct.windows()
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        self.target_display.store(display.max(1), Ordering::Relaxed);

        // Hot-frame fast path for FullScreen capture: return only a NEWER frame than
        // `last_returned_seq` (never hand the model a stale pre-action frame twice!).
        if plan.keep.is_none()
            && let Ok(g) = self.ring.lock()
            && let Some((d_id, seq, frame, at)) = g.frames.back()
            && *d_id == display
            && *seq > self.last_returned_seq
            && at.elapsed() < Duration::from_millis(350)
        {
            self.last_returned_seq = *seq;
            return Ok(frame.clone());
        }

        // Private-mode masking, display switch, or waiting for fresh post-action frame -> direct grab.
        if let Ok(g) = self.ring.lock() {
            self.last_returned_seq = g.stats.frame_seq;
        }
        self.direct.grab(display, plan)
    }

    fn grab_zoom(
        &mut self,
        display: u32,
        plan: &CapturePlan,
        norm_rect: [f64; 4],
    ) -> Result<Frame, String> {
        self.direct.grab_zoom(display, plan, norm_rect)
    }
}
