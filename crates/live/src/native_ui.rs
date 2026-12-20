//! Lightweight, GPU-accelerated pure-Rust Native Control Panel & Flame Graph Viewer (`eframe`/`egui`).
//!
//! Renders a native desktop window (X11/Wayland/macOS/Windows) with two tabs:
//! - **Live**: Permission toggle, global interrupt hotkey capture, active command, live action log, model chips.
//! - **History**: Searchable archive of finalized episodes with a native GPU-painted
//!   interactive Flame Graph (hover tooltips + process breakdown), voice transcripts, visual proof
//!   (`contact_sheet.png` GPU texture), and turn-by-turn action log.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, FontId, Frame, Margin, Pos2, Rect,
    RichText, Sense, Stroke, TextureHandle, TextureOptions, Vec2,
};
use serde_json::Value;

use crate::config::{load_config, save_config};
use crate::flamegraph::Span;
use crate::hotkey::parse_hotkey;
use crate::runs_store::{inspect_run, list_runs};
use crate::ui::UiHandles;

// Palette matching Jarvis CUA's dark obsidian theme
const BG_CANVAS: Color32 = Color32::from_rgb(11, 15, 23);
const BG_CARD: Color32 = Color32::from_rgb(18, 24, 38);
const BG_CARD_ALT: Color32 = Color32::from_rgb(13, 19, 32);
const BG_ELEVATED: Color32 = Color32::from_rgb(23, 32, 51);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(36, 48, 71);
const TEXT_MAIN: Color32 = Color32::from_rgb(230, 237, 247);
const TEXT_MUTED: Color32 = Color32::from_rgb(142, 160, 189);
const ACCENT_CYAN: Color32 = Color32::from_rgb(56, 189, 248);
const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
const ACCENT_PURPLE: Color32 = Color32::from_rgb(163, 113, 247);
const ACCENT_ORANGE: Color32 = Color32::from_rgb(240, 136, 62);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Live,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    LiveDesktop,
    DryRun,
    BackgroundXephyr,
}

impl LaunchMode {
    fn label(&self) -> &'static str {
        match self {
            Self::LiveDesktop => "Live Desktop",
            Self::DryRun => "Dry-Run (Safe)",
            Self::BackgroundXephyr => "Background (Xephyr)",
        }
    }
}

/// What the "Attach models" card shows. Filled by background threads (a scan or a model test can
/// take seconds), read by the UI thread.
#[derive(Default, Clone)]
struct AttachView {
    busy: bool,
    scanned: bool,
    cands: Vec<crate::attach::Candidate>,
    msg: String,
}

struct ManagedSession {
    child: Child,
    stdin: Option<ChildStdin>,
    mode: LaunchMode,
}

pub struct NativeUiOptions {
    pub initial_tab: ActiveTab,
    pub screenshot_out: Option<PathBuf>,
}

impl Default for NativeUiOptions {
    fn default() -> Self {
        Self {
            initial_tab: ActiveTab::Live,
            screenshot_out: None,
        }
    }
}

pub fn run_native_ui(handles: Arc<UiHandles>, opts: NativeUiOptions) -> Result<(), String> {
    let initial_size = if opts.initial_tab == ActiveTab::History {
        [1080.0, 780.0]
    } else {
        [680.0, 720.0]
    };
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Jarvis CUA")
            .with_inner_size(initial_size)
            .with_min_inner_size([560.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Jarvis CUA",
        native_options,
        Box::new(move |cc| {
            apply_jarvis_theme(&cc.egui_ctx);
            Ok(Box::new(JarvisNativeApp::new(handles, opts)))
        }),
    )
    .map_err(|e| format!("native UI error: {e}"))
}

fn apply_jarvis_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CANVAS;
    visuals.panel_fill = BG_CANVAS;
    visuals.extreme_bg_color = BG_CARD_ALT;
    visuals.faint_bg_color = BG_CARD;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(30, 42, 66);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.widgets.active.bg_fill = Color32::from_rgb(38, 54, 84);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(56, 189, 248, 55);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    ctx.set_style(style);
}

/// "Ctrl+Alt+Shift+<keys>" from a recorder draft; empty if nothing held yet.
fn draft_combo(d: &(bool, bool, bool, Vec<egui::Key>)) -> String {
    [(d.0, "Ctrl"), (d.1, "Alt"), (d.2, "Shift")]
        .into_iter()
        .filter_map(|(on, n)| on.then_some(n))
        .chain(d.3.iter().map(|k| k.name()))
        .collect::<Vec<_>>()
        .join("+")
}

struct JarvisNativeApp {
    handles: Arc<UiHandles>,
    attach: Arc<Mutex<AttachView>>,
    tab: ActiveTab,
    capturing_hotkey: bool,
    /// Keys accumulated while recording: (ctrl, alt, shift, keys in press order).
    hotkey_draft: (bool, bool, bool, Vec<egui::Key>),
    // In-app session launcher controls (no CLI flags needed!)
    launch_mode: LaunchMode,
    enable_hud: bool,
    command_draft: String,
    session: Option<ManagedSession>,
    runs_cache: Vec<Value>,
    search_query: String,
    selected_run_id: Option<String>,
    selected_detail: Option<Value>,
    selected_spans: Vec<Span>,
    contact_texture: Option<(String, TextureHandle)>,
    last_refresh: Instant,
    screenshot_out: Option<PathBuf>,
    screenshot_requested: bool,
    frame_count: u32,
}

impl JarvisNativeApp {
    fn new(handles: Arc<UiHandles>, opts: NativeUiOptions) -> Self {
        let runs_cache = list_runs(Path::new("runs"), 60);
        let mut app = Self {
            handles,
            tab: opts.initial_tab,
            attach: Arc::new(Mutex::new(AttachView::default())),
            capturing_hotkey: false,
            hotkey_draft: (false, false, false, Vec::new()),
            launch_mode: LaunchMode::LiveDesktop,
            enable_hud: true,
            command_draft: String::new(),
            session: None,
            runs_cache,
            search_query: String::new(),
            selected_run_id: None,
            selected_detail: None,
            selected_spans: Vec::new(),
            contact_texture: None,
            last_refresh: Instant::now(),
            screenshot_out: opts.screenshot_out,
            screenshot_requested: false,
            frame_count: 0,
        };
        if let Some(first_id) = app
            .runs_cache
            .first()
            .and_then(|v| v["id"].as_str().map(str::to_string))
        {
            app.select_run(&first_id);
        }
        app
    }

    fn start_session(&mut self) {
        if self.session.is_some() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let mut cmd = Command::new(exe);
        cmd.arg("duplex").args(["--ui-port", "0"]);
        if let Some(ref cfg_p) = self.handles.config_path {
            cmd.args(["--config", &cfg_p.to_string_lossy()]);
        }
        match self.launch_mode {
            LaunchMode::LiveDesktop => {
                cmd.arg("--live");
            }
            LaunchMode::DryRun => {}
            LaunchMode::BackgroundXephyr => {
                cmd.arg("--background");
            }
        }
        // Both inputs start in their saved state and can be toggled live afterwards.
        for (flag, on) in [("--mic", self.handles.inputs.mic_on()), ("--screen", self.handles.inputs.screen_on())] {
            cmd.args([flag, if on { "on" } else { "off" }]);
        }
        if self.enable_hud && self.launch_mode != LaunchMode::BackgroundXephyr {
            cmd.arg("--hud");
        }
        if self.handles.allow_control.load(Ordering::Relaxed) {
            cmd.arg("--allow-control");
        }
        if let Ok(hk) = self.handles.hotkey_spec.lock()
            && !hk.trim().is_empty()
        {
            cmd.args(["--hotkey", hk.as_str()]);
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        match cmd.spawn() {
            Ok(mut child) => {
                let stdin = child.stdin.take();
                if let Some(stderr) = child.stderr.take() {
                    let st_arc = self.handles.state.clone();
                    let inputs_log = self.handles.inputs.clone();
                    std::thread::Builder::new()
                        .name("jarvis-ui-session-log".into())
                        .spawn(move || {
                            let reader = BufReader::new(stderr);
                            for line in reader.lines().map_while(Result::ok) {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if let Ok(mut s) = st_arc.lock() {
                                    if let Some(rest) = trimmed.strip_prefix("[duplex/voice]") {
                                        s.push_log("VOICE", rest.trim());
                                        if let Some(q1) = rest.find('"')
                                            && let Some(q2) = rest.rfind('"')
                                            && q2 > q1
                                        {
                                            s.current_task = rest[q1 + 1..q2].to_string();
                                            s.status = "THINKING".into();
                                        }
                                    } else if let Some(rest) = trimmed.strip_prefix("[duplex/act]") {
                                        s.push_log("ACT", rest.trim());
                                        s.status = "ACTING".into();
                                    } else if let Some(rest) = trimmed.strip_prefix("[duplex/done]") {
                                        s.push_log("SYS", format!("Done: {}", rest.trim()));
                                        s.current_task.clear();
                                        s.status = "LISTENING".into();
                                    } else if let Some(rest) = trimmed.strip_prefix("[duplex/stop]") {
                                        s.push_log("STOP", rest.trim());
                                        s.current_task.clear();
                                        s.status = "LISTENING".into();
                                    } else if let Some(rest) = trimmed.strip_prefix("[duplex/inputs]") {
                                        // The session reports its real input state (e.g. it switched the
                                        // mic off itself when the device disappeared).
                                        let on = |k: &str| rest.split_whitespace().find_map(|t| t.strip_prefix(k)).map(|v| v == "true");
                                        inputs_log.set(on("mic="), on("screen="));
                                        s.push_log("SYS", trimmed);
                                    } else if trimmed.starts_with("[duplex/audio] env_benchmark:") {
                                        s.audio_status = trimmed
                                            .trim_start_matches("[duplex/audio] env_benchmark:")
                                            .trim()
                                            .to_string();
                                        s.push_log("SYS", trimmed);
                                    } else if trimmed.starts_with("[duplex/history]")
                                        || trimmed.starts_with("[duplex/l0]")
                                        || trimmed.starts_with("[duplex/permission]")
                                    {
                                        s.push_log("SYS", trimmed);
                                    }
                                }
                            }
                        })
                        .ok();
                }

                if let Ok(mut s) = self.handles.state.lock() {
                    s.status = if self.handles.allow_control.load(Ordering::Relaxed)
                        || self.launch_mode == LaunchMode::BackgroundXephyr
                    {
                        "LISTENING".into()
                    } else {
                        "LOCKED".into()
                    };
                    s.audio_status = if self.handles.inputs.mic_on() {
                        "Calibrating mic...".into()
                    } else {
                        "Typed / Stdin mode".into()
                    };
                    s.push_log(
                        "SYS",
                        format!(
                            "Started {} session ({}, HUD={})",
                            self.launch_mode.label(),
                            if self.handles.inputs.mic_on() { "Mic" } else { "Typed" },
                            if self.enable_hud { "on" } else { "off" }
                        ),
                    );
                }
                self.session = Some(ManagedSession {
                    child,
                    stdin,
                    mode: self.launch_mode,
                });
            }
            Err(e) => {
                if let Ok(mut s) = self.handles.state.lock() {
                    s.push_log("STOP", format!("Failed to start session: {e}"));
                }
            }
        }
    }

    fn stop_session(&mut self) {
        if let Some(mut sess) = self.session.take() {
            if let Some(mut stdin) = sess.stdin.take() {
                let _ = writeln!(stdin, "quit");
                let _ = stdin.flush();
            }
            // Give duplex a brief moment to finalize its active episode cleanly before kill
            for _ in 0..15 {
                if sess.child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = sess.child.kill();
            let _ = sess.child.wait();
            if let Ok(mut s) = self.handles.state.lock() {
                s.current_task.clear();
                s.pending_steps.clear();
                s.status = "IDLE".into();
                s.push_log("STOP", format!("Stopped {} session", sess.mode.label()));
            }
            self.refresh_runs();
        }
    }

    fn send_command_to_session(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.session.is_none() {
            self.start_session();
        }
        if let Some(ref mut sess) = self.session
            && let Some(ref mut stdin) = sess.stdin
        {
            let _ = writeln!(stdin, "{trimmed}");
            let _ = stdin.flush();
            if let Ok(mut s) = self.handles.state.lock() {
                s.current_task = trimmed.to_string();
                s.status = "THINKING".into();
                s.push_log("VOICE", trimmed);
            }
        }
    }

    fn poll_session_exit(&mut self) {
        let exited = self
            .session
            .as_mut()
            .and_then(|s| s.child.try_wait().ok().flatten())
            .is_some();
        if exited {
            self.session = None;
            if let Ok(mut s) = self.handles.state.lock() {
                s.current_task.clear();
                s.status = "IDLE".into();
                s.push_log("SYS", "Session ended");
            }
            self.refresh_runs();
        }
    }

    fn refresh_runs(&mut self) {
        self.runs_cache = list_runs(Path::new("runs"), 60);
        self.last_refresh = Instant::now();
        if self.selected_run_id.is_none()
            && let Some(first_id) = self
                .runs_cache
                .first()
                .and_then(|v| v["id"].as_str().map(str::to_string))
        {
            self.select_run(&first_id);
        }
    }

    fn select_run(&mut self, id: &str) {
        self.selected_run_id = Some(id.to_string());
        self.selected_detail = inspect_run(Path::new("runs"), id);
        self.selected_spans = load_spans_for_run(Path::new("runs").join(id));
        self.contact_texture = None;
    }

    fn ensure_contact_texture(&mut self, ctx: &egui::Context) {
        let Some(ref id) = self.selected_run_id else {
            return;
        };
        if self
            .contact_texture
            .as_ref()
            .is_some_and(|(cid, _)| cid == id)
        {
            return;
        }
        let img_path = Path::new("runs").join(id).join("contact_sheet.png");
        if !img_path.exists() {
            return;
        }
        if let Ok(dyn_img) = image::open(&img_path) {
            let rgba = dyn_img.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let color_img = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            let tex = ctx.load_texture(format!("contact_{id}"), color_img, TextureOptions::LINEAR);
            self.contact_texture = Some((id.clone(), tex));
        }
    }

    fn persist_controls(&self) {
        let mut cfg = load_config(self.handles.config_path.as_deref());
        cfg.controls.allow_control = self.handles.allow_control.load(Ordering::Relaxed);
        if let Ok(hk) = self.handles.hotkey_spec.lock() {
            cfg.controls.interrupt_hotkey = hk.clone();
        }
        if let Ok(st) = self.handles.state.lock() {
            cfg.controls.keep_log = st.keep_log;
        }
        cfg.inputs.mic = self.handles.inputs.mic_on();
        cfg.inputs.screen = self.handles.inputs.screen_on();
        let _ = save_config(&cfg, self.handles.config_path.as_deref());
    }

    fn attach_scan(&self, ctx: &egui::Context) {
        {
            let Ok(mut v) = self.attach.lock() else { return };
            if v.busy {
                return;
            }
            v.busy = true;
            v.msg = "Scanning...".into();
        }
        let (view, ctx) = (self.attach.clone(), ctx.clone());
        std::thread::spawn(move || {
            let cands = crate::attach::discover();
            if let Ok(mut v) = view.lock() {
                v.msg = format!("{} found", cands.len());
                v.cands = cands;
                v.scanned = true;
                v.busy = false;
            }
            ctx.request_repaint();
        });
    }

    /// `test` runs a real request and saves nothing; otherwise the model is saved into the slot.
    fn attach_act(&self, ctx: &egui::Context, slot: crate::attach::Slot, id: String, test: bool) {
        {
            let Ok(mut v) = self.attach.lock() else { return };
            if v.busy {
                return;
            }
            v.busy = true;
            v.msg = if test { format!("Testing {}...", slot.name()) } else { "Saving...".into() };
        }
        let (view, ctx, path, state) = (self.attach.clone(), ctx.clone(), self.handles.config_path.clone(), self.handles.state.clone());
        std::thread::spawn(move || {
            let msg = if test {
                match crate::attach::test_candidate(path.as_deref(), slot, &id) {
                    Ok(m) => format!("[OK] {}: {m}", slot.name()),
                    Err(e) => format!("[FAIL] {}: {e}", slot.name()),
                }
            } else {
                match crate::attach::use_candidate(path.as_deref(), slot, &id) {
                    Ok(m) => {
                        if let Ok(mut s) = state.lock() {
                            s.push_log("SYS", format!("Attached: {m} (applies next session)"));
                        }
                        format!("Saved: {m} (applies next session)")
                    }
                    Err(e) => e,
                }
            };
            if let Ok(mut v) = view.lock() {
                v.msg = msg;
                v.busy = false;
            }
            ctx.request_repaint();
        });
    }

    /// Flips the mic and/or screen input: updates the shared switches, saves them, and tells a
    /// running session over its stdin so the change applies immediately (no restart).
    fn set_inputs(&mut self, mic: Option<bool>, screen: Option<bool>) {
        self.handles.inputs.set(mic, screen);
        if let Ok(mut st) = self.handles.state.lock() {
            let f = |b: bool| if b { "ON" } else { "OFF" };
            if let Some(m) = mic {
                st.push_log("SYS", format!("Hands-free voice {}", f(m)));
                st.audio_status = if m { "Listening (hands-free)".into() } else { "Mic off".into() };
            }
            if let Some(v) = screen {
                st.push_log("SYS", format!("Screen input {}", f(v)));
            }
        }
        self.persist_controls();
        if let Some(ref mut sess) = self.session
            && let Some(ref mut stdin) = sess.stdin
        {
            let _ = writeln!(stdin, "{}", crate::inputs::control_line(mic, screen));
            let _ = stdin.flush();
        }
    }

    /// Shortcut-recorder semantics: hold any combination, it's saved when everything is released.
    /// ponytail: Super isn't visible to egui on Linux/Windows (winit only maps it to mac_cmd),
    /// so Super combos can only be recorded on macOS; swap to an X11 keymap poll if that matters.
    fn handle_hotkey_capture(&mut self, ctx: &egui::Context) {
        if !self.capturing_hotkey {
            return;
        }
        let (mods, held) = ctx.input(|i| (i.modifiers, i.keys_down.clone()));
        let d = &mut self.hotkey_draft;
        d.0 |= mods.ctrl;
        d.1 |= mods.alt;
        d.2 |= mods.shift;
        for k in &held {
            if !d.3.contains(k) {
                d.3.push(*k);
            }
        }
        // Keep repainting so a release is seen even without further input events.
        ctx.request_repaint();
        let anything = d.0 || d.1 || d.2 || !d.3.is_empty();
        let released = held.is_empty() && !mods.any();
        if !(anything && released) {
            return;
        }
        let raw = draft_combo(d);
        self.capturing_hotkey = false;
        self.hotkey_draft = (false, false, false, Vec::new());
        if let Some(parsed) = parse_hotkey(&raw) {
            if let Ok(mut hk) = self.handles.hotkey_spec.lock() {
                *hk = parsed.raw.clone();
            }
            if let Ok(mut st) = self.handles.state.lock() {
                st.interrupt_hotkey = parsed.raw.clone();
                st.push_log("SYS", format!("Interrupt hotkey updated to {}", parsed.raw));
            }
            self.persist_controls();
        }
    }

    fn handle_screenshot_hook(&mut self, ctx: &egui::Context) {
        let Some(ref out_path) = self.screenshot_out.clone() else {
            return;
        };
        self.frame_count = self.frame_count.saturating_add(1);
        if self.frame_count >= 4 && !self.screenshot_requested {
            self.screenshot_requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        let img_opt = ctx.input(|i| {
            i.events.iter().find_map(|ev| {
                if let egui::Event::Screenshot { image, .. } = ev {
                    Some(image.clone())
                } else {
                    None
                }
            })
        });
        if let Some(img) = img_opt {
            let [w, h] = img.size;
            let mut raw = Vec::with_capacity(w * h * 4);
            for px in &img.pixels {
                raw.extend_from_slice(&px.to_array());
            }
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = image::save_buffer(
                out_path,
                &raw,
                w as u32,
                h as u32,
                image::ColorType::Rgba8,
            );
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl Drop for JarvisNativeApp {
    fn drop(&mut self) {
        self.stop_session();
    }
}

impl eframe::App for JarvisNativeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_session_exit();
        self.handle_hotkey_capture(ctx);
        self.handle_screenshot_hook(ctx);
        ctx.request_repaint_after(Duration::from_millis(200));

        if self.tab == ActiveTab::History && self.last_refresh.elapsed() >= Duration::from_secs(5) {
            self.refresh_runs();
        }

        // Top Header Bar
        egui::TopBottomPanel::top("jarvis_header")
            .frame(
                Frame::NONE
                    .fill(BG_CARD)
                    .inner_margin(Margin::symmetric(16, 11))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                let status_str = self
                    .handles
                    .state
                    .lock()
                    .map(|s| s.status.clone())
                    .unwrap_or_else(|_| "LISTENING".into());
                let (dot_col, pill_bg, pill_fg) = status_colors(&status_str);

                ui.horizontal(|ui| {
                    // Brand + Status
                    let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                    ui.painter()
                        .circle_filled(dot_rect.center(), 5.0, dot_col);
                    ui.label(RichText::new("Jarvis CUA").size(16.0).strong().color(TEXT_MAIN));
                    draw_pill(ui, &status_str, pill_bg, pill_fg);

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        // Interrupt button
                        let int_btn = egui::Button::new(
                            RichText::new("Interrupt & Listen")
                                .size(12.0)
                                .strong()
                                .color(Color32::from_rgb(252, 165, 165)),
                        )
                        .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 38))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(239, 68, 68, 120)))
                        .corner_radius(CornerRadius::same(7));
                        if ui.add(int_btn).clicked() {
                            if let Some(ref mut sess) = self.session
                                && let Some(ref mut stdin) = sess.stdin
                            {
                                let _ = writeln!(stdin, "stop");
                                let _ = stdin.flush();
                            }
                            (self.handles.on_interrupt)();
                        }

                        ui.add_space(6.0);

                        // Segmented Tab Switcher (History | Live — right-to-left order)
                        Frame::NONE
                            .fill(BG_CARD_ALT)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(3))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let hist_label = format!("History ({})", self.runs_cache.len());
                                    if tab_button(ui, &hist_label, self.tab == ActiveTab::History) {
                                        self.tab = ActiveTab::History;
                                        self.refresh_runs();
                                    }
                                    if tab_button(ui, "Live", self.tab == ActiveTab::Live) {
                                        self.tab = ActiveTab::Live;
                                    }
                                });
                            });
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG_CANVAS).inner_margin(Margin::same(14)))
            .show(ctx, |ui| match self.tab {
                ActiveTab::Live => self.render_live_tab(ui),
                ActiveTab::History => {
                    self.ensure_contact_texture(ctx);
                    self.render_history_tab(ui);
                }
            });
    }
}

impl JarvisNativeApp {
    fn render_live_tab(&mut self, ui: &mut egui::Ui) {
        let snapshot = self
            .handles
            .state
            .lock()
            .map(|s| s.clone())
            .ok();
        let Some(st) = snapshot else {
            return;
        };

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Session Launcher Card (choose mode, input, HUD, and Start/Stop — zero CLI flags needed!)
            card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let running = self.session.is_some();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("SESSION LAUNCHER")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if running {
                            let stop_btn = egui::Button::new(
                                RichText::new("Stop Session")
                                    .size(12.0)
                                    .strong()
                                    .color(Color32::from_rgb(252, 165, 165)),
                            )
                            .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 42))
                            .stroke(Stroke::new(1.0_f32, ACCENT_RED))
                            .corner_radius(CornerRadius::same(7));
                            if ui.add(stop_btn).clicked() {
                                self.stop_session();
                            }
                        } else {
                            let start_btn = egui::Button::new(
                                RichText::new("Start Session")
                                    .size(12.0)
                                    .strong()
                                    .color(Color32::from_rgb(209, 250, 229)),
                            )
                            .fill(Color32::from_rgba_unmultiplied(34, 197, 94, 48))
                            .stroke(Stroke::new(1.0_f32, ACCENT_GREEN))
                            .corner_radius(CornerRadius::same(7));
                            if ui.add(start_btn).clicked() {
                                self.start_session();
                            }
                        }
                    });
                });
                ui.add_space(6.0);
                ui.add_enabled_ui(!running, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for mode in [
                            LaunchMode::LiveDesktop,
                            LaunchMode::DryRun,
                            LaunchMode::BackgroundXephyr,
                        ] {
                            let sel = self.launch_mode == mode;
                            if tab_button(ui, mode.label(), sel) {
                                self.launch_mode = mode;
                            }
                        }
                        ui.add_space(8.0);
                        ui.checkbox(&mut self.enable_hud, "HUD");
                    });
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.command_draft)
                            .hint_text("Type a command and press Enter (or speak into your mic)...")
                            .desired_width(ui.available_width() - 68.0),
                    );
                    let enter_pressed =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button("Send").clicked() || enter_pressed)
                        && !self.command_draft.trim().is_empty()
                    {
                        let cmd_txt = std::mem::take(&mut self.command_draft);
                        self.send_command_to_session(&cmd_txt);
                    }
                });
            });

            ui.add_space(10.0);

            // Top 2-column grid: Permission + Hotkey
            ui.columns(2, |cols| {
                // Card 1: Computer Use Permission
                card_frame().show(&mut cols[0], |ui| {
                    ui.label(
                        RichText::new("COMPUTER USE PERMISSION")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            let title = if st.allow_control {
                                "Allowed (Active Control)"
                            } else {
                                "Locked (Read-Only)"
                            };
                            let sub = if st.allow_control {
                                "Jarvis can click, type, and navigate."
                            } else {
                                "Grant access before Jarvis drives input."
                            };
                            ui.label(RichText::new(title).size(13.0).strong().color(TEXT_MAIN));
                            ui.label(RichText::new(sub).size(11.0).color(TEXT_MUTED));
                        });
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let mut allowed = st.allow_control;
                            if toggle_switch(ui, &mut allowed).changed() {
                                self.handles.allow_control.store(allowed, Ordering::Relaxed);
                                if let Ok(mut s) = self.handles.state.lock() {
                                    s.allow_control = allowed;
                                    s.status = if allowed { "LISTENING" } else { "LOCKED" }.into();
                                    s.push_log(
                                        "SYS",
                                        if allowed {
                                            "Computer use permission GRANTED"
                                        } else {
                                            "Computer use permission REVOKED (read-only)"
                                        },
                                    );
                                }
                                self.persist_controls();
                            }
                        });
                    });
                });

                // Card 2: Interrupt Shortcut
                card_frame().show(&mut cols[1], |ui| {
                    ui.label(
                        RichText::new("INTERRUPT SHORTCUT")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        Frame::NONE
                            .fill(BG_CARD_ALT)
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 92)))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(&st.interrupt_hotkey)
                                        .monospace()
                                        .strong()
                                        .size(12.5)
                                        .color(TEXT_MAIN),
                                );
                            });
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let draft_label;
                            let lbl = if self.capturing_hotkey {
                                draft_label = match draft_combo(&self.hotkey_draft) {
                                    c if c.is_empty() => "Hold keys, then release...".to_string(),
                                    c => c,
                                };
                                draft_label.as_str()
                            } else {
                                "Change Hotkey"
                            };
                            let fill = if self.capturing_hotkey {
                                Color32::from_rgba_unmultiplied(245, 158, 11, 50)
                            } else {
                                Color32::from_rgba_unmultiplied(56, 189, 248, 36)
                            };
                            let btn = egui::Button::new(RichText::new(lbl).size(11.5).strong())
                                .fill(fill)
                                .corner_radius(CornerRadius::same(7));
                            let resp = ui.add(btn);
                            if resp.clicked() {
                                self.capturing_hotkey = !self.capturing_hotkey;
                                self.hotkey_draft = (false, false, false, Vec::new());
                                // Otherwise Space/Enter would re-click the focused button mid-recording.
                                resp.surrender_focus();
                            }
                        });
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Press shortcut or move mouse to stop & return to Listening.")
                            .size(10.5)
                            .color(TEXT_MUTED),
                    );
                });
            });

            ui.add_space(10.0);

            // Inputs: the only two sensors Jarvis has, switchable while a session runs.
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("INPUTS").size(10.5).strong().color(TEXT_MUTED));
                ui.add_space(6.0);
                let (mic_now, screen_now) = (self.handles.inputs.mic_on(), self.handles.inputs.screen_on());
                let mut want: (Option<bool>, Option<bool>) = (None, None);
                for (title, sub_on, sub_off, now, is_mic) in [
                    ("Hands-free voice", "Listening on the microphone. Just speak.", "Microphone is closed. Type commands instead.", mic_now, true),
                    ("Screen", "Jarvis can see the screen.", "No model can see the screen.", screen_now, false),
                ] {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(format!("{title}: {}", if now { "on" } else { "off" })).size(13.0).strong().color(TEXT_MAIN));
                            ui.label(RichText::new(if now { sub_on } else { sub_off }).size(11.0).color(TEXT_MUTED));
                        });
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let mut v = now;
                            if toggle_switch(ui, &mut v).changed() {
                                if is_mic {
                                    want.0 = Some(v);
                                } else {
                                    want.1 = Some(v);
                                }
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
                if want.0.is_some() || want.1.is_some() {
                    self.set_inputs(want.0, want.1);
                }
            });

            ui.add_space(10.0);

            // Attach models: plug anything already running into a slot.
            {
                let view = self.attach.lock().map(|v| v.clone()).unwrap_or_default();
                let ctx = ui.ctx().clone();
                let mut act: Option<(crate::attach::Slot, String, bool)> = None;
                let mut scan = false;
                card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("ATTACH MODELS").size(10.5).strong().color(TEXT_MUTED));
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let label = if view.busy { "Working..." } else if view.scanned { "Rescan" } else { "Scan" };
                            if ui.add_enabled(!view.busy, egui::Button::new(RichText::new(label).size(11.5).strong())).clicked() {
                                scan = true;
                            }
                        });
                    });
                    ui.label(
                        RichText::new("Finds models and agents already running here. Changes apply when a session starts.")
                            .size(10.5)
                            .color(TEXT_MUTED),
                    );
                    for c in &view.cands {
                        ui.add_space(6.0);
                        ui.label(RichText::new(&c.label).size(12.5).strong().color(TEXT_MAIN));
                        let caps = [format!("{} · vision {}", c.source, c.to_json()["vision"].as_str().unwrap_or("?")), c.note.clone()]
                            .into_iter()
                            .filter(|t| !t.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · ");
                        ui.label(RichText::new(caps).size(10.5).color(TEXT_MUTED));
                        ui.horizontal_wrapped(|ui| {
                            for slot in crate::attach::Slot::ALL {
                                let fit = crate::attach::fits(slot, c);
                                let name = match slot {
                                    crate::attach::Slot::Brain => "Brain",
                                    crate::attach::Slot::Stt => "STT",
                                    crate::attach::Slot::System1 => "System 1",
                                    crate::attach::Slot::Grounder => "Grounder",
                                };
                                let ok = fit.is_ok() && !view.busy;
                                let why = fit.err().unwrap_or_else(|| "Saves it into this slot".into());
                                if ui.add_enabled(ok, egui::Button::new(RichText::new(format!("Use as {name}")).size(11.0))).on_hover_text(&why).on_disabled_hover_text(&why).clicked() {
                                    act = Some((slot, c.id.clone(), false));
                                }
                                if ui.add_enabled(ok, egui::Button::new(RichText::new("Test").size(11.0))).on_hover_text("Runs a real request, saves nothing").on_disabled_hover_text(&why).clicked() {
                                    act = Some((slot, c.id.clone(), true));
                                }
                                ui.add_space(6.0);
                            }
                        });
                    }
                    if !view.msg.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(&view.msg).size(11.0).color(TEXT_MAIN));
                    }
                });
                if scan {
                    self.attach_scan(&ctx);
                } else if let Some((slot, id, test)) = act {
                    self.attach_act(&ctx, slot, id, test);
                }
            }

            ui.add_space(10.0);

            // Current Command Card
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("CURRENT COMMAND")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("Target: {}", st.active_window))
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                    });
                });
                ui.add_space(6.0);
                Frame::NONE
                    .fill(BG_CARD_ALT)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if st.current_task.trim().is_empty() {
                            let idle_txt = if st.allow_control {
                                "Listening for voice or typed command..."
                            } else {
                                "Permission locked — toggle Computer Use Permission above to start."
                            };
                            ui.label(RichText::new(idle_txt).italics().color(TEXT_MUTED));
                        } else {
                            ui.label(
                                RichText::new(&st.current_task)
                                    .size(13.5)
                                    .strong()
                                    .color(TEXT_MAIN),
                            );
                        }
                    });
                if !st.pending_steps.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Queued next: {}", st.pending_steps.join(" -> ")))
                            .size(11.5)
                            .color(ACCENT_CYAN),
                    );
                }
            });

            ui.add_space(10.0);

            // Action Log Card
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ACTION LOG")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Clear").clicked()
                            && let Ok(mut s) = self.handles.state.lock()
                        {
                            s.logs.clear();
                        }
                        let mut keep = st.keep_log;
                        if ui.checkbox(&mut keep, "Keep log").changed() {
                            if let Ok(mut s) = self.handles.state.lock() {
                                s.keep_log = keep;
                            }
                            self.persist_controls();
                        }
                    });
                });
                ui.add_space(6.0);
                Frame::NONE
                    .fill(Color32::from_rgb(9, 13, 21))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("live_action_log")
                            .max_height(210.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if st.logs.is_empty() {
                                    ui.label(
                                        RichText::new("No actions logged yet.")
                                            .italics()
                                            .color(TEXT_MUTED),
                                    );
                                } else {
                                    for entry in &st.logs {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(&entry.ts)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(100, 116, 139)),
                                            );
                                            let (kbg, kfg) = log_kind_colors(&entry.kind);
                                            draw_pill(ui, &entry.kind, kbg, kfg);
                                            ui.label(
                                                RichText::new(&entry.message)
                                                    .monospace()
                                                    .size(11.5)
                                                    .color(TEXT_MAIN),
                                            );
                                        });
                                    }
                                }
                            });
                    });
            });

            ui.add_space(10.0);

            // Models & Audio Card
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ACTIVE MODELS & AUDIO")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("Audio: {}", st.audio_status))
                                .size(11.0)
                                .color(ACCENT_CYAN),
                        );
                    });
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for m in &st.models {
                        let border = if m.active {
                            Color32::from_rgba_unmultiplied(34, 197, 94, 110)
                        } else {
                            BORDER_SUBTLE
                        };
                        Frame::NONE
                            .fill(BG_CARD_ALT)
                            .stroke(Stroke::new(1.0_f32, border))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.label(
                                        RichText::new(format!("{}:", m.slot))
                                            .size(11.0)
                                            .strong()
                                            .color(TEXT_MAIN),
                                    );
                                    ui.label(
                                        RichText::new(&m.label)
                                            .size(11.0)
                                            .color(if m.active {
                                                Color32::from_rgb(209, 250, 229)
                                            } else {
                                                TEXT_MUTED
                                            }),
                                    );
                                });
                            });
                    }
                });
            });
        });
    }

    fn render_history_tab(&mut self, ui: &mut egui::Ui) {
        // Toolbar
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .hint_text("Filter saved episodes by task, transcript, modality, or status...")
                    .desired_width(ui.available_width() - 90.0),
            );
            if ui.button("Refresh").clicked() {
                self.refresh_runs();
            }
        });
        ui.label(
            RichText::new(
                "Finalized episodes only — active live runs commit automatically after 15s idle or on stop/shutdown.",
            )
            .size(10.5)
            .color(TEXT_MUTED),
        );
        ui.add_space(6.0);

        let avail = ui.available_size();
        let sidebar_w = 295.0f32.min(avail.x * 0.36);

        ui.horizontal_top(|ui| {
            // Left Sidebar: Episode list (explicit top-down layout!)
            ui.allocate_ui_with_layout(
                Vec2::new(sidebar_w, avail.y),
                egui::Layout::top_down(Align::LEFT),
                |ui| {
                    let q = self.search_query.trim().to_ascii_lowercase();
                    let mut clicked_id: Option<String> = None;

                    egui::ScrollArea::vertical()
                        .id_salt("history_run_list")
                        .show(ui, |ui| {
                            ui.set_width(sidebar_w - 10.0);
                            for r in &self.runs_cache {
                                let id = r["id"].as_str().unwrap_or("");
                                let task = r["task"].as_str().unwrap_or(id);
                                let status = r["status"].as_str().unwrap_or("saved");
                                let modality = r["modality"].as_str().unwrap_or("");
                                let turns = r["turns"].as_u64().unwrap_or(0);
                                let wall_ms = r["wall_ms"].as_f64().unwrap_or(0.0);

                                if !q.is_empty() {
                                    let hay = format!("{task} {status} {modality} {id}").to_ascii_lowercase();
                                    if !hay.contains(&q) {
                                        continue;
                                    }
                                }

                                let is_sel = self.selected_run_id.as_deref() == Some(id);
                                let bg = if is_sel {
                                    Color32::from_rgb(19, 32, 54)
                                } else {
                                    BG_CARD
                                };
                                let border = if is_sel { ACCENT_CYAN } else { BORDER_SUBTLE };

                                let resp = Frame::NONE
                                    .fill(bg)
                                    .stroke(Stroke::new(1.0_f32, border))
                                    .corner_radius(CornerRadius::same(8))
                                    .inner_margin(Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.vertical(|ui| {
                                            let short_task: String = task.chars().take(68).collect();
                                            ui.label(
                                                RichText::new(short_task)
                                                    .size(12.5)
                                                    .strong()
                                                    .color(TEXT_MAIN),
                                            );
                                            ui.add_space(4.0);
                                            ui.horizontal_wrapped(|ui| {
                                                let (sbg, sfg) = run_status_colors(status);
                                                draw_pill(ui, status, sbg, sfg);
                                                let short_mod = match modality {
                                                    "silent_voice_background_xephyr" => "silent-voice",
                                                    "stdin_background_xephyr" => "bg-xephyr",
                                                    "live_voice_episode" => "live-voice",
                                                    other => other,
                                                };
                                                draw_pill(
                                                    ui,
                                                    short_mod,
                                                    Color32::from_rgba_unmultiplied(56, 189, 248, 32),
                                                    ACCENT_CYAN,
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{turns}t · {:.1}s",
                                                        wall_ms / 1000.0
                                                    ))
                                                    .monospace()
                                                    .size(10.5)
                                                    .color(TEXT_MUTED),
                                                );
                                            });
                                        });
                                    })
                                    .response
                                    .interact(Sense::click());
                                if resp.clicked() {
                                    clicked_id = Some(id.to_string());
                                }
                                ui.add_space(5.0);
                            }
                        });

                    if let Some(cid) = clicked_id {
                        self.select_run(&cid);
                    }
                },
            );

            ui.add_space(8.0);

            // Right Detail Panel (explicit top-down layout!)
            ui.allocate_ui_with_layout(
                Vec2::new((avail.x - sidebar_w - 16.0).max(260.0), avail.y),
                egui::Layout::top_down(Align::LEFT),
                |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("history_detail_pane")
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width() - 6.0);
                        let Some(ref d) = self.selected_detail else {
                            card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new(
                                        "Select a saved episode on the left to inspect its interactive flame graph, transcripts, and visual proof.",
                                    )
                                    .italics()
                                    .color(TEXT_MUTED),
                                );
                            });
                            return;
                        };

                        let run_id = d["id"].as_str().unwrap_or("");
                        let task = d["task"].as_str().unwrap_or(run_id);
                        let status = d["status"].as_str().unwrap_or("saved");
                        let modality = d["modality"].as_str().unwrap_or("");
                        let turns = d["turns"].as_u64().unwrap_or(0);
                        let wall_ms = d["wall_ms"].as_f64().unwrap_or(0.0);

                        // 1. Episode Summary Card
                        card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("EPISODE SUMMARY")
                                        .size(10.5)
                                        .strong()
                                        .color(TEXT_MUTED),
                                );
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(run_id)
                                            .monospace()
                                            .size(10.5)
                                            .color(TEXT_MUTED),
                                    );
                                });
                            });
                            ui.add_space(4.0);
                            ui.label(RichText::new(task).size(14.5).strong().color(TEXT_MAIN));
                            ui.add_space(5.0);
                            ui.horizontal_wrapped(|ui| {
                                let (sbg, sfg) = run_status_colors(status);
                                draw_pill(ui, status, sbg, sfg);
                                draw_pill(
                                    ui,
                                    modality,
                                    Color32::from_rgba_unmultiplied(56, 189, 248, 32),
                                    ACCENT_CYAN,
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "Turns: {turns}  ·  Wall: {:.2}s",
                                        wall_ms / 1000.0
                                    ))
                                    .monospace()
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                                );
                                if let Some(wer) = d["voice"]["wer_vs_spoken"].as_f64() {
                                    ui.label(
                                        RichText::new(format!("·  WER: {:.1}%", wer * 100.0))
                                            .monospace()
                                            .size(11.5)
                                            .color(if wer > 0.45 { ACCENT_RED } else { ACCENT_GREEN }),
                                    );
                                }
                            });
                        });

                        // 2. Failures Alert Box (if any)
                        if let Some(fails) = d["failures"].as_array()
                            && !fails.is_empty()
                        {
                            ui.add_space(8.0);
                            Frame::NONE
                                .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 28))
                                .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(239, 68, 68, 110)))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::same(11))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        RichText::new(format!("FAILURES ({})", fails.len()))
                                            .size(11.0)
                                            .strong()
                                            .color(Color32::from_rgb(252, 165, 165)),
                                    );
                                    for f in fails {
                                        let code = f["code"].as_str().unwrap_or("ERR");
                                        let sum = f["summary"].as_str().unwrap_or("");
                                        ui.label(
                                            RichText::new(format!("• [{code}] {sum}"))
                                                .size(11.5)
                                                .color(Color32::from_rgb(254, 202, 202)),
                                        );
                                    }
                                });
                        }

                        // 3. Native Interactive GPU Flame Graph
                        ui.add_space(8.0);
                        card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("INTERACTIVE FLAME GRAPH (NATIVE GPU)")
                                        .size(10.5)
                                        .strong()
                                        .color(TEXT_MUTED),
                                );
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new("Hover any bar to inspect timing")
                                            .size(10.5)
                                            .color(TEXT_MUTED),
                                    );
                                });
                            });
                            ui.add_space(6.0);
                            draw_native_flamegraph(ui, &self.selected_spans);
                        });

                        // 4. Voice Transcripts
                        if let Some(trans) = d["transcripts"].as_array()
                            && !trans.is_empty()
                        {
                            ui.add_space(8.0);
                            card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new("VOICE TRANSCRIPTS")
                                        .size(10.5)
                                        .strong()
                                        .color(TEXT_MUTED),
                                );
                                ui.add_space(4.0);
                                for t in trans {
                                    if let Some(s) = t.as_str() {
                                        Frame::NONE
                                            .fill(BG_CARD_ALT)
                                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(Margin::symmetric(9, 6))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.label(
                                                    RichText::new(format!("\"{s}\""))
                                                        .monospace()
                                                        .size(12.0)
                                                        .color(TEXT_MAIN),
                                                );
                                            });
                                    }
                                }
                            });
                        }

                        // 5. Visual Proof (Native GPU Contact Sheet Texture)
                        if let Some((_, ref tex)) = self.contact_texture {
                            ui.add_space(8.0);
                            card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new("VISUAL PROOF (KEYFRAME CONTACT SHEET)")
                                        .size(10.5)
                                        .strong()
                                        .color(TEXT_MUTED),
                                );
                                ui.add_space(6.0);
                                let tex_size = tex.size_vec2();
                                let max_w = ui.available_width();
                                let scale = (max_w / tex_size.x.max(1.0)).min(1.0);
                                ui.image((tex.id(), tex_size * scale));
                            });
                        }

                        // 6. Turn-by-Turn Execution Log
                        if let Some(tlog) = d["turn_log"].as_array()
                            && !tlog.is_empty()
                        {
                            ui.add_space(8.0);
                            card_frame().show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!("TURN-BY-TURN EXECUTION ({})", tlog.len()))
                                        .size(10.5)
                                        .strong()
                                        .color(TEXT_MUTED),
                                );
                                ui.add_space(5.0);
                                for t in tlog {
                                    Frame::NONE
                                        .fill(BG_CARD_ALT)
                                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(Margin::symmetric(9, 7))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            let tn = t["turn"].as_u64().unwrap_or(0);
                                            let tool = t["tool"].as_str().unwrap_or("");
                                            let inf = t["inference_ms"].as_f64().unwrap_or(0.0);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(format!("Turn {tn} · {tool}"))
                                                        .monospace()
                                                        .strong()
                                                        .size(11.0)
                                                        .color(ACCENT_CYAN),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        if inf > 0.0 {
                                                            ui.label(
                                                                RichText::new(format!("{inf:.0} ms"))
                                                                    .monospace()
                                                                    .size(10.5)
                                                                    .color(TEXT_MUTED),
                                                            );
                                                        }
                                                    },
                                                );
                                            });
                                            if let Some(obs) = t["observation"].as_str()
                                                && !obs.is_empty()
                                            {
                                                ui.label(
                                                    RichText::new(obs)
                                                        .size(11.5)
                                                        .color(Color32::from_rgb(203, 213, 225)),
                                                );
                                            }
                                            if let Some(cmds) = t["commands"].as_array()
                                                && !cmds.is_empty()
                                            {
                                                ui.label(
                                                    RichText::new(serde_json::to_string(cmds).unwrap_or_default())
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(Color32::from_rgb(134, 239, 172)),
                                                );
                                            }
                                        });
                                    ui.add_space(4.0);
                                }
                            });
                        }
                    });
            });
        });
    }
}

/// Custom GPU-painted interactive Flame Graph widget with hover tooltips and process summary.
fn draw_native_flamegraph(ui: &mut egui::Ui, spans: &[Span]) {
    if spans.is_empty() {
        ui.label(
            RichText::new("No execution spans recorded for this run.")
                .italics()
                .color(TEXT_MUTED),
        );
        return;
    }

    let total_ms = spans
        .iter()
        .map(|s| s.start_ms + s.duration_ms)
        .fold(1.0f64, f64::max);

    // Process totals chips
    let mut by_proc: BTreeMap<&str, (f64, usize)> = BTreeMap::new();
    for s in spans {
        let e = by_proc.entry(&s.process).or_insert((0.0, 0));
        e.0 += s.duration_ms;
        e.1 += 1;
    }
    ui.horizontal_wrapped(|ui| {
        for (proc_name, (ms, cnt)) in &by_proc {
            let pct = (*ms / total_ms) * 100.0;
            Frame::NONE
                .fill(BG_CARD_ALT)
                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("{proc_name}: {ms:.0}ms ({cnt}× · {pct:.0}%)"))
                            .monospace()
                            .size(10.5)
                            .color(ACCENT_CYAN),
                    );
                });
        }
    });
    ui.add_space(6.0);

    // Ordered unique lanes
    let mut lanes: Vec<&str> = Vec::new();
    for s in spans {
        if !lanes.contains(&s.lane.as_str()) {
            lanes.push(&s.lane);
        }
    }

    let row_h = 34.0f32;
    let top_pad = 22.0f32;
    let left_pad = 148.0f32;
    let right_pad = 12.0f32;
    let avail_w = ui.available_width().max(320.0);
    let total_h = top_pad + (lanes.len() as f32) * row_h + 10.0;

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail_w, total_h), Sense::hover());
    let painter = ui.painter_at(rect);

    // Canvas backdrop
    painter.rect_filled(rect, CornerRadius::same(8), Color32::from_rgb(13, 17, 23));
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(1.0_f32, BORDER_SUBTLE),
        egui::StrokeKind::Inside,
    );

    let plot_x = rect.min.x + left_pad;
    let plot_w = (rect.width() - left_pad - right_pad).max(60.0);

    // Vertical grid ticks
    for i in 0..=5 {
        let frac = i as f32 / 5.0;
        let x = plot_x + frac * plot_w;
        let ms = (frac as f64) * total_ms;
        painter.line_segment(
            [Pos2::new(x, rect.min.y + top_pad), Pos2::new(x, rect.max.y - 4.0)],
            Stroke::new(1.0_f32, Color32::from_rgb(36, 44, 56)),
        );
        painter.text(
            Pos2::new(x, rect.min.y + 11.0),
            Align2::CENTER_CENTER,
            format!("{ms:.0}ms"),
            FontId::monospace(9.5),
            TEXT_MUTED,
        );
    }

    // Lane backgrounds & labels
    for (idx, lane) in lanes.iter().enumerate() {
        let y0 = rect.min.y + top_pad + (idx as f32) * row_h;
        let lane_rect = Rect::from_min_size(Pos2::new(rect.min.x + 1.0, y0), Vec2::new(rect.width() - 2.0, row_h));
        let bg = if idx % 2 == 0 {
            Color32::from_rgb(20, 26, 36)
        } else {
            Color32::from_rgb(16, 21, 30)
        };
        painter.rect_filled(lane_rect, CornerRadius::ZERO, bg);
        let short_lane: String = lane.chars().take(20).collect();
        painter.text(
            Pos2::new(rect.min.x + 10.0, y0 + row_h * 0.5),
            Align2::LEFT_CENTER,
            short_lane,
            FontId::proportional(11.0),
            TEXT_MAIN,
        );
    }

    // Draw span bars + detect hovered span
    let pointer = resp.hover_pos();
    let mut hovered_tip: Option<String> = None;

    for s in spans {
        let lane_idx = lanes.iter().position(|l| *l == s.lane.as_str()).unwrap_or(0);
        let y = rect.min.y + top_pad + (lane_idx as f32) * row_h + 5.0;
        let x = plot_x + ((s.start_ms / total_ms) as f32) * plot_w;
        let w = (((s.duration_ms / total_ms) as f32) * plot_w).max(5.0);
        let bar_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w.min(rect.max.x - right_pad - x).max(4.0), row_h - 10.0));
        let col = lane_color_rgb(&s.lane, s.ok);
        let is_hovered = pointer.is_some_and(|p| bar_rect.contains(p));

        painter.rect_filled(bar_rect, CornerRadius::same(4), col);
        if is_hovered {
            painter.rect_stroke(
                bar_rect,
                CornerRadius::same(4),
                Stroke::new(2.0_f32, Color32::WHITE),
                egui::StrokeKind::Outside,
            );
            let pct = (s.duration_ms / total_ms) * 100.0;
            hovered_tip = Some(format!(
                "[{}] {} ({})\nDuration: {:.1} ms ({:.1}%)\nStart: {:.1} ms\n{}",
                s.process, s.name, s.lane, s.duration_ms, pct, s.start_ms, s.detail
            ));
        }

        if bar_rect.width() >= 54.0 {
            let max_chars = ((bar_rect.width() - 8.0) / 6.2) as usize;
            let lbl: String = format!("{} ({:.0}ms)", s.name, s.duration_ms)
                .chars()
                .take(max_chars.max(4))
                .collect();
            painter.text(
                Pos2::new(bar_rect.min.x + 5.0, bar_rect.center().y),
                Align2::LEFT_CENTER,
                lbl,
                FontId::proportional(10.0),
                Color32::from_rgb(13, 17, 23),
            );
        }
    }

    if let Some(tip) = hovered_tip {
        egui::show_tooltip_at_pointer(ui.ctx(), ui.layer_id(), egui::Id::new("fg_span_tip"), |ui| {
            ui.set_max_width(380.0);
            ui.label(RichText::new(tip).monospace().size(11.0).color(TEXT_MAIN));
        });
    }
}

fn load_spans_for_run(dir: PathBuf) -> Vec<Span> {
    let Ok(raw) = fs::read_to_string(dir.join("spans.jsonl")) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|l| serde_json::from_str::<Span>(l).ok())
        .collect()
}

fn card_frame() -> Frame {
    Frame::NONE
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::same(13))
}

fn tab_button(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let btn = egui::Button::new(
        RichText::new(label)
            .size(12.0)
            .strong()
            .color(if active { TEXT_MAIN } else { TEXT_MUTED }),
    )
    .fill(if active { BG_ELEVATED } else { Color32::TRANSPARENT })
    .stroke(if active {
        Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 92))
    } else {
        Stroke::NONE
    })
    .corner_radius(CornerRadius::same(6));
    ui.add(btn).clicked()
}

fn draw_pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(99))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().size(10.0).strong().color(fg))
                    .extend(),
            );
        });
}

fn toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let desired_size = Vec2::new(42.0, 22.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let bg = if *on {
        Color32::from_rgba_unmultiplied(34, 197, 94, 85)
    } else {
        Color32::from_rgb(43, 54, 77)
    };
    let border = if *on {
        ACCENT_GREEN
    } else {
        Color32::from_rgb(60, 76, 107)
    };
    let radius = rect.height() * 0.5;
    ui.painter().rect_filled(rect, CornerRadius::same(radius as u8), bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(radius as u8),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let cx = if *on {
        rect.max.x - radius
    } else {
        rect.min.x + radius
    };
    ui.painter().circle_filled(
        Pos2::new(cx, rect.center().y),
        radius - 3.0,
        if *on { ACCENT_GREEN } else { Color32::from_rgb(226, 232, 240) },
    );
    response
}

fn status_colors(st: &str) -> (Color32, Color32, Color32) {
    match st.to_ascii_uppercase().as_str() {
        "LOCKED" => (
            ACCENT_AMBER,
            Color32::from_rgba_unmultiplied(245, 158, 11, 36),
            ACCENT_AMBER,
        ),
        "ACTING" | "THINKING" => (
            ACCENT_CYAN,
            Color32::from_rgba_unmultiplied(56, 189, 248, 36),
            ACCENT_CYAN,
        ),
        "STOPPED" | "INTERRUPTED" => (
            ACCENT_RED,
            Color32::from_rgba_unmultiplied(239, 68, 68, 36),
            ACCENT_RED,
        ),
        _ => (
            ACCENT_GREEN,
            Color32::from_rgba_unmultiplied(34, 197, 94, 36),
            ACCENT_GREEN,
        ),
    }
}

fn log_kind_colors(kind: &str) -> (Color32, Color32) {
    match kind {
        "VOICE" => (
            Color32::from_rgba_unmultiplied(56, 189, 248, 38),
            Color32::from_rgb(125, 211, 252),
        ),
        "ACT" => (
            Color32::from_rgba_unmultiplied(34, 197, 94, 38),
            Color32::from_rgb(134, 239, 172),
        ),
        "STOP" | "WARN" => (
            Color32::from_rgba_unmultiplied(239, 68, 68, 42),
            Color32::from_rgb(252, 165, 165),
        ),
        _ => (
            Color32::from_rgba_unmultiplied(245, 158, 11, 38),
            Color32::from_rgb(253, 230, 138),
        ),
    }
}

fn run_status_colors(status: &str) -> (Color32, Color32) {
    match status {
        "passed" | "completed" => (
            Color32::from_rgba_unmultiplied(34, 197, 94, 38),
            Color32::from_rgb(134, 239, 172),
        ),
        "failed" | "interrupted" => (
            Color32::from_rgba_unmultiplied(239, 68, 68, 38),
            Color32::from_rgb(252, 165, 165),
        ),
        _ => (
            Color32::from_rgba_unmultiplied(148, 163, 184, 36),
            Color32::from_rgb(203, 213, 225),
        ),
    }
}

fn lane_color_rgb(lane: &str, ok: bool) -> Color32 {
    if !ok {
        return ACCENT_RED;
    }
    if lane.contains("Voice") || lane.contains("STT") {
        ACCENT_PURPLE
    } else if lane.contains("Eyes") {
        Color32::from_rgb(57, 197, 207)
    } else if lane.contains("Brain") {
        ACCENT_ORANGE
    } else if lane.contains("Hands") {
        Color32::from_rgb(63, 185, 80)
    } else {
        Color32::from_rgb(88, 166, 255)
    }
}
