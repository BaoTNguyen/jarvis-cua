//! Local specialist model hooks for `jarvis-mcp`:
//! - A point-grounding model for `ClickTarget` (`click "label"`): `--grounder-url` (local endpoint,
//!   or a cloud API with `--grounder-key-env NAME`) or `--grounder-command` (seat / any CLI)
//! - A GLiNER-style entity server (`--gliner-url` / `JARVIS_GLINER_URL`) for PII redaction

use base64::Engine as _;
use jarvis_core::slot;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct LocalModelConfig {
    pub grounder_url: String,
    pub grounder_model: String,
    /// Name of the env var holding the grounder's API key (never the key itself, which would show in `ps`).
    pub grounder_key_env: String,
    pub gliner_url: Option<String>,
    pub omniparser_url: Option<String>,
}

impl Default for LocalModelConfig {
    fn default() -> Self {
        Self {
            grounder_url: std::env::var("JARVIS_GROUNDER_URL").unwrap_or_default(),
            grounder_model: std::env::var("JARVIS_GROUNDER_MODEL").unwrap_or_default(),
            grounder_key_env: std::env::var("JARVIS_GROUNDER_KEY_ENV").unwrap_or_default(),
            gliner_url: std::env::var("JARVIS_GLINER_URL")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            omniparser_url: std::env::var("JARVIS_OMNIPARSER_URL")
                .ok()
                .filter(|s| !s.trim().is_empty()),
        }
    }
}

fn post_json(url: &str, body: &Value, timeout_secs: u64) -> Result<Value, String> {
    slot::post_json(url, body.to_string().as_bytes(), None, timeout_secs)
}

/// Resolves a semantic UI target description (e.g. `"Download ZIP"`) into frame
/// `(x, y)` coordinates using the configured grounding VLM.
pub fn ground_target(
    cfg: &LocalModelConfig,
    description: &str,
    jpeg: &[u8],
    frame_dims: [u32; 2],
) -> Result<(i64, i64), String> {
    let key = std::env::var(cfg.grounder_key_env.trim()).ok().filter(|k| !k.trim().is_empty());
    slot::ground_point(&cfg.grounder_url, &cfg.grounder_model, key.as_deref(), description, jpeg, frame_dims)?
        .ok_or_else(|| format!("grounder could not find \"{description}\" on screen"))
}

/// Computes the normalized top-chrome band height from the active monitor's real pixel height
/// (from X11 RandR `mapping.region[3]`), so OS top bars & browser tab strips (~72 px) are capped
/// consistently across 720p, 1080p, 1440p, and 4K displays without dropping webpage navbars.
pub fn top_chrome_band_frac(display_height_px: f64) -> f64 {
    if display_height_px <= 0.0 {
        return 0.06;
    }
    (72.0 / display_height_px).clamp(0.025, 0.12)
}

/// Queries a local OmniParser V2 HTTP detector (`--omniparser-url` / `JARVIS_OMNIPARSER_URL`)
/// for visual UI bounding boxes when OS accessibility (AT-SPI2) has few/no elements (e.g. Electron/canvas).
/// Returns normalized `[nx1, ny1, nx2, ny2]` in `0.0..=1.0` plus label.
pub fn query_omniparser(
    cfg: &LocalModelConfig,
    jpeg: &[u8],
    display_height_px: f64,
) -> Vec<([f64; 4], String)> {
    let Some(ref url) = cfg.omniparser_url else {
        return Vec::new();
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let req = json!({ "image_b64": b64 });
    let Ok(resp) = post_json(url, &req, 5) else {
        return Vec::new();
    };
    let list = resp["elements"]
        .as_array()
        .or_else(|| resp.as_array());
    let Some(items) = list else {
        return Vec::new();
    };
    let mut top_chrome: Vec<([f64; 4], String, f64)> = Vec::new();
    let mut workspace: Vec<([f64; 4], String, f64)> = Vec::new();
    for item in items.iter().take(160) {
        let Some(arr) = item["bbox"].as_array() else {
            continue;
        };
        if arr.len() != 4 {
            continue;
        }
        let (Some(mut x1), Some(mut y1), Some(mut x2), Some(mut y2)) = (
            arr[0].as_f64(),
            arr[1].as_f64(),
            arr[2].as_f64(),
            arr[3].as_f64(),
        ) else {
            continue;
        };
        // Support both 0..1 and 0..1000 normalized outputs transparently
        if x2 > 1.5 || y2 > 1.5 {
            x1 /= 1000.0;
            y1 /= 1000.0;
            x2 /= 1000.0;
            y2 /= 1000.0;
        }
        x1 = x1.clamp(0.0, 1.0);
        y1 = y1.clamp(0.0, 1.0);
        x2 = x2.clamp(0.0, 1.0);
        y2 = y2.clamp(0.0, 1.0);
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        let lbl = item["label"]
            .as_str()
            .or_else(|| item["content"].as_str())
            .unwrap_or("icon")
            .trim()
            .chars()
            .take(24)
            .collect::<String>();
        let conf = item["conf"].as_f64().unwrap_or_else(|| {
            lbl.strip_prefix("icon(")
                .and_then(|s| s.strip_suffix(')'))
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.5)
        });
        let cy = (y1 + y2) * 0.5;
        let chrome_band = top_chrome_band_frac(display_height_px);
        if cy < chrome_band {
            top_chrome.push(([x1, y1, x2, y2], lbl, conf));
        } else {
            workspace.push(([x1, y1, x2, y2], lbl, conf));
        }
    }
    // Reserve up to 8 highest-confidence boxes for top OS/browser chrome (y < ~72px) so 25 open
    // browser tabs can never starve the main workspace/webpage (up to 50 boxes).
    top_chrome.sort_by(|a, b| b.2.total_cmp(&a.2));
    top_chrome.truncate(8);
    workspace.sort_by(|a, b| b.2.total_cmp(&a.2));
    workspace.truncate(50);
    let mut combined: Vec<([f64; 4], String)> = top_chrome
        .into_iter()
        .chain(workspace)
        .map(|(b, l, _)| (b, l))
        .collect();
    combined.sort_by(|a, b| {
        let ay = (a.0[1] * 50.0).round();
        let by = (b.0[1] * 50.0).round();
        ay.total_cmp(&by).then_with(|| a.0[0].total_cmp(&b.0[0]))
    });
    combined
}

/// Redacts sensitive PII/secret entities via a GLiNER-based model if `gliner_url` is configured.
/// Fails open (returns original text) if GLiNER is not configured or unreachable.
pub fn redact_pii_with_gliner(cfg: &LocalModelConfig, text: &str) -> String {
    let Some(ref url) = cfg.gliner_url else {
        return text.to_string();
    };
    // ponytail: redaction runs on every tool result, so only a dedicated entity server is used;
    // an LLM System 1 (chat url or command) would add seconds per action.
    if text.trim().is_empty() || !slot::is_url(url) || url.trim_end_matches('/').ends_with("/chat/completions") {
        return text.to_string();
    }
    let req = json!({
        "text": text,
        "labels": ["password", "api_key", "secret", "token", "ssn", "credit_card"],
        "threshold": 0.55
    });
    let Ok(resp) = post_json(url, &req, 3) else {
        return text.to_string();
    };
    let entities = resp["entities"]
        .as_array()
        .or_else(|| resp.as_array());
    let Some(list) = entities else {
        return text.to_string();
    };
    let mut out = text.to_string();
    for ent in list {
        if let Some(span) = ent["text"].as_str().filter(|s| s.len() >= 4) {
            let label = ent["label"].as_str().unwrap_or("PII");
            out = out.replace(span, &format!("[REDACTED:{label}]"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_grounder_url_and_noops_without_gliner() {
        assert!(ground_target(&LocalModelConfig { grounder_url: String::new(), ..Default::default() }, "x", b"", [10, 10]).is_err());
        let cfg = LocalModelConfig {
            gliner_url: None,
            ..Default::default()
        };
        assert_eq!(redact_pii_with_gliner(&cfg, "hello world"), "hello world");
        assert!((top_chrome_band_frac(1080.0) - 72.0 / 1080.0).abs() < 1e-6);
        assert!((top_chrome_band_frac(1440.0) - 0.05).abs() < 1e-6);
        assert!(top_chrome_band_frac(2160.0) < top_chrome_band_frac(1440.0));
        assert!(top_chrome_band_frac(1440.0) < top_chrome_band_frac(1080.0));
    }
}
