//! Silent virtual audio sink + realistic synthetic voice injector for background live-voice evals.
//!
//! Creates an isolated PulseAudio/PipeWire `module-null-sink` so synthesized speech flows through
//! the EXACT live `parecord -> HighPass120Hz -> 1s acoustic calibration -> VAD -> noise gate ->
//! STT -> duplex` pipeline without ever playing a single sample through the user's speakers.
//!
//! Supports:
//! - Realistic human speech profiles (`clean`, `natural`, `stutter`, `noisy_room`) with fillers,
//!   word repetitions, self-corrections, mid-sentence VAD-stressing pauses, mic EQ, room reverb,
//!   tempo drift, and transient keyboard/desk-click spikes (<100ms onset-rejection tests).
//! - Pluggable TTS backends: OpenAI-compatible neural TTS (`--tts-url` / `JARVIS_TTS_URL`, e.g.
//!   Kokoro-FastAPI, Chatterbox, OpenAI TTS), local `piper` CLI, or zero-dep `ffmpeg` `flite`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Controls how human-like / adversarial the synthesized speech is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechProfile {
    /// Clean single-shot TTS with no fillers or mid-sentence pauses (baseline A/B).
    Clean,
    /// Natural cadence: mild leading filler, realistic 420ms thinking pause, mic EQ + subtle room echo.
    Natural,
    /// Human disfluencies: fillers ("um"), word stutter/repetition, and a 920ms mid-sentence pause
    /// designed to trigger VAD splitting & stress-test `is_incomplete_fragment` / continuation merging.
    Stutter,
    /// Natural disfluencies + room reverb + transient <90ms desk/keyboard click impulses + gain dip.
    NoisyRoom,
}

impl SpeechProfile {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "clean" => Self::Clean,
            "stutter" | "disfluent" => Self::Stutter,
            "noisy" | "noisy_room" | "noisy-room" => Self::NoisyRoom,
            _ => Self::Natural,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Natural => "natural",
            Self::Stutter => "stutter",
            Self::NoisyRoom => "noisy_room",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechSegment {
    Text(String),
    PauseMs(u64),
}

#[derive(Debug, Clone)]
pub struct SynthesizedUtterance {
    pub wav_path: PathBuf,
    pub duration: Duration,
    pub spoken_script: String,
    pub backend_used: String,
    pub profile: SpeechProfile,
    pub pause_count: usize,
}

/// Deterministically transforms a clean task string into realistic human speech segments
/// (with fillers, stutters, and real mid-sentence silence gaps) according to `profile`.
pub fn build_disfluent_segments(text: &str, profile: SpeechProfile) -> Vec<SpeechSegment> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    match profile {
        SpeechProfile::Clean => vec![SpeechSegment::Text(text.trim().to_string())],
        SpeechProfile::Natural => {
            if words.len() <= 3 {
                return vec![SpeechSegment::Text(format!("uh {}", words.join(" ")))];
            }
            let split_idx = words.len() / 2;
            let first = format!("uh {}", words[..split_idx].join(" "));
            let second = words[split_idx..].join(" ");
            vec![
                SpeechSegment::Text(first),
                SpeechSegment::PauseMs(420),
                SpeechSegment::Text(second),
            ]
        }
        SpeechProfile::Stutter => {
            if words.len() <= 2 {
                // Short command stutter: "um, scroll... scroll down"
                return vec![
                    SpeechSegment::Text(format!("um {}", words[0])),
                    SpeechSegment::PauseMs(260),
                    SpeechSegment::Text(words.join(" ")),
                ];
            }
            // Prefer splitting right after a preposition/conjunction ("for", "to", "and") if present,
            // because that's the exact real-world spot humans pause and trigger `is_incomplete_fragment`!
            let split_idx = words
                .iter()
                .enumerate()
                .skip(1)
                .take(words.len().saturating_sub(2))
                .find(|(_, w)| {
                    matches!(
                        w.trim_matches(|c: char| !c.is_alphanumeric())
                            .to_ascii_lowercase()
                            .as_str(),
                        "for" | "to" | "on" | "about" | "and" | "the"
                    )
                })
                .map(|(i, _)| i + 1)
                .unwrap_or(words.len() / 2);

            let first_part = format!("um {}", words[..split_idx].join(" "));
            let stutter_word = words[split_idx];
            let rest = words[split_idx..].join(" ");
            vec![
                SpeechSegment::Text(first_part),
                // 920ms pause crosses the default 760..800ms VAD silence threshold on purpose!
                SpeechSegment::PauseMs(920),
                SpeechSegment::Text(format!("uh {stutter_word}")),
                SpeechSegment::PauseMs(220),
                SpeechSegment::Text(rest),
            ]
        }
        SpeechProfile::NoisyRoom => {
            if words.len() <= 3 {
                return vec![SpeechSegment::Text(format!("okay {}", words.join(" ")))];
            }
            let split_idx = words.len() / 2;
            vec![
                SpeechSegment::Text(format!("okay uh {}", words[..split_idx].join(" "))),
                SpeechSegment::PauseMs(550),
                SpeechSegment::Text(words[split_idx..].join(" ")),
            ]
        }
    }
}

/// Flattens `SpeechSegment`s into the spoken text string (used for WER grading and logging).
pub fn segments_to_script(segments: &[SpeechSegment]) -> String {
    segments
        .iter()
        .filter_map(|s| match s {
            SpeechSegment::Text(t) => Some(t.as_str()),
            SpeechSegment::PauseMs(_) => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A leased, 100% silent PulseAudio/PipeWire virtual sink.
/// Automatically unloads its `module-null-sink` on `Drop`.
pub struct SilentAudioBus {
    pub sink_name: String,
    module_id: Option<String>,
}

impl SilentAudioBus {
    /// Creates a new silent null-sink (`jarvis_silent_eval_<pid>_<ts>`).
    pub fn create() -> Result<Self, String> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let sink_name = format!("jarvis_silent_eval_{}_{}", std::process::id(), ts % 100_000);
        let out = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                &format!("sink_name={sink_name}"),
                &format!("sink_properties=device.description=JarvisSilentEval_{sink_name}"),
            ])
            .output()
            .map_err(|e| format!("failed to run pactl (is PulseAudio/PipeWire running?): {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "pactl load-module module-null-sink failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let module_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if module_id.is_empty() {
            return Err("pactl returned empty module id".into());
        }
        Ok(Self {
            sink_name,
            module_id: Some(module_id),
        })
    }

    /// PulseAudio/PipeWire monitor source name to pass to `jarvis-live duplex --audio-device`.
    pub fn monitor_source(&self) -> String {
        format!("{}.monitor", self.sink_name)
    }

    /// Plays a WAV file into the silent virtual sink (inaudible to the user).
    pub fn play_wav_blocking(&self, wav_path: &Path) -> Result<(), String> {
        let status = Command::new("paplay")
            .args([&format!("--device={}", self.sink_name)])
            .arg(wav_path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .status()
            .map_err(|e| format!("failed to run paplay: {e}"))?;
        if !status.success() {
            return Err(format!("paplay exited with {status}"));
        }
        Ok(())
    }

    /// Plays continuous low-level ambient room noise into the silent sink for `duration_secs`.
    /// When `with_click_spikes` is true, also injects periodic short (<80ms) transient spikes
    /// to test that VAD's 120ms onset gate rejects keyboard clicks / desk thumps.
    pub fn spawn_ambient_floor(
        &self,
        duration_secs: f64,
        amplitude: f64,
        with_click_spikes: bool,
    ) -> Option<std::process::Child> {
        let wav = PathBuf::from(format!("/tmp/{}_ambient.wav", self.sink_name));
        let filter = if with_click_spikes {
            // Mix pink room floor + brief 45ms low-mid transient clicks every 2.5s
            format!(
                "anoisesrc=color=pink:sample_rate=16000:amplitude={amplitude:.4}:d={duration_secs:.1}[bg];\
                 aevalsrc='if(lt(mod(t,2.5),0.045),0.12*sin(2*PI*380*t)*exp(-40*mod(t,2.5)),0)':s=16000:d={duration_secs:.1}[clk];\
                 [bg][clk]amix=inputs=2:normalize=0"
            )
        } else {
            format!("anoisesrc=color=pink:sample_rate=16000:amplitude={amplitude:.4}:d={duration_secs:.1}")
        };
        let ok = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &filter,
                "-ac",
                "1",
                "-acodec",
                "pcm_s16le",
            ])
            .arg(&wav)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return None;
        }
        Command::new("paplay")
            .args([&format!("--device={}", self.sink_name)])
            .arg(&wav)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    }
}

impl Drop for SilentAudioBus {
    fn drop(&mut self) {
        if let Some(id) = self.module_id.take() {
            let _ = Command::new("pactl")
                .args(["unload-module", &id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_file(format!("/tmp/{}_ambient.wav", self.sink_name));
    }
}

/// Sanitizes text for `ffmpeg`'s `flite` filtergraph argument.
fn sanitize_flite_text(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            ':' | '\'' | '"' | '\\' | ';' | '[' | ']' | ',' => ' ',
            _ if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '?' | '!' | '-') => c,
            _ => ' ',
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Synthesizes a single text segment into a 16 kHz mono s16le WAV file using:
/// 1. OpenAI-compatible neural TTS (`tts_url`, e.g., Kokoro-FastAPI / Chatterbox / OpenAI TTS)
/// 2. Built-in `ffmpeg` `flite` fallback (zero external dependencies)
fn synthesize_segment_wav(
    text: &str,
    out_wav: &Path,
    voice: &str,
    tts_url: &str,
) -> Result<String, String> {
    let url = tts_url.trim();
    if !url.is_empty() {
        let raw_tmp = out_wav.with_extension("tts_raw.wav");
        let payload = serde_json::json!({
            "model": std::env::var("JARVIS_TTS_MODEL").unwrap_or_else(|_| "kokoro".into()),
            "input": text,
            "voice": if voice.trim().is_empty() { "af_heart" } else { voice.trim() },
            "response_format": "wav"
        });
        let ok_http = Command::new("curl")
            .args([
                "-sS",
                "--fail",
                "--max-time",
                "12",
                "-X",
                "POST",
                "-H",
                "Content-Type: application/json",
                "-d",
                &payload.to_string(),
                "-o",
            ])
            .arg(&raw_tmp)
            .arg(url)
            .status()
            .is_ok_and(|s| s.success() && raw_tmp.exists());
        if ok_http {
            let norm = Command::new("ffmpeg")
                .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
                .arg(&raw_tmp)
                .args(["-ar", "16000", "-ac", "1", "-acodec", "pcm_s16le"])
                .arg(out_wav)
                .status()
                .is_ok_and(|s| s.success());
            let _ = fs::remove_file(&raw_tmp);
            if norm {
                return Ok(format!("neural-http({url})"));
            }
        }
        let _ = fs::remove_file(&raw_tmp);
    }

    // Fallback: built-in ffmpeg flite TTS
    let clean = sanitize_flite_text(text);
    if clean.is_empty() {
        return Err("cannot synthesize empty speech text".into());
    }
    let v = match voice.trim() {
        "slt" | "rms" | "awb" | "kal16" | "kal" => voice.trim(),
        _ => "slt",
    };
    let flite_src = format!("flite=text={clean}:voice={v}");
    let out = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &flite_src,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-acodec",
            "pcm_s16le",
        ])
        .arg(out_wav)
        .output()
        .map_err(|e| format!("failed to run ffmpeg for flite TTS: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffmpeg flite synthesis failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(format!("ffmpeg-flite({v})"))
}

/// Synthesizes realistic (or clean) spoken English into a 16 kHz mono s16le WAV file,
/// applying real mid-sentence pauses, human disfluencies, and profile-appropriate mic/room EQ.
pub fn synthesize_realistic_speech_wav(
    text: &str,
    out_wav: &Path,
    voice: &str,
    profile: SpeechProfile,
    tts_url: &str,
    lead_silence_secs: f64,
    trail_silence_secs: f64,
) -> Result<SynthesizedUtterance, String> {
    if let Some(parent) = out_wav.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let segments = build_disfluent_segments(text, profile);
    if segments.is_empty() {
        return Err("cannot synthesize empty speech text".into());
    }

    let tmp_dir = out_wav
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join(format!(".tts_segs_{}", std::process::id()));
    let _ = fs::create_dir_all(&tmp_dir);

    let mut seg_files: Vec<PathBuf> = Vec::new();
    let mut backend_used = String::new();
    let mut pause_count = 0usize;

    // Helper to create a silence WAV of exact duration
    let make_silence = |idx: usize, secs: f64| -> Result<PathBuf, String> {
        let p = tmp_dir.join(format!("seg_{idx:03}_sil.wav"));
        let ok = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("anullsrc=r=16000:cl=mono:d={secs:.3}"),
                "-ar",
                "16000",
                "-ac",
                "1",
                "-acodec",
                "pcm_s16le",
            ])
            .arg(&p)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return Err("failed to synthesize silence segment".into());
        }
        Ok(p)
    };

    let mut idx = 0usize;
    if lead_silence_secs > 0.0 {
        seg_files.push(make_silence(idx, lead_silence_secs)?);
        idx += 1;
    }

    for seg in &segments {
        match seg {
            SpeechSegment::Text(t) => {
                let p = tmp_dir.join(format!("seg_{idx:03}_txt.wav"));
                backend_used = synthesize_segment_wav(t, &p, voice, tts_url)?;
                seg_files.push(p);
                idx += 1;
            }
            SpeechSegment::PauseMs(ms) => {
                pause_count += 1;
                seg_files.push(make_silence(idx, (*ms as f64) / 1000.0)?);
                idx += 1;
            }
        }
    }

    if trail_silence_secs > 0.0 {
        seg_files.push(make_silence(idx, trail_silence_secs)?);
    }

    // Concatenate all segments + apply realistic acoustic coloration for non-Clean profiles
    let concat_list = tmp_dir.join("concat.txt");
    let mut list_body = String::new();
    for f in &seg_files {
        if let Ok(abs) = fs::canonicalize(f) {
            list_body.push_str(&format!("file '{}'\n", abs.display()));
        }
    }
    fs::write(&concat_list, list_body)
        .map_err(|e| format!("failed to write concat list: {e}"))?;

    let post_filter = match profile {
        SpeechProfile::Clean => "volume=1.6".to_string(),
        SpeechProfile::Natural => {
            "atempo=1.04,highpass=f=160,lowpass=f=7000,aecho=0.8:0.85:26:0.15,volume=1.55".to_string()
        }
        SpeechProfile::Stutter => {
            "atempo=0.96,highpass=f=180,lowpass=f=6600,aecho=0.8:0.85:30:0.16,volume=1.5".to_string()
        }
        SpeechProfile::NoisyRoom => {
            "atempo=1.02,highpass=f=200,lowpass=f=6000,aecho=0.75:0.82:42:0.25,volume=1.25".to_string()
        }
    };

    let out = Command::new("ffmpeg")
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
            "-af",
            &post_filter,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-acodec",
            "pcm_s16le",
        ])
        .arg(out_wav)
        .output()
        .map_err(|e| format!("failed to stitch realistic speech wav: {e}"))?;

    let _ = fs::remove_dir_all(&tmp_dir);

    if !out.status.success() {
        return Err(format!(
            "ffmpeg stitch failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let bytes = fs::metadata(out_wav).map(|m| m.len()).unwrap_or(44);
    let pcm_bytes = bytes.saturating_sub(44);
    let ms = (pcm_bytes * 1000) / 32_000;
    Ok(SynthesizedUtterance {
        wav_path: out_wav.to_path_buf(),
        duration: Duration::from_millis(ms),
        spoken_script: segments_to_script(&segments),
        backend_used,
        profile,
        pause_count,
    })
}

fn normalize_words(s: &str) -> Vec<String> {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c.is_whitespace() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(String::from)
        .collect()
}

/// Computes standard Word Error Rate (Levenshtein distance / reference word count).
/// Returns `0.0` for an exact normalized match and `1.0` if hypothesis is empty.
pub fn word_error_rate(reference: &str, hypothesis: &str) -> f64 {
    let r = normalize_words(reference);
    let h = normalize_words(hypothesis);
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    let m = r.len();
    let n = h.len();
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate().take(m + 1) {
        row[0] = i;
    }
    for j in 0..=n {
        dp[0][j] = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(r[i - 1] != h[j - 1]);
            dp[i][j] = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
        }
    }
    (dp[m][n] as f64) / (m as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_wer_and_sanitizes_flite_text() {
        assert!(
            (word_error_rate("Open Wikipedia and search Rust", "open wikipedia and search rust.") - 0.0)
                .abs()
                < 1e-6
        );
        assert!((word_error_rate("scroll down", "scroll up") - 0.5).abs() < 1e-6);
        assert!((word_error_rate("open brave", "") - 1.0).abs() < 1e-6);
        assert_eq!(
            sanitize_flite_text("Open https://docs.rs, then: 'scroll'"),
            "Open https docs.rs then scroll"
        );
    }

    #[test]
    fn builds_disfluent_stutter_segments_with_vad_pause() {
        let segs = build_disfluent_segments(
            "Open Wikipedia and search for Rust programming",
            SpeechProfile::Stutter,
        );
        assert!(segs.iter().any(|s| matches!(s, SpeechSegment::PauseMs(ms) if *ms >= 800)));
        let script = segments_to_script(&segs);
        assert!(script.contains("um "));
        assert!(script.contains("uh "));
        assert!(script.contains("Wikipedia"));
    }
}
