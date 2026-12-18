//! Pure-Rust execution span recorder, interactive HTML/SVG flame graph generator,
//! and Chrome/Perfetto `trace_perfetto.json` exporter for `jarvis-live`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Span {
    pub lane: String,
    pub process: String,
    pub name: String,
    pub start_ms: f64,
    pub duration_ms: f64,
    pub detail: String,
    pub ok: bool,
}

pub struct SpanRecorder {
    t0: Instant,
    title: String,
    dir: PathBuf,
    spans: Vec<Span>,
}

impl SpanRecorder {
    pub fn new(title: impl Into<String>, dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self {
            t0: Instant::now(),
            title: title.into(),
            dir,
            spans: Vec::new(),
        }
    }

    pub fn now_ms(&self) -> f64 {
        (self.t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0
    }

    pub fn record(
        &mut self,
        lane: impl Into<String>,
        process: impl Into<String>,
        name: impl Into<String>,
        start_ms: f64,
        duration_ms: f64,
        detail: impl Into<String>,
        ok: bool,
    ) {
        let span = Span {
            lane: lane.into(),
            process: process.into(),
            name: name.into(),
            start_ms: (start_ms * 10.0).round() / 10.0,
            duration_ms: (duration_ms.max(0.1) * 10.0).round() / 10.0,
            detail: detail.into(),
            ok,
        };
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("spans.jsonl"))
        {
            if let Ok(line) = serde_json::to_string(&span) {
                let _ = writeln!(f, "{line}");
            }
        }
        self.spans.push(span);
    }

    /// Writes `flamegraph.html` and `trace_perfetto.json` into `self.dir`.
    pub fn flush_artifacts(&self) -> Result<(PathBuf, PathBuf), String> {
        write_artifacts(&self.dir, &self.title, &self.spans)
    }
}

/// Parses `TIMING: key=12.3ms ...` lines from `jarvis-mcp` tool responses.
pub fn parse_timing_field(text: &str, key: &str) -> Option<f64> {
    let prefix = format!("{key}=");
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("TIMING:") {
            for tok in rest.split_whitespace() {
                if let Some(val) = tok.strip_prefix(&prefix) {
                    let num = val.trim_end_matches("ms");
                    if let Ok(ms) = num.parse::<f64>() {
                        return Some(ms);
                    }
                }
            }
        }
    }
    None
}

/// Regenerates `flamegraph.html` + `trace_perfetto.json` from an existing run directory
/// (`spans.jsonl` preferred, with fallback to legacy `attempt_1.jsonl`).
pub fn generate_from_dir(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let spans_path = dir.join("spans.jsonl");
    let mut spans = Vec::new();
    if spans_path.exists() {
        let raw = fs::read_to_string(&spans_path)
            .map_err(|e| format!("failed to read {}: {e}", spans_path.display()))?;
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(s) = serde_json::from_str::<Span>(line) {
                spans.push(s);
            }
        }
    } else {
        let legacy = dir.join("attempt_1.jsonl");
        let raw = fs::read_to_string(&legacy)
            .map_err(|e| format!("no spans.jsonl or attempt_1.jsonl in {}: {e}", dir.display()))?;
        let mut cursor = 0.0f64;
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let turn = v["turn"].as_u64().unwrap_or(0);
            if let Some(obs_ms) = v["observation_ms"].as_f64() {
                spans.push(Span {
                    lane: "Eyes (jarvis-mcp)".into(),
                    process: "jarvis-mcp".into(),
                    name: format!("turn {turn} desktop_look"),
                    start_ms: cursor,
                    duration_ms: obs_ms.max(0.5),
                    detail: v["header"].as_str().unwrap_or("").into(),
                    ok: true,
                });
                cursor += obs_ms;
            }
            if let Some(inf_ms) = v["inference_ms"].as_f64() {
                spans.push(Span {
                    lane: "Brain (VLM)".into(),
                    process: "brain-http".into(),
                    name: format!("turn {turn} brain_vlm"),
                    start_ms: cursor,
                    duration_ms: inf_ms.max(0.5),
                    detail: v["observation"].as_str().unwrap_or("").chars().take(120).collect(),
                    ok: true,
                });
                cursor += inf_ms;
            }
            if let Some(act_ms) = v["act_ms"].as_f64()
                && act_ms > 0.0
            {
                spans.push(Span {
                    lane: "Hands (X11 / AT-SPI2)".into(),
                    process: "jarvis-mcp".into(),
                    name: format!("turn {turn} desktop_act"),
                    start_ms: cursor,
                    duration_ms: act_ms.max(0.5),
                    detail: v["commands"].to_string(),
                    ok: true,
                });
                cursor += act_ms;
            }
        }
    }
    let title = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("jarvis-run")
        .to_string();
    write_artifacts(dir, &title, &spans)
}

fn lane_color(lane: &str, ok: bool) -> &'static str {
    if !ok {
        return "#f85149";
    }
    if lane.contains("Voice") || lane.contains("STT") {
        "#a371f7"
    } else if lane.contains("Eyes") {
        "#39c5cf"
    } else if lane.contains("Brain") {
        "#f0883e"
    } else if lane.contains("Hands") {
        "#3fb950"
    } else {
        "#58a6ff"
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn write_artifacts(dir: &Path, title: &str, spans: &[Span]) -> Result<(PathBuf, PathBuf), String> {
    fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;

    // 1. Perfetto / Speedscope traceEvents JSON
    let mut trace_events = Vec::new();
    let mut lane_ids: BTreeMap<String, usize> = BTreeMap::new();
    for s in spans {
        let next = lane_ids.len() + 1;
        let tid = *lane_ids.entry(s.lane.clone()).or_insert(next);
        trace_events.push(json!({
            "name": s.name,
            "cat": s.lane,
            "ph": "X",
            "ts": (s.start_ms * 1000.0).round() as u64,
            "dur": (s.duration_ms * 1000.0).round() as u64,
            "pid": s.process,
            "tid": tid,
            "args": { "detail": s.detail, "ok": s.ok }
        }));
    }
    let perfetto_path = dir.join("trace_perfetto.json");
    let perfetto_json = serde_json::to_string_pretty(&json!({
        "displayTimeUnit": "ms",
        "traceEvents": trace_events
    }))
    .unwrap_or_default();
    fs::write(&perfetto_path, perfetto_json)
        .map_err(|e| format!("failed to write {}: {e}", perfetto_path.display()))?;

    // 2. Self-contained interactive HTML/SVG flame graph
    let total_ms = spans
        .iter()
        .map(|s| s.start_ms + s.duration_ms)
        .fold(1.0f64, f64::max);

    let mut lanes: Vec<String> = Vec::new();
    for s in spans {
        if !lanes.contains(&s.lane) {
            lanes.push(s.lane.clone());
        }
    }
    if lanes.is_empty() {
        lanes.push("Run".into());
    }

    let mut by_process: BTreeMap<String, (f64, usize)> = BTreeMap::new();
    for s in spans {
        let ent = by_process.entry(s.process.clone()).or_insert((0.0, 0));
        ent.0 += s.duration_ms;
        ent.1 += 1;
    }

    let svg_w = 1160.0f64;
    let left_pad = 190.0f64;
    let right_pad = 24.0f64;
    let plot_w = svg_w - left_pad - right_pad;
    let row_h = 38.0f64;
    let top_pad = 36.0f64;
    let svg_h = top_pad + (lanes.len() as f64) * row_h + 24.0;

    let mut svg = String::new();
    // Grid ticks
    let tick_count = 6;
    for i in 0..=tick_count {
        let frac = i as f64 / tick_count as f64;
        let x = left_pad + frac * plot_w;
        let ms = frac * total_ms;
        svg.push_str(&format!(
            r##"<line x1="{x:.1}" y1="{top_pad:.1}" x2="{x:.1}" y2="{:.1}" stroke="#30363d" stroke-dasharray="3,3"/>"##,
            svg_h - 14.0
        ));
        svg.push_str(&format!(
            r##"<text x="{x:.1}" y="22" fill="#8b949e" font-size="11" text-anchor="middle">{ms:.0} ms</text>"##
        ));
    }

    // Lane backgrounds & labels
    for (idx, lane) in lanes.iter().enumerate() {
        let y = top_pad + (idx as f64) * row_h;
        let bg = if idx % 2 == 0 { "#161b22" } else { "#12171e" };
        svg.push_str(&format!(
            r##"<rect x="0" y="{y:.1}" width="{svg_w:.1}" height="{row_h:.1}" fill="{bg}"/>"##
        ));
        svg.push_str(&format!(
            r##"<text x="12" y="{:.1}" fill="#c9d1d9" font-size="12" font-weight="600">{}</text>"##,
            y + 23.0,
            html_escape(lane)
        ));
    }

    // Span bars
    for s in spans {
        let lane_idx = lanes.iter().position(|l| l == &s.lane).unwrap_or(0);
        let y = top_pad + (lane_idx as f64) * row_h + 6.0;
        let x = left_pad + (s.start_ms / total_ms) * plot_w;
        let w = ((s.duration_ms / total_ms) * plot_w).max(4.0);
        let pct = (s.duration_ms / total_ms) * 100.0;
        let color = lane_color(&s.lane, s.ok);
        let tip = html_escape(&format!(
            "[{}] {} ({}) | {:.1}ms ({:.1}%) | start={:.1}ms | {}",
            s.process, s.name, s.lane, s.duration_ms, pct, s.start_ms, s.detail
        ));
        svg.push_str(&format!(
            r##"<g class="bar" data-tip="{tip}"><rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="26" rx="4" fill="{color}" fill-opacity="0.88" stroke="#0d1117" stroke-width="1"/>"##
        ));
        if w >= 68.0 {
            let max_chars = ((w - 10.0) / 6.5) as usize;
            let raw_lbl = format!("{} ({:.0}ms)", s.name, s.duration_ms);
            let lbl: String = raw_lbl.chars().take(max_chars.max(4)).collect();
            svg.push_str(&format!(
                r##"<text x="{:.1}" y="{:.1}" fill="#0d1117" font-size="11" font-weight="700">{}</text>"##,
                x + 5.0,
                y + 17.0,
                html_escape(&lbl)
            ));
        }
        svg.push_str("</g>");
    }

    // Process breakdown cards
    let mut cards = String::new();
    for (proc_name, (ms, cnt)) in &by_process {
        let pct = (*ms / total_ms) * 100.0;
        cards.push_str(&format!(
            r##"<div class="card"><div class="k">{}</div><div class="v">{ms:.0} ms</div><div class="s">{cnt} calls · {pct:.1}%</div></div>"##,
            html_escape(proc_name)
        ));
    }

    // Chronological table rows
    let mut rows = String::new();
    for s in spans {
        let pct = (s.duration_ms / total_ms) * 100.0;
        let badge = if s.ok { "ok" } else { "err" };
        let detail_short: String = s.detail.chars().take(120).collect();
        rows.push_str(&format!(
            r##"<tr><td>{:.1} ms</td><td><b>{:.1} ms</b></td><td>{:.1}%</td><td><code>{}</code></td><td>{}</td><td><span class="tag {badge}">{}</span></td><td class="det">{}</td></tr>"##,
            s.start_ms,
            s.duration_ms,
            pct,
            html_escape(&s.process),
            html_escape(&s.name),
            html_escape(&s.lane),
            html_escape(&detail_short),
        ));
    }

    let html = format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<title>Jarvis CUA Flame Graph — {title_esc}</title>
<style>
  body {{ margin:0; padding:24px; background:#0d1117; color:#c9d1d9; font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif; }}
  h1 {{ margin:0 0 6px 0; font-size:20px; color:#f0f6fc; }}
  .sub {{ color:#8b949e; font-size:13px; margin-bottom:18px; }}
  .cards {{ display:flex; flex-wrap:wrap; gap:12px; margin-bottom:18px; }}
  .card {{ background:#161b22; border:1px solid #30363d; border-radius:8px; padding:10px 14px; min-width:140px; }}
  .card .k {{ font-size:12px; color:#8b949e; font-family:monospace; }}
  .card .v {{ font-size:18px; font-weight:700; color:#f0f6fc; margin:2px 0; }}
  .card .s {{ font-size:11px; color:#8b949e; }}
  .panel {{ background:#161b22; border:1px solid #30363d; border-radius:10px; padding:12px; overflow-x:auto; margin-bottom:18px; }}
  svg {{ display:block; width:100%; height:auto; }}
  .bar {{ cursor:pointer; }}
  .bar:hover rect {{ stroke:#f0f6fc; stroke-width:2; }}
  #tip {{ position:fixed; display:none; background:#1f242c; border:1px solid #58a6ff; color:#f0f6fc; padding:8px 10px; border-radius:6px; font-size:12px; max-width:460px; pointer-events:none; z-index:99; box-shadow:0 6px 20px rgba(0,0,0,0.45); }}
  table {{ width:100%; border-collapse:collapse; font-size:12px; }}
  th, td {{ text-align:left; padding:7px 10px; border-bottom:1px solid #21262d; }}
  th {{ color:#8b949e; font-weight:600; }}
  code {{ background:#21262d; padding:2px 5px; border-radius:4px; color:#79c0ff; }}
  .tag {{ padding:2px 6px; border-radius:4px; font-size:11px; font-weight:600; }}
  .tag.ok {{ background:#1f3a2e; color:#3fb950; }}
  .tag.err {{ background:#3d1f24; color:#f85149; }}
  .det {{ color:#8b949e; max-width:380px; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }}
</style>
</head>
<body>
  <h1>Jarvis CUA Execution Flame Graph — {title_esc}</h1>
  <div class="sub">Total wall time: <b>{total_ms:.1} ms</b> · Spans recorded: <b>{span_count}</b> · Also exported to <code>trace_perfetto.json</code></div>
  <div class="cards">{cards}</div>
  <div class="panel">
    <svg viewBox="0 0 {svg_w:.0} {svg_h:.0}" xmlns="http://www.w3.org/2000/svg">{svg}</svg>
  </div>
  <div class="panel">
    <table>
      <thead><tr><th>Start</th><th>Duration</th><th>%</th><th>Process</th><th>Operation</th><th>Lane</th><th>Detail</th></tr></thead>
      <tbody>{rows}</tbody>
    </table>
  </div>
  <div id="tip"></div>
  <script>
    const tip = document.getElementById('tip');
    document.querySelectorAll('.bar').forEach(el => {{
      el.addEventListener('mousemove', e => {{
        tip.textContent = el.getAttribute('data-tip');
        tip.style.display = 'block';
        tip.style.left = Math.min(e.clientX + 14, window.innerWidth - 480) + 'px';
        tip.style.top = (e.clientY + 14) + 'px';
      }});
      el.addEventListener('mouseleave', () => {{ tip.style.display = 'none'; }});
    }});
  </script>
</body>
</html>"##,
        title_esc = html_escape(title),
        span_count = spans.len(),
    );

    let html_path = dir.join("flamegraph.html");
    fs::write(&html_path, html)
        .map_err(|e| format!("failed to write {}: {e}", html_path.display()))?;

    // 3. Standalone SVG image (`flamegraph.svg`)
    let svg_doc = format!(
        r##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="{svg_w:.0}" height="{:.0}" viewBox="0 0 {svg_w:.0} {:.0}" style="background:#0d1117;font-family:-apple-system,BlinkMacSystemFont,Segoe UI,Roboto,sans-serif">
  <rect x="0" y="0" width="{svg_w:.0}" height="{:.0}" fill="#0d1117"/>
  <text x="16" y="24" fill="#f0f6fc" font-size="15" font-weight="700">Jarvis CUA Flame Graph — {title_esc}</text>
  <text x="16" y="42" fill="#8b949e" font-size="11">Total wall time: {total_ms:.1} ms · Spans: {span_count}</text>
  <g transform="translate(0,52)">{svg}</g>
</svg>"##,
        svg_h + 56.0,
        svg_h + 56.0,
        svg_h + 56.0,
        title_esc = html_escape(title),
        span_count = spans.len(),
    );
    let _ = fs::write(dir.join("flamegraph.svg"), svg_doc);

    // 4. Rasterized PNG image (`flamegraph.png`) for direct visual inspection & reports
    let _ = render_flamegraph_png(dir, title, spans);

    Ok((html_path, perfetto_path))
}

/// Renders a crisp dark-mode `flamegraph.png` directly from `spans` using Python Pillow (if installed).
/// Never fails the run if Pillow is absent; returns `Some(path)` on success.
pub fn render_flamegraph_png(dir: &Path, title: &str, spans: &[Span]) -> Option<PathBuf> {
    let png_path = dir.join("flamegraph.png");
    let data_path = dir.join(".flamegraph_render_tmp.json");
    let payload = json!({
        "title": title,
        "spans": spans,
        "out_png": png_path.display().to_string(),
    });
    fs::write(&data_path, serde_json::to_string(&payload).ok()?).ok()?;

    let py = r#"
import json, sys
from PIL import Image, ImageDraw, ImageFont

cfg = json.load(open(sys.argv[1]))
spans = cfg["spans"]
title = cfg["title"]
out_png = cfg["out_png"]

W = 1400
LEFT = 230
RIGHT = 32
PLOT_W = W - LEFT - RIGHT
ROW_H = 44
TOP = 112

lanes = []
for s in spans:
    if s["lane"] not in lanes:
        lanes.append(s["lane"])
if not lanes:
    lanes = ["Run"]

total_ms = max([s["start_ms"] + s["duration_ms"] for s in spans] + [1.0])
H = TOP + len(lanes) * ROW_H + 110

img = Image.new("RGB", (W, H), (13, 17, 23))
draw = ImageDraw.Draw(img)

def load_font(size):
    for p in (
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ):
        try:
            return ImageFont.truetype(p, size)
        except Exception:
            pass
    return ImageFont.load_default()

f_title = load_font(20)
f_sub = load_font(13)
f_lane = load_font(13)
f_bar = load_font(11)

draw.text((20, 16), f"Jarvis CUA Flame Graph — {title}", fill=(240, 246, 252), font=f_title)
draw.text((20, 44), f"Total wall time: {total_ms:.1f} ms  |  Spans: {len(spans)}", fill=(139, 148, 158), font=f_sub)

# Process totals bar
by_proc = {}
for s in spans:
    p = s["process"]
    by_proc[p] = by_proc.get(p, 0.0) + float(s["duration_ms"])
proc_summary = "   ·   ".join(f"{k}: {v:.0f}ms ({(v/total_ms)*100:.0f}%)" for k, v in sorted(by_proc.items(), key=lambda kv: -kv[1])[:6])
draw.text((20, 66), proc_summary, fill=(121, 192, 255), font=f_sub)

# Grid ticks
for i in range(7):
    frac = i / 6.0
    x = int(LEFT + frac * PLOT_W)
    ms = frac * total_ms
    draw.line([(x, TOP), (x, TOP + len(lanes) * ROW_H)], fill=(48, 54, 61), width=1)
    draw.text((max(LEFT, x - 20), TOP - 20), f"{ms:.0f}ms", fill=(139, 148, 158), font=f_bar)

def lane_rgb(lane, ok):
    if not ok:
        return (248, 81, 73)
    if "Voice" in lane or "STT" in lane:
        return (163, 113, 247)
    if "Eyes" in lane:
        return (57, 197, 207)
    if "Brain" in lane:
        return (240, 136, 62)
    if "Hands" in lane:
        return (63, 185, 80)
    return (88, 166, 255)

for idx, lane in enumerate(lanes):
    y = TOP + idx * ROW_H
    bg = (22, 27, 34) if idx % 2 == 0 else (18, 23, 30)
    draw.rectangle([(0, y), (W, y + ROW_H)], fill=bg)
    draw.text((16, y + 14), lane[:28], fill=(201, 209, 217), font=f_lane)

for s in spans:
    idx = lanes.index(s["lane"])
    y = TOP + idx * ROW_H + 7
    x = int(LEFT + (s["start_ms"] / total_ms) * PLOT_W)
    w = max(5, int((s["duration_ms"] / total_ms) * PLOT_W))
    col = lane_rgb(s["lane"], s["ok"])
    draw.rounded_rectangle([(x, y), (min(W - RIGHT, x + w), y + 30)], radius=4, fill=col, outline=(13, 17, 23))
    if w >= 66:
        lbl = f"{s['name']} ({s['duration_ms']:.0f}ms)"
        max_ch = max(4, (w - 10) // 7)
        draw.text((x + 6, y + 8), lbl[:max_ch], fill=(13, 17, 23), font=f_bar)

# Top 3 slowest spans footer
footer_y = TOP + len(lanes) * ROW_H + 16
draw.text((20, footer_y), "Slowest stages:", fill=(240, 246, 252), font=f_lane)
top3 = sorted(spans, key=lambda s: -float(s["duration_ms"]))[:3]
for i, s in enumerate(top3):
    pct = (float(s["duration_ms"]) / total_ms) * 100.0
    txt = f"{i+1}. [{s['lane']}] {s['name']}: {s['duration_ms']:.1f}ms ({pct:.1f}%) — {str(s['detail'])[:70]}"
    draw.text((24, footer_y + 22 + i * 20), txt, fill=(139, 148, 158), font=f_bar)

img.save(out_png)
"#;

    let status = std::process::Command::new("python3")
        .args(["-c", py])
        .arg(&data_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    let _ = fs::remove_file(&data_path);
    if status.success() && png_path.exists() {
        Some(png_path)
    } else {
        None
    }
}

/// Generates a `task_replay.mp4` video (via `ffmpeg`) and a labeled `contact_sheet.png` (via Pillow)
/// from `<run_dir>/frames/turn_*.jpg`. Returns `(video_path, contact_sheet_path)`.
pub fn render_visual_proof(run_dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let frames_dir = run_dir.join("frames");
    let Ok(rd) = fs::read_dir(&frames_dir) else {
        return (None, None);
    };
    let mut frames: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jpg"))
        .collect();
    frames.sort();
    if frames.is_empty() {
        return (None, None);
    }

    // 1. MP4 replay video via ffmpeg concat demuxer (1.2s per turn frame so humans can watch clearly)
    let concat_list = run_dir.join(".frames_concat.txt");
    let mut list_body = String::new();
    for f in &frames {
        if let Ok(abs) = fs::canonicalize(f) {
            list_body.push_str(&format!("file '{}'\nduration 1.2\n", abs.display()));
        }
    }
    if let Some(last) = frames.last().and_then(|f| fs::canonicalize(f).ok()) {
        list_body.push_str(&format!("file '{}'\n", last.display()));
    }
    let video_path = run_dir.join("task_replay.mp4");
    let video_ok = fs::write(&concat_list, list_body).is_ok()
        && std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
            ])
            .arg(&concat_list)
            .args([
                "-vf",
                "scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-r",
                "10",
            ])
            .arg(&video_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success() && video_path.exists());
    let _ = fs::remove_file(&concat_list);

    // 2. Contact sheet PNG (labeled grid of up to 9 keyframes)
    let sheet_path = run_dir.join("contact_sheet.png");
    let py = r#"
import glob, math, os, sys
from PIL import Image, ImageDraw

frames = sorted(glob.glob(os.path.join(sys.argv[1], "*.jpg")))[:9]
if not frames:
    sys.exit(1)
cols = min(3, len(frames))
rows = math.ceil(len(frames) / cols)
tw, th = 420, 236
pad = 14
hdr = 24
sheet = Image.new("RGB", (cols * (tw + pad) + pad, rows * (th + hdr + pad) + pad), (13, 17, 23))
draw = ImageDraw.Draw(sheet)
for idx, fp in enumerate(frames):
    r, c = divmod(idx, cols)
    x = pad + c * (tw + pad)
    y = pad + r * (th + hdr + pad)
    im = Image.open(fp).convert("RGB").resize((tw, th))
    sheet.paste(im, (x, y + hdr))
    draw.rectangle([(x, y), (x + tw, y + hdr)], fill=(22, 27, 34))
    draw.text((x + 8, y + 5), os.path.basename(fp), fill=(201, 209, 217))
sheet.save(sys.argv[2])
"#;
    let sheet_ok = std::process::Command::new("python3")
        .args(["-c", py])
        .arg(&frames_dir)
        .arg(&sheet_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success() && sheet_path.exists());

    (video_ok.then_some(video_path), sheet_ok.then_some(sheet_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_timing_fields_and_writes_flamegraph() {
        let txt = "FRAME: 1280x720 JPEG\nTIMING: capture=18.4ms som=11.2ms annotate=3.1ms\nOS_DELTA: none";
        assert_eq!(parse_timing_field(txt, "capture"), Some(18.4));
        assert_eq!(parse_timing_field(txt, "som"), Some(11.2));
        assert_eq!(parse_timing_field(txt, "annotate"), Some(3.1));

        let tmp = std::env::temp_dir().join(format!("jarvis-fg-test-{}", std::process::id()));
        let mut rec = SpanRecorder::new("unit-test", tmp.clone());
        rec.record("Eyes (jarvis-mcp)", "jarvis-mcp", "desktop_look", 0.0, 32.0, "1280x720", true);
        rec.record("Brain (VLM)", "brain-http", "brain_vlm", 32.0, 1200.0, "tool=act", true);
        rec.record("Hands (X11 / AT-SPI2)", "jarvis-mcp", "desktop_act", 1232.0, 240.0, "click #4", true);
        let (html_p, perf_p) = rec.flush_artifacts().expect("flush_artifacts");
        let html = fs::read_to_string(&html_p).expect("read html");
        assert!(html.contains("<svg") && html.contains("brain_vlm") && html.contains("brain-http"));
        let perf: Value = serde_json::from_str(&fs::read_to_string(&perf_p).unwrap()).unwrap();
        assert_eq!(perf["traceEvents"].as_array().unwrap().len(), 3);
        let _ = fs::remove_dir_all(&tmp);
    }
}
