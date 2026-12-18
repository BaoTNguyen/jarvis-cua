//! Fast JPEG frame fingerprinting & `~/Downloads` activity watcher.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Fast sampled JPEG fingerprint for repaint detection and structural diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameFingerprint {
    len: usize,
    sample: Vec<u8>,
}

impl FrameFingerprint {
    pub fn from_jpeg(jpeg: &[u8]) -> Self {
        Self {
            len: jpeg.len(),
            sample: jpeg.iter().step_by(257).copied().collect(),
        }
    }

    /// Fine-grained change detection.
    pub fn differs_from(&self, other: &Self) -> bool {
        self.len.abs_diff(other.len) > 512 || self.sample != other.sample
    }

    /// Structural screen change detection (>6% sampled delta or >4% JPEG size shift).
    pub fn differs_structurally(&self, other: &Self) -> bool {
        let max_len = self.len.max(other.len).max(1) as f64;
        if (self.len.abs_diff(other.len) as f64 / max_len) > 0.04 {
            return true;
        }
        let n = self.sample.len().min(other.sample.len());
        if n == 0 {
            return self.len != other.len;
        }
        let changed = self
            .sample
            .iter()
            .zip(other.sample.iter())
            .filter(|(a, b)| a.abs_diff(**b) > 8)
            .count();
        (changed as f64 / n as f64) > 0.06
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadsDelta {
    pub active: Vec<String>,
    pub completed: Vec<String>,
}

impl DownloadsDelta {
    pub fn has_activity(&self) -> bool {
        !self.active.is_empty() || !self.completed.is_empty()
    }
}

/// Watches `~/Downloads` (or a custom directory) so MCP callers know
/// deterministically when a download is actively progressing vs. completed.
pub struct DownloadsWatcher {
    dir: PathBuf,
    baseline: HashMap<String, (u64, Option<SystemTime>)>,
    last_seen: HashMap<String, u64>,
}

impl DownloadsWatcher {
    pub fn default_downloads() -> Option<Self> {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()?;
        let dir = PathBuf::from(home).join("Downloads");
        dir.is_dir().then(|| Self::new(dir))
    }

    pub fn new(dir: PathBuf) -> Self {
        let baseline = scan_dir(&dir);
        let last_seen = baseline.iter().map(|(k, (sz, _))| (k.clone(), *sz)).collect();
        Self {
            dir,
            baseline,
            last_seen,
        }
    }

    pub fn poll(&mut self) -> DownloadsDelta {
        let current = scan_dir(&self.dir);
        let mut delta = DownloadsDelta::default();

        for (name, (size, mtime)) in &current {
            let is_new_or_changed = match self.baseline.get(name) {
                None => true,
                Some((base_sz, base_mt)) => base_sz != size || base_mt != mtime,
            };
            if !is_new_or_changed {
                continue;
            }
            let prev_sz = self.last_seen.get(name).copied().unwrap_or(0);
            let growing = *size > prev_sz && prev_sz > 0;
            let low = name.to_ascii_lowercase();
            let is_partial = low.ends_with(".part")
                || low.ends_with(".crdownload")
                || low.ends_with(".tmp")
                || low.ends_with(".download");

            let label = format!("{name} ({})", human_bytes(*size));
            if is_partial || growing {
                delta.active.push(label);
            } else if *size > 0 {
                let part_twin = format!("{name}.part");
                if current.contains_key(&part_twin) {
                    delta.active.push(format!("{name} (writing...)"));
                } else {
                    delta.completed.push(label);
                }
            }
        }

        self.last_seen = current.into_iter().map(|(k, (sz, _))| (k, sz)).collect();
        delta.active.sort();
        delta.completed.sort();
        delta
    }
}

fn scan_dir(dir: &Path) -> HashMap<String, (u64, Option<SystemTime>)> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            map.insert(name.to_string(), (meta.len(), meta.modified().ok()));
        }
    }
    map
}

fn human_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.0} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_fingerprint_detects_change_and_structural_jitter() {
        let a = FrameFingerprint::from_jpeg(&vec![10u8; 100_000]);
        let b = FrameFingerprint::from_jpeg(&vec![10u8; 100_000]);
        let c = FrameFingerprint::from_jpeg(&vec![99u8; 100_000]);
        assert!(!a.differs_from(&b));
        assert!(a.differs_from(&c));
        assert!(a.differs_structurally(&c));
        let mut jitter = vec![10u8; 100_000];
        jitter[0] = 99;
        assert!(!a.differs_structurally(&FrameFingerprint::from_jpeg(&jitter)));
    }

    #[test]
    fn downloads_watcher_tracks_active_part_and_completed_files() {
        let tmp = std::env::temp_dir().join(format!("jarvis_core_dl_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let part_path = tmp.join("reav-main.zip.part");
        let final_path = tmp.join("reav-main.zip");
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&final_path);

        let mut watcher = DownloadsWatcher::new(tmp.clone());
        assert!(!watcher.poll().has_activity());

        fs::write(&part_path, vec![1u8; 4096]).unwrap();
        assert_eq!(watcher.poll().active.len(), 1);

        fs::remove_file(&part_path).unwrap();
        fs::write(&final_path, vec![1u8; 1024 * 1024]).unwrap();
        let d2 = watcher.poll();
        assert!(d2.active.is_empty());
        assert_eq!(d2.completed.len(), 1);

        let _ = fs::remove_file(&final_path);
        let _ = fs::remove_dir(&tmp);
    }
}
