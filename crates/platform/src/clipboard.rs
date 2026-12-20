//! Cross-platform clipboard. Linux keeps the battle-tested `xclip` path (clipboard ownership on
//! X11 needs a long-lived owner, which `xclip` provides); Windows and macOS use `arboard`.

#[cfg(target_os = "linux")]
pub fn read_text() -> Result<String, String> {
    let out = std::process::Command::new("xclip")
        .args(["-o", "-selection", "clipboard"])
        .output()
        .map_err(|e| format!("xclip read failed (install xclip): {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "linux")]
pub fn write_text(text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut child = std::process::Command::new("xclip")
        .args(["-i", "-selection", "clipboard"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("xclip write spawn failed (install xclip): {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let _ = child.wait();
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn read_text() -> Result<String, String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("clipboard unavailable: {e}"))?;
    // An empty or non-text clipboard is not an error for the agent; it reads as "".
    Ok(cb.get_text().unwrap_or_default())
}

#[cfg(not(target_os = "linux"))]
pub fn write_text(text: &str) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("clipboard unavailable: {e}"))?;
    cb.set_text(text.to_string()).map_err(|e| format!("clipboard write failed: {e}"))
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    #[test]
    fn clipboard_round_trips_unicode() {
        // Clipboard is process-global user state: only run when explicitly allowed.
        if std::env::var("JARVIS_LIVE_CLIPBOARD").as_deref() != Ok("1") {
            return;
        }
        let saved = super::read_text().unwrap_or_default();
        let probe = "jarvis-clip-test ✓ ünï\nline2";
        super::write_text(probe).unwrap();
        assert_eq!(super::read_text().unwrap(), probe);
        super::write_text(&saved).unwrap();
    }
}
