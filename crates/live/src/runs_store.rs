//! Local run & episode archive (`runs/`) shared by the Control Panel UI (`History` tab),
//! `duplex.rs` lazy episode splitting, and the `jarvis-live runs` CLI for agents.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::eval::slugify;
use crate::flamegraph::{SpanRecorder, render_visual_proof};

/// Lazy episode recorder for live `jarvis-live duplex` sessions.
///
/// - Creates **zero** directories while the app is idle in the background.
/// - Starts a fresh `0 ms`-anchored episode only when real user engagement begins.
/// - Marks the directory with `.in_progress` while live so the `History` tab only shows
///   finalized episodes (committed after task completion + idle grace, explicit interrupt, or shutdown).
pub struct LiveEpisode {
    pub dir: PathBuf,
    pub session_id: String,
    pub title_task: String,
    pub started_at: Instant,
    pub started_unix: u64,
    pub span_rec: SpanRecorder,
    pub turns: usize,
    pub transcripts: Vec<String>,
    pub grace_since: Option<Instant>,
}

impl LiveEpisode {
    pub fn start(session_id: &str, task: &str, save_frames: bool) -> Self {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dir = PathBuf::from("runs").join(format!("{ts}_ep_{}", slugify(task)));
        let _ = fs::create_dir_all(&dir);
        if save_frames {
            let _ = fs::create_dir_all(dir.join("frames"));
        }
        let _ = fs::write(dir.join(".in_progress"), format!("{ts}\n"));
        let span_rec = SpanRecorder::new(task.to_string(), dir.clone());
        Self {
            dir,
            session_id: session_id.to_string(),
            title_task: task.to_string(),
            started_at: Instant::now(),
            started_unix: ts,
            span_rec,
            turns: 0,
            transcripts: Vec::new(),
            grace_since: None,
        }
    }

    pub fn trace_path(&self) -> PathBuf {
        self.dir.join("attempt_1.jsonl")
    }

    pub fn voice_log_path(&self) -> PathBuf {
        self.dir.join("voice_events.jsonl")
    }

    pub fn frames_dir(&self) -> PathBuf {
        self.dir.join("frames")
    }

    /// Finalizes the episode: flushes flamegraphs + visual proof, writes `episode_summary.json`,
    /// and removes `.in_progress` so it immediately appears in the `History` tab.
    pub fn finalize(self, status: &str) {
        let wall_ms = (self.started_at.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
        let _ = self.span_rec.flush_artifacts();
        let (video_path, contact_sheet_path) = render_visual_proof(&self.dir);
        let summary = json!({
            "finalized": true,
            "status": status,
            "modality": "live_voice_episode",
            "session_id": self.session_id,
            "started_unix": self.started_unix,
            "task": self.title_task,
            "turns": self.turns,
            "wall_ms": wall_ms,
            "transcripts": self.transcripts,
            "task_replay_mp4": video_path.map(|p| p.display().to_string()),
            "contact_sheet_png": contact_sheet_path.map(|p| p.display().to_string()),
        });
        let _ = fs::write(
            self.dir.join("episode_summary.json"),
            serde_json::to_string_pretty(&summary).unwrap_or_default(),
        );
        let _ = fs::remove_file(self.dir.join(".in_progress"));
        eprintln!(
            "[duplex/history] saved episode ({status}, {:.1}s, {} turns) -> {}",
            wall_ms / 1000.0,
            self.turns,
            self.dir.display()
        );
    }
}

/// Validates that a URL/CLI run ID or filename contains no path traversal.
pub fn is_safe_segment(s: &str) -> bool {
    !s.is_empty()
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains("..")
        && !s.starts_with('.')
}

fn parse_ts_from_id(id: &str) -> u64 {
    id.split('_')
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0)
}

fn extract_top_bottlenecks(dir: &Path) -> Vec<Value> {
    let Ok(raw) = fs::read_to_string(dir.join("spans.jsonl")) else {
        return Vec::new();
    };
    let mut spans: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    spans.sort_by(|a, b| {
        let da = a["duration_ms"].as_f64().unwrap_or(0.0);
        let db = b["duration_ms"].as_f64().unwrap_or(0.0);
        db.partial_cmp(&da).unwrap_or(std::cmp::Ordering::Equal)
    });
    spans
        .into_iter()
        .take(5)
        .map(|s| {
            json!({
                "lane": s["lane"],
                "process": s["process"],
                "name": s["name"],
                "duration_ms": s["duration_ms"],
                "ok": s["ok"],
            })
        })
        .collect()
}

fn summarize_run_dir(dir: &Path, include_details: bool) -> Option<Value> {
    let id = dir.file_name()?.to_str()?.to_string();
    // Skip active live episodes that haven't been committed yet!
    if dir.join(".in_progress").exists() {
        return None;
    }

    let ep_sum: Option<Value> = fs::read_to_string(dir.join("episode_summary.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let diag: Option<Value> = fs::read_to_string(dir.join("diagnosis.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let eval_sum: Option<Value> = fs::read_to_string(dir.join("attempt_1_summary.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    let has_fg_html = dir.join("flamegraph.html").exists();
    let has_fg_png = dir.join("flamegraph.png").exists();
    let has_fg_svg = dir.join("flamegraph.svg").exists();
    let has_perfetto = dir.join("trace_perfetto.json").exists();
    let has_contact = dir.join("contact_sheet.png").exists();
    let has_video = dir.join("task_replay.mp4").exists();
    let has_trace = dir.join("attempt_1.jsonl").exists();
    let has_spans = dir.join("spans.jsonl").exists();

    // Skip completely empty run directories (e.g. old idle duplex sessions with 0 turns & 0 spans)
    if ep_sum.is_none() && diag.is_none() && eval_sum.is_none() && !has_fg_html && !has_trace && !has_spans {
        return None;
    }

    let ts = ep_sum
        .as_ref()
        .and_then(|v| v["started_unix"].as_u64())
        .unwrap_or_else(|| parse_ts_from_id(&id));

    let mut turns_vec: Vec<Value> = Vec::new();
    if let Ok(raw) = fs::read_to_string(dir.join("attempt_1.jsonl")) {
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                turns_vec.push(v);
            }
        }
    }

    let mut transcripts: Vec<String> = Vec::new();
    if let Some(arr) = diag
        .as_ref()
        .and_then(|d| d["voice"]["transcripts"].as_array())
        .or_else(|| ep_sum.as_ref().and_then(|e| e["transcripts"].as_array()))
    {
        for t in arr {
            if let Some(s) = t.as_str() {
                transcripts.push(s.to_string());
            }
        }
    } else if let Ok(raw) = fs::read_to_string(dir.join("voice_events.jsonl")) {
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(v) = serde_json::from_str::<Value>(line)
                && v["event"].as_str() == Some("transcript")
                && let Some(t) = v["text"].as_str()
            {
                transcripts.push(t.to_string());
            }
        }
    }

    let task = diag
        .as_ref()
        .and_then(|d| d["task"].as_str().map(str::to_string))
        .or_else(|| ep_sum.as_ref().and_then(|e| e["task"].as_str().map(str::to_string)))
        .or_else(|| eval_sum.as_ref().and_then(|e| e["task"].as_str().map(str::to_string)))
        .or_else(|| {
            turns_vec
                .iter()
                .find_map(|t| t["task"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
        })
        .or_else(|| transcripts.first().cloned())
        .unwrap_or_else(|| {
            if id.contains("suite") {
                "Eval Suite".into()
            } else {
                id.clone()
            }
        });

    let modality = diag
        .as_ref()
        .and_then(|d| d["modality"].as_str().map(str::to_string))
        .or_else(|| ep_sum.as_ref().and_then(|e| e["modality"].as_str().map(str::to_string)))
        .unwrap_or_else(|| {
            if id.contains("suite") {
                "eval_suite".into()
            } else if id.contains("harness") {
                "harness".into()
            } else if id.contains("duplex") {
                "live_duplex".into()
            } else {
                "eval".into()
            }
        });

    let status = if let Some(ref d) = diag {
        if d["passed"].as_bool().unwrap_or(false) {
            "passed".to_string()
        } else {
            "failed".to_string()
        }
    } else if let Some(ref e) = ep_sum {
        e["status"].as_str().unwrap_or("completed").to_string()
    } else if let Some(ref ev) = eval_sum {
        if ev["verified"].as_bool().unwrap_or(false) {
            "passed".to_string()
        } else {
            "failed".to_string()
        }
    } else {
        "saved".to_string()
    };

    let turns = diag
        .as_ref()
        .and_then(|d| d["execution"]["turns"].as_u64())
        .or_else(|| ep_sum.as_ref().and_then(|e| e["turns"].as_u64()))
        .or_else(|| eval_sum.as_ref().and_then(|e| e["turns"].as_u64()))
        .unwrap_or(turns_vec.len() as u64);

    let wall_ms = diag
        .as_ref()
        .and_then(|d| d["wall_ms"].as_f64())
        .or_else(|| ep_sum.as_ref().and_then(|e| e["wall_ms"].as_f64()))
        .unwrap_or_else(|| {
            fs::read_to_string(dir.join("spans.jsonl"))
                .ok()
                .map(|raw| {
                    raw.lines()
                        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                        .map(|s| s["start_ms"].as_f64().unwrap_or(0.0) + s["duration_ms"].as_f64().unwrap_or(0.0))
                        .fold(0.0f64, f64::max)
                })
                .unwrap_or(0.0)
        });

    let session_id = ep_sum
        .as_ref()
        .and_then(|e| e["session_id"].as_str().map(str::to_string));

    let failures = diag
        .as_ref()
        .and_then(|d| d["failures"].as_array().cloned())
        .unwrap_or_default();

    let mut obj = json!({
        "id": id,
        "ts": ts,
        "session_id": session_id,
        "task": task,
        "modality": modality,
        "status": status,
        "turns": turns,
        "wall_ms": (wall_ms * 10.0).round() / 10.0,
        "transcripts": transcripts,
        "failure_count": failures.len(),
        "artifacts": {
            "flamegraph_html": has_fg_html.then(|| format!("/runs/{id}/flamegraph.html")),
            "flamegraph_png": has_fg_png.then(|| format!("/runs/{id}/flamegraph.png")),
            "flamegraph_svg": has_fg_svg.then(|| format!("/runs/{id}/flamegraph.svg")),
            "trace_perfetto": has_perfetto.then(|| format!("/runs/{id}/trace_perfetto.json")),
            "contact_sheet_png": has_contact.then(|| format!("/runs/{id}/contact_sheet.png")),
            "task_replay_mp4": has_video.then(|| format!("/runs/{id}/task_replay.mp4")),
        }
    });

    if include_details {
        let bottlenecks = diag
            .as_ref()
            .and_then(|d| d["top_bottlenecks"].as_array().cloned())
            .unwrap_or_else(|| extract_top_bottlenecks(dir));
        let compact_turns: Vec<Value> = turns_vec
            .into_iter()
            .map(|t| {
                let act_preview: String = t["act_result"]
                    .as_str()
                    .unwrap_or("")
                    .lines()
                    .filter(|l| !l.starts_with("SOM_ELEMENTS:") && !l.starts_with("(Note:"))
                    .take(4)
                    .collect::<Vec<_>>()
                    .join(" | ");
                json!({
                    "turn": t["turn"],
                    "tool": t["tool"],
                    "observation": t["observation"],
                    "commands": t["commands"],
                    "inference_ms": t["inference_ms"],
                    "done": t["done"],
                    "act_summary": act_preview,
                })
            })
            .collect();
        obj["failures"] = json!(failures);
        obj["top_bottlenecks"] = json!(bottlenecks);
        obj["turn_log"] = json!(compact_turns);
        if let Some(d) = diag {
            obj["voice"] = d["voice"].clone();
        }
    }

    Some(obj)
}

/// Lists finalized runs in `runs_root` (newest first, up to `limit`).
pub fn list_runs(runs_root: &Path, limit: usize) -> Vec<Value> {
    let Ok(rd) = fs::read_dir(runs_root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    // Sort newest first by directory modification time (handles both unix-ts and YYYYMMDD legacy prefixes)
    dirs.sort_by(|a, b| {
        let ma = fs::metadata(a).and_then(|m| m.modified()).ok();
        let mb = fs::metadata(b).and_then(|m| m.modified()).ok();
        mb.cmp(&ma).then_with(|| b.file_name().cmp(&a.file_name()))
    });

    let mut out = Vec::new();
    for d in dirs {
        if out.len() >= limit {
            break;
        }
        if let Some(item) = summarize_run_dir(&d, false) {
            out.push(item);
        }
    }
    out
}

/// Returns detailed JSON for a single finalized run ID.
pub fn inspect_run(runs_root: &Path, id: &str) -> Option<Value> {
    if !is_safe_segment(id) {
        return None;
    }
    let dir = runs_root.join(id);
    if !dir.is_dir() {
        return None;
    }
    summarize_run_dir(&dir, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_in_progress_live_episodes_and_lists_finalized_ones() {
        let tmp = std::env::temp_dir().join(format!("jarvis-runs-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("1700000001_ep_live-in-progress")).unwrap();
        fs::write(tmp.join("1700000001_ep_live-in-progress/.in_progress"), "1").unwrap();
        fs::write(
            tmp.join("1700000001_ep_live-in-progress/attempt_1.jsonl"),
            "{\"turn\":1,\"task\":\"live\"}\n",
        )
        .unwrap();

        let fin = tmp.join("1700000002_ep_done-task");
        fs::create_dir_all(&fin).unwrap();
        fs::write(
            fin.join("episode_summary.json"),
            serde_json::to_string(&json!({
                "finalized": true,
                "status": "completed",
                "modality": "live_voice_episode",
                "session_id": "sess-1",
                "started_unix": 1700000002,
                "task": "Open Wikipedia",
                "turns": 2,
                "wall_ms": 3420.5,
                "transcripts": ["Open Wikipedia"]
            }))
            .unwrap(),
        )
        .unwrap();

        let items = list_runs(&tmp, 20);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "1700000002_ep_done-task");
        assert_eq!(items[0]["task"], "Open Wikipedia");
        assert!(inspect_run(&tmp, "1700000001_ep_live-in-progress").is_none());
        assert!(inspect_run(&tmp, "../etc").is_none());
        let _ = fs::remove_dir_all(&tmp);
    }
}
