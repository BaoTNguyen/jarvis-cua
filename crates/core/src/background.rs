//! Cross-platform background computer-use abstractions, inspired by `lean-computer-use`
//! (`desk`, `desk-read`, `desk-clean`, `desk-reap`).

use serde::{Deserialize, Serialize};

use crate::privacy::AxNode;

/// Capability tier used to execute a background session without hijacking
/// the user's physical mouse, keyboard, or foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTier {
    /// OS accessibility APIs + direct window messaging (AT-SPI2 / AXUIElement / UIAutomation).
    NativeAccessibility,
    /// Isolated virtual display or off-screen desktop (Xvfb/Xephyr, CGVirtualDisplay, CreateDesktopW).
    VirtualDisplay,
    /// Dedicated browser profile controlled via CDP / WebDriver BiDi.
    BrowserBridge,
}

/// Identifies a bound background process/window with PID-reuse protection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTarget {
    pub app_id: String,
    pub pid: u32,
    pub start_time: String,
    pub window_id: Option<u64>,
    pub launched_by_run: bool,
}

/// Lease record for a process spawned by Jarvis (virtual display, helper daemon).
/// Never used for user-owned browsers or desktop apps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessLease {
    pub id: String,
    pub kind: LeaseKind,
    pub pid: u32,
    pub start_time: String,
    pub cmdline: String,
    pub uid: u32,
    pub display: Option<String>,
    pub session_id: String,
    pub created_unix_s: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseKind {
    VirtualDisplay,
    Driver,
    Helper,
}

/// Summary returned by `LeaseManager::reap`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReapReport {
    pub dry_run: bool,
    pub inspected: usize,
    pub ended: Vec<String>,
    pub skipped_mismatch: usize,
    pub still_alive: usize,
}

/// Filtered accessibility/text read inspired by `desk-read`:
/// keeps only lines matching a case-insensitive substring, caps output at `max_lines`,
/// and always redacts secure/password nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFilter {
    pub substring: String,
    pub max_lines: usize,
}

impl Default for ReadFilter {
    fn default() -> Self {
        Self {
            substring: String::new(),
            max_lines: 40,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilteredRead {
    pub total_matches: usize,
    pub shown: usize,
    pub lines: Vec<String>,
}

/// Filters and redacts an accessibility tree according to `ReadFilter`.
/// Password/secure nodes are always pruned and never emitted.
pub fn filter_elements(roots: &[AxNode], filter: &ReadFilter) -> FilteredRead {
    let needle = filter.substring.to_ascii_lowercase();
    let mut matches = Vec::new();
    collect_filtered(roots, &needle, &mut matches);
    let total_matches = matches.len();
    let shown = total_matches.min(filter.max_lines);
    matches.truncate(shown);
    FilteredRead {
        total_matches,
        shown,
        lines: matches,
    }
}

fn collect_filtered(nodes: &[AxNode], needle: &str, out: &mut Vec<String>) {
    for node in nodes {
        let role_low = node.role.to_ascii_lowercase();
        if node.secure
            || role_low.contains("password")
            || role_low.contains("securetext")
        {
            // Prune entire secure subtree.
            continue;
        }
        let text = node
            .title
            .as_deref()
            .or(node.label.as_deref())
            .or(node.value.as_deref())
            .or(node.placeholder.as_deref())
            .unwrap_or("");
        let line = if text.is_empty() {
            format!("[{}]", node.role)
        } else {
            format!("[{}] {}", node.role, text)
        };
        if needle.is_empty() || line.to_ascii_lowercase().contains(needle) {
            out.push(line);
        }
        collect_filtered(&node.children, needle, out);
    }
}

/// Returns true if a binary name looks like a user browser that must NEVER be leased/reaped.
pub fn is_protected_browser_exe(exe_name: &str) -> bool {
    let low = exe_name.to_ascii_lowercase();
    let stem = low.strip_suffix(".exe").unwrap_or(&low);
    matches!(
        stem,
        "firefox"
            | "firefox-bin"
            | "chrome"
            | "google-chrome"
            | "chromium"
            | "chromium-browser"
            | "brave"
            | "brave-browser"
            | "msedge"
            | "microsoft-edge"
            | "safari"
            | "arc"
            | "vivaldi"
            | "opera"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_read_redacts_secure_subtrees_and_caps_lines() {
        let tree = vec![
            AxNode {
                role: "AXStaticText".into(),
                title: Some("Download model.gguf".into()),
                ..Default::default()
            },
            AxNode {
                role: "AXSecureTextField".into(),
                title: Some("super-secret-token".into()),
                secure: true,
                children: vec![AxNode {
                    role: "AXStaticText".into(),
                    title: Some("Download hidden-secret".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            AxNode {
                role: "AXButton".into(),
                title: Some("Download".into()),
                ..Default::default()
            },
        ];

        let res = filter_elements(
            &tree,
            &ReadFilter {
                substring: "download".into(),
                max_lines: 1,
            },
        );
        assert_eq!(res.total_matches, 2);
        assert_eq!(res.shown, 1);
        assert_eq!(res.lines, vec!["[AXStaticText] Download model.gguf"]);
    }

    #[test]
    fn browser_executables_are_never_leasable() {
        assert!(is_protected_browser_exe("firefox"));
        assert!(is_protected_browser_exe("Google-Chrome"));
        assert!(is_protected_browser_exe("msedge.exe"));
        assert!(!is_protected_browser_exe("Xvfb"));
        assert!(!is_protected_browser_exe("Xephyr"));
    }
}

/// True if X display `:n` is free. A lock whose server is gone (killed with SIGKILL, crashed)
/// is cleared, or each such run would burn a display number for good.
pub fn x_display_is_free(n: u32) -> bool {
    let lock = format!("/tmp/.X{n}-lock");
    let sock = format!("/tmp/.X11-unix/X{n}");
    let (lock_exists, sock_exists) = (std::path::Path::new(&lock).exists(), std::path::Path::new(&sock).exists());
    if !lock_exists && !sock_exists {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let pid = std::fs::read_to_string(&lock).unwrap_or_default();
        let pid = pid.trim();
        if !pid.is_empty() && std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return false;
        }
        // X servers always write a lock, so a dead pid or a socket without a lock is stale.
        let _ = std::fs::remove_file(&lock);
        let _ = std::fs::remove_file(&sock);
        true
    }
    #[cfg(not(target_os = "linux"))]
    false
}

/// Stops an X server we started: SIGTERM first so it removes its own lock and socket,
/// then SIGKILL if it hasn't exited after 2 s.
pub fn stop_x_server(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill").arg(child.id().to_string()).status();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, target_os = "linux"))]
mod x_display_tests {
    #[test]
    fn stale_lock_is_cleared_and_live_lock_kept() {
        let n = 197; // outside every range Jarvis uses
        let lock = format!("/tmp/.X{n}-lock");
        std::fs::write(&lock, "999999999\n").unwrap(); // no such pid
        assert!(super::x_display_is_free(n));
        assert!(!std::path::Path::new(&lock).exists());
        std::fs::write(&lock, format!("{}\n", std::process::id())).unwrap(); // alive
        assert!(!super::x_display_is_free(n));
        let _ = std::fs::remove_file(&lock);
    }
}
