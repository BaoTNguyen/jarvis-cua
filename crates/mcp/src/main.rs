//! Zero-GPUI MCP server (`jarvis-mcp`) for Jarvis CUA.
//!
//! Speaks JSON-RPC 2.0 over stdin/stdout (logs go to stderr only) so any external
//! Brain (any local or cloud VLM, or a host agent such as Claude) and separate Voice service can drive
//! Jarvis's live eyes, hands, AT-SPI2 refs, and always-hot background OS state.

mod annotate;
mod local_models;
mod stream;
mod world;

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use jarvis_core::backend::{Backends, Mapping, PlannedEvent, plan_events};
use jarvis_core::commands::{Button, Command, parse_line};
use jarvis_core::privacy::{CaptureScope, FrameGuard, plan_capture};
use jarvis_core::refs::Snapshot;
use jarvis_core::safety::{KillBindState, KillSwitch, Mode};
use jarvis_core::safety_gate::{self, VerdictKind};
use jarvis_core::watcher::FrameFingerprint;
use jarvis_platform::background::{BackgroundSession, start_background_session};
use jarvis_platform::lease::reap_leases;
use jarvis_platform::{fake_backends, live_or_fake_backends, start_global_killswitch};
use serde_json::{Value, json};

use crate::local_models::{
    LocalModelConfig, ground_target, query_omniparser, redact_pii_with_gliner,
};
use crate::world::{WorldObserver, format_full};

#[derive(Debug, Clone)]
enum ActionSig {
    Click { x: i64, y: i64, button: Button, count: u32 },
    Other(String),
}

impl ActionSig {
    fn from_cmd(cmd: &Command, raw: &str) -> Self {
        match cmd {
            Command::Click { x, y, button, count } => Self::Click {
                x: *x,
                y: *y,
                button: *button,
                count: *count,
            },
            Command::Double { x, y } => Self::Click {
                x: *x,
                y: *y,
                button: Button::Left,
                count: 2,
            },
            _ => Self::Other(raw.trim().to_string()),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Click { x: x1, y: y1, button: b1, count: c1 },
                Self::Click { x: x2, y: y2, button: b2, count: c2 },
            ) => b1 == b2 && c1 == c2 && (x1 - x2).abs() <= 6 && (y1 - y2).abs() <= 6,
            (Self::Other(a), Self::Other(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Default)]
struct LoopGuard {
    history: VecDeque<(ActionSig, bool, Option<FrameFingerprint>)>,
}

impl LoopGuard {
    fn is_stuck(&self, sig: &ActionSig) -> bool {
        let mut stale_hits = 0usize;
        let mut matching_fps: Vec<&FrameFingerprint> = Vec::new();
        for (prev, changed, fp) in self.history.iter().rev() {
            if prev.matches(sig) {
                if !*changed {
                    stale_hits += 1;
                }
                if let Some(f) = fp {
                    matching_fps.push(f);
                }
                // 1) Block after 2 identical no-change hits (genuine stuck action).
                if stale_hits >= 2 {
                    return true;
                }
                // 2) Block visual A <-> B toggle oscillation (frame returned to state from 2 turns ago).
                if matching_fps.len() >= 3 && !matching_fps[0].differs_structurally(matching_fps[2])
                {
                    return true;
                }
            } else if *changed {
                break;
            }
        }
        false
    }

    fn record(&mut self, sig: ActionSig, screen_changed: bool, post_fp: Option<FrameFingerprint>) {
        if self.history.len() >= 12 {
            self.history.pop_front();
        }
        self.history.push_back((sig, screen_changed, post_fp));
    }
}

struct ServerState {
    mode: Mode,
    display: u32,
    backends: Backends,
    bg_session: Option<BackgroundSession>,
    kill: Arc<Mutex<KillSwitch>>,
    world: WorldObserver,
    last_snapshot: Option<Snapshot>,
    last_look_active_window: Option<String>,
    last_pointer_screen_xy: Option<(f64, f64)>,
    last_trail_screen_pts: Vec<(f64, f64)>,
    last_changed_bbox_norm: Option<([u32; 4], f64)>,
    som_map: HashMap<u32, (f64, f64)>,
    loop_guard: LoopGuard,
    local_models: LocalModelConfig,
}

impl ServerState {
    fn new(
        live: bool,
        background: bool,
        display: u32,
        use_fakes: bool,
        local_models: LocalModelConfig,
    ) -> Result<Self, String> {
        let kill = Arc::new(Mutex::new(KillSwitch::default()));
        let bind_state = Arc::new(Mutex::new(KillBindState::default()));
        if !use_fakes {
            start_global_killswitch(kill.clone(), bind_state);
        }

        let (backends, bg_session, mode) = if use_fakes {
            (fake_backends(), None, Mode::DryRun)
        } else if background {
            let (b, sess) = start_background_session()?;
            (b, Some(sess), Mode::Background)
        } else {
            let (b, _is_live, note) = live_or_fake_backends();
            eprintln!("[jarvis-mcp] {note}");
            let m = if live { Mode::Drive } else { Mode::DryRun };
            (b, None, m)
        };

        Ok(Self {
            mode,
            display: display.max(1),
            backends,
            bg_session,
            kill,
            world: WorldObserver::new(),
            last_snapshot: None,
            last_look_active_window: None,
            last_pointer_screen_xy: None,
            last_trail_screen_pts: Vec::new(),
            last_changed_bbox_norm: None,
            som_map: HashMap::new(),
            loop_guard: LoopGuard::default(),
            local_models,
        })
    }

    fn is_killed(&self) -> bool {
        self.kill.lock().map(|k| k.stopped()).unwrap_or(false)
    }

    fn capture_frame(
        &mut self,
        display_override: Option<u32>,
        zoom_norm: Option<[f64; 4]>,
    ) -> Result<(jarvis_core::backend::Frame, Mapping, [f64; 4]), String> {
        let target_id = display_override.unwrap_or(self.display).max(1);
        let displays = self.backends.capture.displays();
        let d = displays
            .iter()
            .find(|d| d.id == target_id)
            .or_else(|| displays.first())
            .ok_or("no displays available")?;
        let scope = CaptureScope::FullScreen { display: d.id };
        let bounds = [d.x, d.y, d.width, d.height];
        let windows = self.backends.capture.windows();
        let cap_plan =
            plan_capture(&scope, bounds, &windows).map_err(|r| format!("capture refused: {r:?}"))?;
        let mut guard = FrameGuard::new(&scope);

        let (frame, region) = if let Some(rect) = zoom_norm {
            let [nx1, ny1, nx2, ny2] = rect;
            let z_region = [
                cap_plan.region[0] + nx1 * cap_plan.region[2],
                cap_plan.region[1] + ny1 * cap_plan.region[3],
                (nx2 - nx1) * cap_plan.region[2],
                (ny2 - ny1) * cap_plan.region[3],
            ];
            (
                self.backends.capture.grab_zoom(d.id, &cap_plan, rect)?,
                z_region,
            )
        } else {
            (self.backends.capture.grab(d.id, &cap_plan)?, cap_plan.region)
        };

        if !guard.allow(frame.owner, self.backends.probe.as_ref()) {
            return Err("FrameGuard tripped on PID reuse".into());
        }
        let mapping = Mapping {
            region,
            frame: [frame.width, frame.height],
        };
        Ok((frame, mapping, cap_plan.region))
    }

    /// Follows whichever monitor currently holds the active OS window (by center point)
    /// so clicks, captures, and SoM overlays never stay stuck on Monitor 1 when an app
    /// opens or focuses on Monitor 2. Returns `true` if `self.display` changed.
    fn sync_display_to_active_window(&mut self) -> bool {
        let wins = self.backends.capture.windows();
        let disps = self.backends.capture.displays();
        let Some(active) = wins.iter().find(|w| w.active) else {
            return false;
        };
        let cx = active.rect[0] + active.rect[2] / 2.0;
        let cy = active.rect[1] + active.rect[3] / 2.0;
        if let Some(d) = disps
            .iter()
            .find(|d| cx >= d.x && cx < d.x + d.width && cy >= d.y && cy < d.y + d.height)
            && d.id != self.display
        {
            self.display = d.id;
            return true;
        }
        false
    }

    fn refresh_mapping_for_current_display(&self, coord_space: &str, fallback: Mapping) -> Mapping {
        let disps = self.backends.capture.displays();
        let Some(d) = disps.iter().find(|d| d.id == self.display) else {
            return fallback;
        };
        let region = [d.x, d.y, d.width, d.height];
        if coord_space.eq_ignore_ascii_case("norm1000") {
            Mapping {
                region,
                frame: [1000, 1000],
            }
        } else {
            Mapping {
                region,
                frame: fallback.frame,
            }
        }
    }

    fn handle_tool(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "desktop_context" => {
                let snap = self.world.observe(self.backends.capture.as_ref());
                let raw = format!(
                    "MODE: {:?} | ACTIVE_DISPLAY: D{}\n{}",
                    self.mode,
                    self.display,
                    format_full(&snap)
                );
                let text = redact_pii_with_gliner(&self.local_models, &raw);
                Ok(json!({ "content": [{ "type": "text", "text": text }] }))
            }
            "desktop_look" => {
                let disp = args["display"].as_u64().map(|n| n as u32);
                if let Some(d) = disp {
                    if d.max(1) != self.display {
                        self.last_pointer_screen_xy = None;
                    }
                    self.display = d.max(1);
                }
                let annotate = args["annotate"].as_bool().unwrap_or(false);
                let zoom = args["zoom"].as_array().and_then(|arr| {
                    if arr.len() == 4 {
                        Some([
                            arr[0].as_f64()?,
                            arr[1].as_f64()?,
                            arr[2].as_f64()?,
                            arr[3].as_f64()?,
                        ])
                    } else {
                        None
                    }
                });
                let wait_change_ms = args["wait_for_change_ms"].as_u64().unwrap_or(0).min(5_000);
                if disp.is_none() && self.mode != Mode::DryRun {
                    self.sync_display_to_active_window();
                }
                let t_cap = Instant::now();
                let (mut frame, mut mapping, _) = self.capture_frame(disp, zoom)?;
                if wait_change_ms > 0 {
                    let base_fp = FrameFingerprint::from_jpeg(&frame.jpeg);
                    let deadline = Instant::now() + Duration::from_millis(wait_change_ms);
                    while Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(80));
                        if let Ok((nf, nm, _)) = self.capture_frame(disp, zoom) {
                            let nfp = FrameFingerprint::from_jpeg(&nf.jpeg);
                            if nfp.differs_from(&base_fp) {
                                frame = nf;
                                mapping = nm;
                                break;
                            }
                        }
                    }
                }
                let capture_ms = t_cap.elapsed().as_secs_f64() * 1000.0;

                let obs_snap = self.world.observe(self.backends.capture.as_ref());
                let active_app_filter: Option<String> = obs_snap
                    .windows
                    .iter()
                    .find(|w| w.active)
                    .map(|w| w.app.clone());
                self.last_look_active_window = obs_snap.active_window;

                // Optional Set-of-Mark (SoM) numbered overlay scoped to the active window's app
                let t_som = Instant::now();
                let mut som_boxes: Vec<(u32, [u32; 4])> = Vec::new();
                let mut som_legend: Vec<String> = Vec::new();
                if annotate {
                    self.som_map.clear();
                    if let Some(ref mut drv) = self.backends.ref_driver
                        && let Some(ref app_q) = active_app_filter
                        && let Ok(snap) = drv.snapshot(Some(app_q.as_str()), true)
                    {
                        let [rx, ry, rw, rh] = mapping.region;
                        let fw = frame.width.max(1) as f64;
                        let fh = frame.height.max(1) as f64;
                        let mut seen_centers: Vec<(f64, f64)> = Vec::new();
                        let mut next_id = 1u32;
                        for entry in snap.refs.values() {
                            if next_id > 60 {
                                break;
                            }
                            let Some([bx, by, bw, bh]) = entry.bounds else {
                                continue;
                            };
                            if bw < 6.0 || bh < 6.0 || bw > rw * 0.85 || bh > rh * 0.85 {
                                continue;
                            }
                            let cx = bx + bw / 2.0;
                            let cy = by + bh / 2.0;
                            if cx < rx || cx >= rx + rw || cy < ry || cy >= ry + rh {
                                continue;
                            }
                            if seen_centers
                                .iter()
                                .any(|&(ox, oy)| (ox - cx).abs() < 12.0 && (oy - cy).abs() < 12.0)
                            {
                                continue;
                            }
                            seen_centers.push((cx, cy));
                            let ix = (((bx - rx) / rw) * fw).clamp(0.0, fw - 1.0) as u32;
                            let iy = (((by - ry) / rh) * fh).clamp(0.0, fh - 1.0) as u32;
                            let iw = ((bw / rw) * fw).clamp(4.0, fw - ix as f64) as u32;
                            let ih = ((bh / rh) * fh).clamp(4.0, fh - iy as f64) as u32;
                            som_boxes.push((next_id, [ix, iy, iw, ih]));
                            self.som_map.insert(next_id, (cx, cy));
                            let lbl: String = if entry.name.trim().is_empty() {
                                entry.role.clone()
                            } else {
                                entry.name.trim().chars().take(24).collect()
                            };
                            let nx = (((cx - rx) / rw.max(1.0)) * 1000.0).clamp(0.0, 1000.0).round() as i64;
                            let ny = (((cy - ry) / rh.max(1.0)) * 1000.0).clamp(0.0, 1000.0).round() as i64;
                            som_legend.push(format!("#{next_id}@({nx},{ny}) {lbl:?}"));
                            next_id += 1;
                        }
                    }
                    // Vision SoM fallback via OmniParser V2 when AT-SPI2 has < 3 elements (Electron/canvas)
                    if som_boxes.len() < 3 && self.local_models.omniparser_url.is_some() {
                        let [rx, ry, rw, rh] = mapping.region;
                        let fw = frame.width.max(1) as f64;
                        let fh = frame.height.max(1) as f64;
                        let mut next_id = (som_boxes.len() as u32) + 1;
                        for ([nx1, ny1, nx2, ny2], lbl) in
                            query_omniparser(&self.local_models, &frame.jpeg, rh)
                        {
                            if next_id > 60 {
                                break;
                            }
                            let ix = (nx1 * fw).clamp(0.0, fw - 1.0) as u32;
                            let iy = (ny1 * fh).clamp(0.0, fh - 1.0) as u32;
                            let iw = ((nx2 - nx1) * fw).clamp(4.0, fw - ix as f64) as u32;
                            let ih = ((ny2 - ny1) * fh).clamp(4.0, fh - iy as f64) as u32;
                            let cx = rx + ((nx1 + nx2) * 0.5) * rw;
                            let cy = ry + ((ny1 + ny2) * 0.5) * rh;
                            let ncx = (((nx1 + nx2) * 0.5) * 1000.0).clamp(0.0, 1000.0).round() as i64;
                            let ncy = (((ny1 + ny2) * 0.5) * 1000.0).clamp(0.0, 1000.0).round() as i64;
                            som_boxes.push((next_id, [ix, iy, iw, ih]));
                            self.som_map.insert(next_id, (cx, cy));
                            if lbl.starts_with("icon(") {
                                som_legend.push(format!("#{next_id}@({ncx},{ncy})"));
                            } else {
                                som_legend.push(format!("#{next_id}@({ncx},{ncy}) {lbl:?}"));
                            }
                            next_id += 1;
                        }
                    }
                }

                let som_ms = t_som.elapsed().as_secs_f64() * 1000.0;
                let t_ann = Instant::now();
                // Project last-action crosshair into the outgoing image; keep CHANGED_BBOX as text
                // telemetry only so dashed diff/trail lines are never mistaken for canvas drawings.
                let [rx, ry, rw, rh] = mapping.region;
                let fw = frame.width.max(1) as f64;
                let fh = frame.height.max(1) as f64;
                let mut marker_note = String::new();
                let crosshair_px = self.last_pointer_screen_xy.and_then(|(sx, sy)| {
                    if rw <= 0.0 || rh <= 0.0 || sx < rx || sx >= rx + rw || sy < ry || sy >= ry + rh {
                        return None;
                    }
                    let u = ((sx - rx) / rw).clamp(0.0, 1.0);
                    let v = ((sy - ry) / rh).clamp(0.0, 1.0);
                    let px = (u * fw).round() as u32;
                    let py = (v * fh).round() as u32;
                    let nx = (u * 1000.0).round() as i64;
                    let ny = (v * 1000.0).round() as i64;
                    marker_note = format!(
                        "\nLAST_ACTION_MARKER: magenta crosshair at ({nx}, {ny}) in 0..1000"
                    );
                    Some((px, py))
                });
                if zoom.is_none()
                    && let Some(([nx1, ny1, nx2, ny2], pct)) = self.last_changed_bbox_norm
                {
                    marker_note.push_str(&format!(
                        "\nCHANGED_BBOX: [{nx1}, {ny1}, {nx2}, {ny2}] (area={pct:.1}%)"
                    ));
                }

                let out_jpeg = if crosshair_px.is_some() || !som_boxes.is_empty() {
                    annotate::annotate_jpeg(&frame.jpeg, crosshair_px, &som_boxes, None, &[])
                        .unwrap_or_else(|_| frame.jpeg.clone())
                } else {
                    frame.jpeg.clone()
                };
                let annotate_ms = t_ann.elapsed().as_secs_f64() * 1000.0;

                let b64 = base64::engine::general_purpose::STANDARD.encode(&out_jpeg);
                let piggyback = self.world.render_piggyback(self.backends.capture.as_ref());
                let som_note = if som_legend.is_empty() {
                    String::new()
                } else {
                    format!("\nSOM_ELEMENTS: {}", som_legend.join(" | "))
                };
                let header = format!(
                    "FRAME: {}x{} JPEG ({:.1} KB) | MODE: {:?} | DISPLAY: D{}\nTIMING: capture={capture_ms:.1}ms som={som_ms:.1}ms annotate={annotate_ms:.1}ms{}{}\n{}",
                    frame.width,
                    frame.height,
                    out_jpeg.len() as f64 / 1024.0,
                    self.mode,
                    self.display,
                    marker_note,
                    som_note,
                    piggyback
                );
                Ok(json!({
                    "content": [
                        { "type": "text", "text": header },
                        { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                    ]
                }))
            }
            "desktop_snapshot" => {
                let app = args["app"].as_str();
                let filter = args["filter"].as_str().unwrap_or("");
                let interactive = args["interactive_only"].as_bool().unwrap_or(true);
                let max_lines = args["max_lines"].as_u64().unwrap_or(40).clamp(1, 200) as usize;
                let piggyback = self.world.render_piggyback(self.backends.capture.as_ref());

                let Some(ref mut drv) = self.backends.ref_driver else {
                    return Err("AT-SPI2 RefDriver unavailable in this environment".into());
                };
                let snap = drv.snapshot(app, interactive)?;
                let lines = snap.render_compact(filter, max_lines);
                let raw = format!(
                    "SNAPSHOT {} (app={:?}, complete={}, {}/{} refs):\n{}\n\n{}",
                    snap.snapshot_id,
                    snap.app,
                    snap.complete,
                    lines.len(),
                    snap.refs.len(),
                    lines.join("\n"),
                    piggyback
                );
                let text = redact_pii_with_gliner(&self.local_models, &raw);
                self.last_snapshot = Some(snap);
                Ok(json!({ "content": [{ "type": "text", "text": text }] }))
            }
            "desktop_act" => {
                if self.is_killed() {
                    return Err("Kill-switch is active (M4 / Esc×2).".into());
                }
                let confirm_approved = args["confirm"].as_bool().unwrap_or(false);
                let return_frame = args["return_frame"].as_bool().unwrap_or(false);
                let coord_space = args["coord_space"].as_str().unwrap_or("pixels");
                let target_window = args["target_window"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let cmds_val = args["commands"]
                    .as_array()
                    .ok_or("`commands` must be an array of canonical command strings")?;
                if cmds_val.is_empty() || cmds_val.len() > 12 {
                    return Err("`commands` must contain 1 to 12 strings".into());
                }

                let t_act_start = Instant::now();
                if self.mode != Mode::DryRun {
                    self.sync_display_to_active_window();
                }
                let (frame, raw_mapping, _) = self.capture_frame(None, None)?;
                let mut mapping = if coord_space.eq_ignore_ascii_case("norm1000") {
                    Mapping {
                        region: raw_mapping.region,
                        frame: [1000, 1000],
                    }
                } else {
                    raw_mapping
                };
                let prev_fp = FrameFingerprint::from_jpeg(&frame.jpeg);
                let mut results = Vec::new();
                let mut acted = false;
                let mut focused_in_batch = false;
                let mut batch_sigs = Vec::new();

                if let Some(ref win_q) = target_window
                    && self.mode != Mode::DryRun
                {
                    let focus_ev = [PlannedEvent::FocusWindow {
                        query: win_q.clone(),
                    }];
                    let _ = self.backends.input.post(&focus_ev, self.mode, None);
                    std::thread::sleep(Duration::from_millis(60));
                    if self.sync_display_to_active_window() {
                        mapping = self.refresh_mapping_for_current_display(coord_space, mapping);
                    }
                    focused_in_batch = true;
                    results.push(format!("FOCUS_LOCK: \"{win_q}\""));
                } else if self.mode != Mode::DryRun
                    && let Some(ref expected_aw) = self.last_look_active_window
                    && let Some(first_str) = cmds_val.first().and_then(|v| v.as_str())
                    && let Ok(first_cmd) = parse_line(first_str)
                    && matches!(
                        first_cmd,
                        Command::Click { .. } | Command::Double { .. } | Command::Drag { .. }
                    )
                {
                    let now_aw = self.world.observe(self.backends.capture.as_ref()).active_window;
                    if let Some(ref cur_aw) = now_aw
                        && cur_aw != expected_aw
                    {
                        return Err(format!(
                            "STALE_OBSERVATION: active window changed since desktop_look (was {expected_aw}, now {cur_aw}); re-observe or focus before clicking"
                        ));
                    }
                }

                for item in cmds_val {
                    if self.is_killed() {
                        results.push("ABORTED: kill-switch / barge-in triggered mid-batch".into());
                        break;
                    }
                    let line = item
                        .as_str()
                        .ok_or("each item in `commands` must be a string")?;
                    let cmd = parse_line(line).map_err(|e| format!("parse error in '{line}': {e}"))?;
                    if cmd.is_mutating() {
                        let sig = ActionSig::from_cmd(&cmd, line);
                        if self.loop_guard.is_stuck(&sig) {
                            results.push(format!(
                                "LOOP_DETECTED: '{line}' repeated after consecutive SCREEN_CHANGED=false turns; use `desktop_snapshot` or `desktop_look` with `zoom` instead"
                            ));
                            break;
                        }
                        batch_sigs.push(sig);
                    }
                    let verdict = safety_gate::evaluate(&cmd);
                    match verdict.kind {
                        VerdictKind::Deny => {
                            results.push(format!("DENIED: {line} ({})", verdict.reason));
                            break;
                        }
                        VerdictKind::Confirm if self.mode != Mode::DryRun && !confirm_approved => {
                            results.push(format!(
                                "CONFIRM_REQUIRED: {line} ({}). Re-run with `confirm: true` after user approval.",
                                verdict.reason
                            ));
                            break;
                        }
                        _ => {}
                    }

                    if let Command::Wait { ms } = &cmd {
                        let capped = (*ms).min(2_000);
                        if self.mode == Mode::DryRun {
                            results.push(format!("WAITED: {capped}ms"));
                        } else if capped <= 300 {
                            std::thread::sleep(Duration::from_millis(capped));
                            results.push(format!("WAITED: {capped}ms"));
                        } else {
                            // Smart `wait_until_still` (localdive pattern): poll every 50ms and
                            // return early once the screen changes and settles for 200ms.
                            let t_wait = Instant::now();
                            let deadline = t_wait + Duration::from_millis(capped);
                            let mut saw_change = false;
                            let mut still_ticks = 0u32;
                            let mut last_fp = prev_fp.clone();
                            while Instant::now() < deadline && !self.is_killed() {
                                std::thread::sleep(Duration::from_millis(50));
                                if let Ok((nf, _, _)) = self.capture_frame(None, None) {
                                    let nfp = FrameFingerprint::from_jpeg(&nf.jpeg);
                                    if nfp.differs_structurally(&prev_fp) {
                                        saw_change = true;
                                    }
                                    if nfp.differs_structurally(&last_fp) {
                                        still_ticks = 0;
                                    } else {
                                        still_ticks += 1;
                                    }
                                    last_fp = nfp;
                                    if saw_change && still_ticks >= 4 {
                                        break;
                                    }
                                }
                            }
                            let elapsed = t_wait.elapsed().as_millis();
                            results.push(format!("WAITED: {elapsed}ms (settled={saw_change})"));
                        }
                        continue;
                    }

                    if let Command::ClickTarget { description, button } = &cmd {
                        if self.mode == Mode::DryRun {
                            results.push(format!(
                                "DRY-RUN: semantic/local-ground click \"{description}\" (AT-SPI2 -> {})",
                                self.local_models.grounder_model
                            ));
                            continue;
                        }
                        // Fast path 1 (<25ms, 0 VLM): try local AT-SPI2 semantic button match first.
                        let mut matched_atspi = false;
                        if *button == Button::Left
                            && let Some(ref mut drv) = self.backends.ref_driver
                            && let Ok(snap) = drv.snapshot(None, true)
                        {
                            let q = description.trim().to_ascii_lowercase();
                            let exact: Vec<_> = snap
                                .refs
                                .values()
                                .filter(|e| !e.name.is_empty() && e.name.trim().to_ascii_lowercase() == q)
                                .collect();
                            let candidate = if exact.len() == 1 {
                                Some(exact[0].clone())
                            } else if exact.is_empty() {
                                let sub: Vec<_> = snap
                                    .refs
                                    .values()
                                    .filter(|e| e.name.to_ascii_lowercase().contains(&q))
                                    .collect();
                                (sub.len() == 1).then(|| sub[0].clone())
                            } else {
                                None
                            };
                            if let Some(entry) = candidate {
                                let ok = entry
                                    .address
                                    .as_deref()
                                    .and_then(|a| drv.invoke_action(a).ok())
                                    .unwrap_or(false);
                                if ok {
                                    acted = true;
                                    matched_atspi = true;
                                    results.push(format!(
                                        "SENT: atspi match \"{description}\" -> DoAction on {} ({:?})",
                                        entry.ref_id, entry.name
                                    ));
                                } else if let Some([x, y, w, h]) = entry.bounds {
                                    let ev = [PlannedEvent::Click {
                                        x: x + w / 2.0,
                                        y: y + h / 2.0,
                                        button: Button::Left,
                                        count: 1,
                                    }];
                                    let via = self.backends.input.post(&ev, self.mode, None)?;
                                    acted = true;
                                    matched_atspi = true;
                                    results.push(format!(
                                        "SENT: atspi bounds match \"{description}\" -> {} via {via}",
                                        entry.ref_id
                                    ));
                                }
                            }
                        }
                        if matched_atspi {
                            continue;
                        }
                        // Fast path 2: configured visual grounder on hot 1280x720 frame.
                        let (gx, gy) = ground_target(
                            &self.local_models,
                            description,
                            &frame.jpeg,
                            [frame.width, frame.height],
                        )?;
                        let (sx, sy) = mapping.to_screen(gx, gy);
                        let ev = [PlannedEvent::Click {
                            x: sx,
                            y: sy,
                            button: *button,
                            count: 1,
                        }];
                        let via = self.backends.input.post(&ev, self.mode, None)?;
                        acted = true;
                        results.push(format!(
                            "SENT: click \"{description}\" -> ({gx}, {gy}) via {} + {via}",
                            self.local_models.grounder_model
                        ));
                        continue;
                    }

                    if let Command::ClickRef { ref_id } = &cmd {
                        let entry = self
                            .last_snapshot
                            .as_ref()
                            .and_then(|s| s.refs.get(ref_id))
                            .cloned()
                            .ok_or_else(|| format!("STALE_REF: unknown ref {ref_id}; call desktop_snapshot first"))?;
                        if self.mode == Mode::DryRun {
                            results.push(format!("DRY-RUN: semantic click {ref_id} ({:?})", entry.name));
                            continue;
                        }
                        let semantic_ok = if let (Some(addr), Some(drv)) =
                            (entry.address.as_deref(), self.backends.ref_driver.as_mut())
                        {
                            drv.invoke_action(addr).unwrap_or(false)
                        } else {
                            false
                        };
                        if semantic_ok {
                            acted = true;
                            results.push(format!("SENT: atspi DoAction on {ref_id} ({:?})", entry.name));
                        } else if let Some([x, y, w, h]) = entry.bounds {
                            let ev = [PlannedEvent::Click {
                                x: x + w / 2.0,
                                y: y + h / 2.0,
                                button: Button::Left,
                                count: 1,
                            }];
                            let via = self.backends.input.post(&ev, self.mode, None)?;
                            acted = true;
                            results.push(format!("SENT: bounds click {ref_id} via {via}"));
                        } else {
                            return Err(format!("ref {ref_id} has no semantic action or bounds"));
                        }
                        continue;
                    }

                    if let Command::TypeRef { ref_id, text } = &cmd {
                        let entry = self
                            .last_snapshot
                            .as_ref()
                            .and_then(|s| s.refs.get(ref_id))
                            .cloned()
                            .ok_or_else(|| format!("STALE_REF: unknown ref {ref_id}; call desktop_snapshot first"))?;
                        if self.mode == Mode::DryRun {
                            results.push(format!("DRY-RUN: semantic type {ref_id} ({:?})", entry.name));
                            continue;
                        }
                        let semantic_ok = if let (Some(addr), Some(drv)) =
                            (entry.address.as_deref(), self.backends.ref_driver.as_mut())
                        {
                            drv.set_text(addr, text).unwrap_or(false)
                        } else {
                            false
                        };
                        if semantic_ok {
                            acted = true;
                            results.push(format!("SENT: atspi SetText on {ref_id} ({:?})", entry.name));
                        } else if let Some([x, y, w, h]) = entry.bounds {
                            let ev = [
                                PlannedEvent::Click {
                                    x: x + w / 2.0,
                                    y: y + h / 2.0,
                                    button: Button::Left,
                                    count: 1,
                                },
                                PlannedEvent::Type { text: text.clone() },
                            ];
                            let via = self.backends.input.post(&ev, self.mode, None)?;
                            acted = true;
                            results.push(format!("SENT: bounds click+type {ref_id} via {via}"));
                        } else {
                            return Err(format!("ref {ref_id} has no semantic text setter or bounds"));
                        }
                        continue;
                    }

                    if let Command::PressElement { n } = &cmd {
                        let &(sx, sy) = self.som_map.get(n).ok_or_else(|| {
                            format!("unknown Set-of-Mark element #{n}; call desktop_look with annotate=true first")
                        })?;
                        if self.mode == Mode::DryRun {
                            results.push(format!("DRY-RUN: click #{n} ({sx:.0}, {sy:.0})"));
                        } else {
                            let ev = [PlannedEvent::Click {
                                x: sx,
                                y: sy,
                                button: Button::Left,
                                count: 1,
                            }];
                            let via = self.backends.input.post(&ev, self.mode, None)?;
                            self.last_pointer_screen_xy = Some((sx, sy));
                            acted = true;
                            results.push(format!("SENT: click #{n} via {via}"));
                        }
                        continue;
                    }

                    if let Command::TypeElement { n, text } = &cmd {
                        let &(sx, sy) = self.som_map.get(n).ok_or_else(|| {
                            format!("unknown Set-of-Mark element #{n}; call desktop_look with annotate=true first")
                        })?;
                        if self.mode == Mode::DryRun {
                            results.push(format!("DRY-RUN: type #{n} ({sx:.0}, {sy:.0})"));
                        } else {
                            let ev = [
                                PlannedEvent::Click {
                                    x: sx,
                                    y: sy,
                                    button: Button::Left,
                                    count: 1,
                                },
                                PlannedEvent::Type { text: text.clone() },
                            ];
                            let via = self.backends.input.post(&ev, self.mode, None)?;
                            self.last_pointer_screen_xy = Some((sx, sy));
                            acted = true;
                            results.push(format!("SENT: type #{n} via {via}"));
                        }
                        continue;
                    }

                    let planned = if focused_in_batch
                        && let Command::Scroll { dx, dy, .. } = &cmd
                    {
                        vec![PlannedEvent::ScrollHere { dx: *dx, dy: *dy }]
                    } else {
                        plan_events(&cmd, &mapping)
                    };
                    if matches!(cmd, Command::FocusWindow { .. }) {
                        focused_in_batch = true;
                    }

                    if self.mode == Mode::DryRun {
                        results.push(format!("DRY-RUN: {line} ({} events)", planned.len()));
                    } else {
                        let via = self.backends.input.post(&planned, self.mode, None)?;
                        acted = true;
                        for ev in &planned {
                            match ev {
                                PlannedEvent::Click { x, y, .. } | PlannedEvent::Move { x, y } => {
                                    self.last_pointer_screen_xy = Some((*x, *y));
                                    self.last_trail_screen_pts.clear();
                                }
                                PlannedEvent::Drag { x1, y1, x2, y2 } => {
                                    self.last_pointer_screen_xy = Some((*x2, *y2));
                                    self.last_trail_screen_pts = vec![(*x1, *y1), (*x2, *y2)];
                                }
                                PlannedEvent::Stroke { points } => {
                                    if let Some(&(x, y)) = points.last() {
                                        self.last_pointer_screen_xy = Some((x, y));
                                    }
                                    self.last_trail_screen_pts = points.clone();
                                }
                                PlannedEvent::Open { .. } | PlannedEvent::FocusWindow { .. } => {
                                    self.last_pointer_screen_xy = None;
                                    self.last_trail_screen_pts.clear();
                                }
                                _ => {}
                            }
                        }
                        // Auto-follow display if focus or open switched to another monitor
                        if matches!(&cmd, Command::FocusWindow { .. } | Command::Open { .. }) {
                            std::thread::sleep(Duration::from_millis(80));
                            if self.sync_display_to_active_window() {
                                mapping =
                                    self.refresh_mapping_for_current_display(coord_space, mapping);
                            }
                        }
                        results.push(format!("SENT: {line} via {via}"));
                    }
                }

                // Stability-gated post-action settle & pre/post changed-region diff bbox.
                let act_exec_ms = t_act_start.elapsed().as_secs_f64() * 1000.0;
                let t_settle = Instant::now();
                let mut screen_changed = false;
                let mut post_frame_opt: Option<(jarvis_core::backend::Frame, Mapping)> = None;
                self.last_changed_bbox_norm = None;
                if acted && self.mode != Mode::DryRun {
                    let is_nav_batch = cmds_val.iter().filter_map(|v| v.as_str()).any(|l| {
                        let ll = l.trim().to_ascii_lowercase();
                        ll.starts_with("open ") || ll.starts_with("launch ")
                    }) || (cmds_val
                        .iter()
                        .filter_map(|v| v.as_str())
                        .any(|l| l.to_ascii_lowercase().contains("ctrl+l"))
                        && cmds_val.iter().filter_map(|v| v.as_str()).any(|l| {
                            let ll = l.to_ascii_lowercase();
                            ll.contains("press enter") || ll.contains("press return")
                        }));
                    let settle_budget_ms = if is_nav_batch { 1500 } else { 500 };
                    let min_still_ticks = if is_nav_batch { 3 } else { 2 };
                    let max_unchanged_polls = if is_nav_batch { 24 } else { 4 };
                    let deadline = Instant::now() + Duration::from_millis(settle_budget_ms);
                    let mut last_fp = prev_fp.clone();
                    let mut still_ticks = 0u32;
                    let mut polls = 0u32;
                    while Instant::now() < deadline && !self.is_killed() {
                        std::thread::sleep(Duration::from_millis(35));
                        polls += 1;
                        if let Ok((nf, nm, _)) = self.capture_frame(None, None) {
                            let nfp = FrameFingerprint::from_jpeg(&nf.jpeg);
                            if nfp.differs_from(&prev_fp) {
                                screen_changed = true;
                            }
                            if nfp.differs_structurally(&last_fp) {
                                still_ticks = 0;
                            } else {
                                still_ticks += 1;
                            }
                            last_fp = nfp;
                            post_frame_opt = Some((nf, nm));
                            if (screen_changed && still_ticks >= min_still_ticks)
                                || (!screen_changed && polls >= max_unchanged_polls)
                            {
                                break;
                            }
                        }
                    }
                    if let Some((ref pf, _)) = post_frame_opt {
                        self.last_changed_bbox_norm =
                            annotate::compute_changed_bbox(&frame.jpeg, &pf.jpeg);
                        if self.last_changed_bbox_norm.is_some() {
                            screen_changed = true;
                        }
                    }
                    let post_fp = post_frame_opt
                        .as_ref()
                        .map(|(pf, _)| FrameFingerprint::from_jpeg(&pf.jpeg));
                    let obs_snap_pre = self.world.observe(self.backends.capture.as_ref());
                    let window_changed = obs_snap_pre.active_window != self.last_look_active_window;
                    let click_only = !batch_sigs.is_empty()
                        && batch_sigs
                            .iter()
                            .all(|s| matches!(s, ActionSig::Click { .. }));
                    // On click-only batches with no window/title change, a <0.55% diff (1-3 grid
                    // cells) is typically just the OS cursor moving or a hover underline, not a
                    // real navigation/state change. Treating it as SCREEN_CHANGED=false lets
                    // auto-zoom and LoopGuard kick in instead of looping on missed small links.
                    let min_area = if click_only && !window_changed {
                        0.55
                    } else {
                        0.15
                    };
                    let meaningful_change = window_changed
                        || (screen_changed
                            && self
                                .last_changed_bbox_norm
                                .map(|(_, pct)| pct >= min_area)
                                .unwrap_or(post_frame_opt.is_none()));
                    screen_changed = meaningful_change;
                    // Record each distinct command signature at most once per batch so a single
                    // multi-step batch (e.g. 5x `press space`) never self-triggers A<->B oscillation
                    // against its own identical post-batch `post_fp`.
                    let mut recorded: Vec<ActionSig> = Vec::new();
                    for sig in batch_sigs {
                        if !recorded.iter().any(|r| r.matches(&sig)) {
                            self.loop_guard
                                .record(sig.clone(), meaningful_change, post_fp.clone());
                            recorded.push(sig);
                        }
                    }
                }
                let settle_ms = t_settle.elapsed().as_secs_f64() * 1000.0;
                let bbox_line = self
                    .last_changed_bbox_norm
                    .map(|([nx1, ny1, nx2, ny2], pct)| {
                        format!("\nCHANGED_BBOX: [{nx1}, {ny1}, {nx2}, {ny2}] (area={pct:.1}%)")
                    })
                    .unwrap_or_default();

                let obs_snap = self.world.observe(self.backends.capture.as_ref());
                self.last_look_active_window = obs_snap.active_window.clone();
                let piggyback = self.world.render_piggyback(self.backends.capture.as_ref());
                // Always invalidate stale Set-of-Mark boxes after acting so a hallucinated `click #1`
                // can never click a stale close/window button from an earlier frame.
                self.som_map.clear();

                if return_frame {
                    // If the action caused a window to activate on another monitor (e.g. Brave
                    // profile picker on D1 opening Brave on D2), switch display and recapture it!
                    let switched_disp = self.mode != Mode::DryRun && self.sync_display_to_active_window();
                    let (pf, pm) = if switched_disp {
                        let (nf, nm, _) = self.capture_frame(None, None)?;
                        (nf, nm)
                    } else {
                        match post_frame_opt {
                            Some(pair) => pair,
                            None => {
                                let (nf, nm, _) = self.capture_frame(None, None)?;
                                (nf, nm)
                            }
                        }
                    };
                    let [rx, ry, rw, rh] = pm.region;
                    let fw = pf.width.max(1) as f64;
                    let fh = pf.height.max(1) as f64;
                    let mut som_boxes: Vec<(u32, [u32; 4])> = Vec::new();
                    let mut som_legend: Vec<String> = Vec::new();
                    if self.local_models.omniparser_url.is_some() {
                        let mut next_id = 1u32;
                        for ([nx1, ny1, nx2, ny2], lbl) in
                            query_omniparser(&self.local_models, &pf.jpeg, rh)
                        {
                            if next_id > 60 {
                                break;
                            }
                            let ix = (nx1 * fw).clamp(0.0, fw - 1.0) as u32;
                            let iy = (ny1 * fh).clamp(0.0, fh - 1.0) as u32;
                            let iw = ((nx2 - nx1) * fw).clamp(4.0, fw - ix as f64) as u32;
                            let ih = ((ny2 - ny1) * fh).clamp(4.0, fh - iy as f64) as u32;
                            let cx = rx + ((nx1 + nx2) * 0.5) * rw;
                            let cy = ry + ((ny1 + ny2) * 0.5) * rh;
                            let ncx = (((nx1 + nx2) * 0.5) * 1000.0).clamp(0.0, 1000.0).round() as i64;
                            let ncy = (((ny1 + ny2) * 0.5) * 1000.0).clamp(0.0, 1000.0).round() as i64;
                            som_boxes.push((next_id, [ix, iy, iw, ih]));
                            self.som_map.insert(next_id, (cx, cy));
                            if lbl.starts_with("icon(") {
                                som_legend.push(format!("#{next_id}@({ncx},{ncy})"));
                            } else {
                                som_legend.push(format!("#{next_id}@({ncx},{ncy}) {lbl:?}"));
                            }
                            next_id += 1;
                        }
                    }
                    let mut marker_note = String::new();
                    let crosshair_px = self.last_pointer_screen_xy.and_then(|(sx, sy)| {
                        if rw <= 0.0 || rh <= 0.0 || sx < rx || sx >= rx + rw || sy < ry || sy >= ry + rh {
                            return None;
                        }
                        let u = ((sx - rx) / rw).clamp(0.0, 1.0);
                        let v = ((sy - ry) / rh).clamp(0.0, 1.0);
                        let px = (u * fw).round() as u32;
                        let py = (v * fh).round() as u32;
                        let nx = (u * 1000.0).round() as i64;
                        let ny = (v * 1000.0).round() as i64;
                        marker_note = format!(
                            "\nLAST_ACTION_MARKER: magenta crosshair at ({nx}, {ny}) in 0..1000"
                        );
                        Some((px, py))
                    });
                    let out_jpeg = if crosshair_px.is_some() || !som_boxes.is_empty() {
                        annotate::annotate_jpeg(&pf.jpeg, crosshair_px, &som_boxes, None, &[])
                            .unwrap_or_else(|_| pf.jpeg.clone())
                    } else {
                        pf.jpeg.clone()
                    };
                    let som_note = if som_legend.is_empty() {
                        String::new()
                    } else {
                        format!("\nSOM_ELEMENTS: {}", som_legend.join(" | "))
                    };
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&out_jpeg);
                    let summary = format!(
                        "{}\nSCREEN_CHANGED: {}{}\nTIMING: act={act_exec_ms:.1}ms settle={settle_ms:.1}ms{}{}\n{}\n(Note: SENT only confirms input reached the OS; inspect the attached frame for visual verification.)",
                        results.join("\n"),
                        screen_changed,
                        bbox_line,
                        marker_note,
                        som_note,
                        piggyback
                    );
                    return Ok(json!({
                        "content": [
                            { "type": "text", "text": summary },
                            { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                        ]
                    }));
                }

                let summary = format!(
                    "{}\nSCREEN_CHANGED: {}{}\nTIMING: act={act_exec_ms:.1}ms settle={settle_ms:.1}ms\n{}\n(Note: SENT only confirms input reached the OS; inspect desktop_look if you need visual verification.)",
                    results.join("\n"),
                    screen_changed,
                    bbox_line,
                    piggyback
                );
                Ok(json!({ "content": [{ "type": "text", "text": summary }] }))
            }
            "desktop_clipboard" => {
                let action = args["action"].as_str().unwrap_or("read");
                let confirm = args["confirm"].as_bool().unwrap_or(false);
                match action {
                    "read" => {
                        let out = std::process::Command::new("xclip")
                            .args(["-o", "-selection", "clipboard"])
                            .output()
                            .map_err(|e| format!("xclip read failed: {e}"))?;
                        let raw = String::from_utf8_lossy(&out.stdout).into_owned();
                        let redacted = redact_pii_with_gliner(&self.local_models, &raw);
                        Ok(json!({ "content": [{ "type": "text", "text": redacted }] }))
                    }
                    "write" => {
                        let text = args["text"]
                            .as_str()
                            .ok_or("`text` is required for desktop_clipboard write")?;
                        let verdict = safety_gate::evaluate(&Command::Type {
                            text: text.to_string(),
                        });
                        match verdict.kind {
                            VerdictKind::Deny => {
                                return Err(format!("DENIED: clipboard write ({})", verdict.reason));
                            }
                            VerdictKind::Confirm if self.mode != Mode::DryRun && !confirm => {
                                return Err(format!(
                                    "CONFIRM_REQUIRED: clipboard write ({}). Re-run with `confirm: true` after approval.",
                                    verdict.reason
                                ));
                            }
                            _ => {}
                        }
                        if self.mode == Mode::DryRun {
                            return Ok(json!({
                                "content": [{ "type": "text", "text": format!("DRY-RUN: clipboard write ({} bytes)", text.len()) }]
                            }));
                        }
                        let mut child = std::process::Command::new("xclip")
                            .args(["-i", "-selection", "clipboard"])
                            .stdin(std::process::Stdio::piped())
                            .spawn()
                            .map_err(|e| format!("xclip write spawn failed: {e}"))?;
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = stdin.write_all(text.as_bytes());
                        }
                        let _ = child.wait();
                        Ok(json!({
                            "content": [{ "type": "text", "text": format!("CLIPBOARD_WRITTEN: {} bytes", text.len()) }]
                        }))
                    }
                    other => Err(format!("unknown desktop_clipboard action '{other}'")),
                }
            }
            "desktop_background" => {
                let action = args["action"].as_str().unwrap_or("status");
                match action {
                    "start" => {
                        if self.bg_session.is_some() {
                            return Ok(json!({ "content": [{ "type": "text", "text": "Background virtual display already active." }] }));
                        }
                        let (b, sess) = start_background_session()?;
                        let note = sess.note.clone();
                        self.backends = b;
                        self.bg_session = Some(sess);
                        self.mode = Mode::Background;
                        self.display = 1;
                        Ok(json!({ "content": [{ "type": "text", "text": note }] }))
                    }
                    "stop" => {
                        self.bg_session.take();
                        let (b, _, note) = live_or_fake_backends();
                        self.backends = b;
                        self.mode = Mode::DryRun;
                        Ok(json!({ "content": [{ "type": "text", "text": format!("Stopped background session. {note}") }] }))
                    }
                    "reap" => {
                        let apply = args["apply"].as_bool().unwrap_or(false);
                        let report = reap_leases(apply, None)?;
                        Ok(json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&report).unwrap_or_default() }] }))
                    }
                    _ => Err(format!("unknown desktop_background action '{action}'")),
                }
            }
            other => Err(format!("unknown tool '{other}'")),
        }
    }

    fn handle_rpc(&mut self, req: &Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let method = req["method"].as_str().unwrap_or("");
        let params = &req["params"];

        // Notifications have no id and expect no response.
        if id.is_none() && method.starts_with("notifications/") {
            return None;
        }

        let result: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false }
                },
                "serverInfo": {
                    "name": "jarvis-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or("");
                let args = &params["arguments"];
                match self.handle_tool(name, args) {
                    Ok(res) => Ok(res),
                    Err(err) => Ok(json!({
                        "isError": true,
                        "content": [{ "type": "text", "text": err }]
                    })),
                }
            }
            "resources/list" => Ok(json!({
                "resources": [{
                    "uri": "desktop://state",
                    "name": "Background OS World State",
                    "description": "Live displays, open background windows, /proc apps & terminal CWDs, and ~/Downloads",
                    "mimeType": "text/plain"
                }]
            })),
            "resources/read" => {
                let uri = params["uri"].as_str().unwrap_or("");
                if uri == "desktop://state" {
                    let snap = self.world.observe(self.backends.capture.as_ref());
                    Ok(json!({
                        "contents": [{
                            "uri": "desktop://state",
                            "mimeType": "text/plain",
                            "text": format_full(&snap)
                        }]
                    }))
                } else {
                    Err((-32602, format!("unknown resource uri '{uri}'")))
                }
            }
            other => Err((-32601, format!("method not found: {other}"))),
        };

        let resp = match result {
            Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
            Err((code, msg)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": msg }
            }),
        };
        Some(resp)
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "desktop_look",
            "description": "Capture a hot 1280x720 screenshot (or full-res normalized zoom crop) plus piggybacked background OS window/process/download state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "display": { "type": "integer", "description": "1-based display index" },
                    "zoom": {
                        "type": "array",
                        "items": { "type": "number" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "Optional normalized crop [x1, y1, x2, y2] in 0..1"
                    },
                    "wait_for_change_ms": {
                        "type": "integer",
                        "description": "Optional max ms (up to 5000) to wait for a visual change before returning"
                    }
                }
            }
        },
        {
            "name": "desktop_act",
            "description": "Execute 1-12 canonical desktop actions (click x y, click \"label\", click @ref, type @ref \"text\", drag, scroll, type, press, focus, open, wait) with safety gate, anti-loop guard, kill-switch, >12px takeover, and piggybacked OS state delta.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "commands": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 12
                    },
                    "confirm": {
                        "type": "boolean",
                        "description": "Set true to approve a CONFIRM_REQUIRED action after explicit user confirmation"
                    },
                    "target_window": {
                        "type": "string",
                        "description": "Optional window title substring to focus-lock before injecting input so keystrokes never leak into another window"
                    }
                },
                "required": ["commands"]
            }
        },
        {
            "name": "desktop_snapshot",
            "description": "Read a bounded, password-pruned AT-SPI2 accessibility tree with snapshot-scoped @s<id>:e<N> refs plus piggybacked OS state delta.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string" },
                    "filter": { "type": "string" },
                    "interactive_only": { "type": "boolean" },
                    "max_lines": { "type": "integer" }
                }
            }
        },
        {
            "name": "desktop_context",
            "description": "Zero-vision snapshot of all open background windows, displays, /proc executable names & terminal CWDs, and ~/Downloads state.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_clipboard",
            "description": "On-demand clipboard read/write (via xclip) with safety_gate and optional GLiNER PII redaction.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["read", "write"] },
                    "text": { "type": "string" },
                    "confirm": { "type": "boolean" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "desktop_background",
            "description": "Manage an isolated virtual display session (start, stop, reap) so actions run without touching the user's cursor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop", "reap"] },
                    "apply": { "type": "boolean" }
                },
                "required": ["action"]
            }
        }
    ])
}

fn main() {
    let mut live = std::env::var("JARVIS_MCP_LIVE").is_ok_and(|v| v == "1" || v == "true");
    let mut background = false;
    let mut display: u32 = 1;
    let mut stream_socket: Option<String> = None;
    let mut local_models = LocalModelConfig::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--live" => live = true,
            "--background" => background = true,
            "--display" => {
                if let Some(v) = args.next()
                    && let Ok(n) = v.parse::<u32>()
                {
                    display = n.max(1);
                }
            }
            "--stream-socket" => {
                stream_socket = args.next();
            }
            "--grounder-url" => {
                if let Some(v) = args.next() {
                    local_models.grounder_url = v;
                }
            }
            // A command (seat / any CLI) is a target that isn't http(s), same field.
            "--grounder-command" => {
                if let Some(v) = args.next() {
                    local_models.grounder_url = v;
                }
            }
            "--grounder-key-env" => {
                if let Some(v) = args.next() {
                    local_models.grounder_key_env = v;
                }
            }
            "--grounder-model" => {
                if let Some(v) = args.next() {
                    local_models.grounder_model = v;
                }
            }
            "--gliner-url" => {
                local_models.gliner_url = args.next().filter(|s| !s.trim().is_empty());
            }
            "--omniparser-url" => {
                local_models.omniparser_url = args.next().filter(|s| !s.trim().is_empty());
            }
            "-h" | "--help" => {
                eprintln!(
                    "jarvis-mcp: zero-GPUI stdio MCP server\nUsage: jarvis-mcp [--live] [--background] [--display N] [--stream-socket PATH] [--grounder-url URL | --grounder-command CMD] [--grounder-model ID] [--grounder-key-env NAME] [--gliner-url URL] [--omniparser-url URL]"
                );
                return;
            }
            _ => {}
        }
    }

    let mut state = match ServerState::new(live, background, display, false, local_models) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("[jarvis-mcp] init failed: {err}");
            std::process::exit(2);
        }
    };

    if let Some(sock) = stream_socket {
        if let Err(err) = stream::start_stream_socket(sock.clone(), !live && !background, state.kill.clone()) {
            eprintln!("[jarvis-mcp] stream socket failed: {err}");
            std::process::exit(2);
        }
        eprintln!("[jarvis-mcp] live change-gated stream socket listening at {sock}");
    }

    let t0 = Instant::now();
    eprintln!(
        "[jarvis-mcp] ready in {}ms (mode={:?}, display=D{})",
        t0.elapsed().as_millis(),
        state.mode,
        state.display
    );

    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(trimmed) {
            Ok(req) => state.handle_rpc(&req),
            Err(err) => Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("parse error: {err}") }
            })),
        };
        if let Some(r) = resp {
            let _ = writeln!(stdout, "{r}");
            let _ = stdout.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_initialize_list_and_piggyback_context_work() {
        let mut st = ServerState::new(false, false, 1, true, LocalModelConfig::default()).unwrap();
        let init = st
            .handle_rpc(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "jarvis-mcp");

        let tools = st
            .handle_rpc(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .unwrap();
        let list = tools["result"]["tools"].as_array().unwrap();
        assert_eq!(list.len(), 6);

        let look1 = st
            .handle_rpc(&json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"desktop_look","arguments":{}}
            }))
            .unwrap();
        let txt1 = look1["result"]["content"][0]["text"].as_str().unwrap();
        assert!(txt1.contains("BACKGROUND_WINDOWS:"));

        let act1 = st
            .handle_rpc(&json!({
                "jsonrpc":"2.0","id":4,"method":"tools/call",
                "params":{"name":"desktop_act","arguments":{"commands":["scroll 640 360 0 -360"]}}
            }))
            .unwrap();
        let txt2 = act1["result"]["content"][0]["text"].as_str().unwrap();
        assert!(txt2.contains("DRY-RUN:"));
        assert!(txt2.contains("OS_DELTA:"));
    }

    #[test]
    fn loop_guard_and_confirm_and_typeref_work() {
        let mut guard = LoopGuard::default();
        let sig1 = ActionSig::Click { x: 100, y: 200, button: Button::Left, count: 1 };
        let sig2 = ActionSig::Click { x: 103, y: 198, button: Button::Left, count: 1 };
        assert!(!guard.is_stuck(&sig1));
        guard.record(sig1, false, None);
        assert!(!guard.is_stuck(&sig2));
        guard.record(sig2.clone(), false, None);
        assert!(guard.is_stuck(&sig2));

        // Progressing repeated key presses (e.g. `press space`, `scroll`, `press down`) must NOT be blocked
        let space = ActionSig::Other("press space".into());
        for _ in 0..5 {
            assert!(!guard.is_stuck(&space));
            guard.record(space.clone(), true, None);
        }

        let mut st = ServerState::new(false, false, 1, true, LocalModelConfig::default()).unwrap();
        st.mode = Mode::Drive;
        let blocked = st
            .handle_rpc(&json!({
                "jsonrpc":"2.0","id":10,"method":"tools/call",
                "params":{"name":"desktop_act","arguments":{"commands":["press alt+f4"]}}
            }))
            .unwrap();
        let blocked_txt = blocked["result"]["content"][0]["text"].as_str().unwrap();
        assert!(blocked_txt.contains("CONFIRM_REQUIRED:"));

        let approved = st
            .handle_rpc(&json!({
                "jsonrpc":"2.0","id":11,"method":"tools/call",
                "params":{"name":"desktop_act","arguments":{"commands":["press alt+f4"],"confirm":true}}
            }))
            .unwrap();
        let approved_txt = approved["result"]["content"][0]["text"].as_str().unwrap();
        assert!(approved_txt.contains("SENT: press alt+f4"));

        // Inject a synthetic snapshot and verify TypeRef is handled (not silently dropped).
        let snap = jarvis_core::refs::Snapshot::from_tree(
            "Test",
            4242,
            "1",
            vec![jarvis_core::refs::A11yNode {
                role: "textbox".into(),
                name: "Search".into(),
                bounds: Some([10.0, 20.0, 100.0, 30.0]),
                enabled: true,
                ..Default::default()
            }],
            true,
            true,
        );
        let ref_id = snap.ordered_refs[0].clone();
        st.last_snapshot = Some(snap);
        let typed = st
            .handle_rpc(&json!({
                "jsonrpc":"2.0","id":12,"method":"tools/call",
                "params":{"name":"desktop_act","arguments":{"commands":[format!("type {ref_id} \"hello\"")]}}
            }))
            .unwrap();
        let typed_txt = typed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(typed_txt.contains("bounds click+type"));
    }
}
