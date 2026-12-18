//! Generalizable, customizable global interrupt hotkey parser & watcher.
//!
//! Resolves any user-chosen combination of keys (e.g. `"Escape"`, `"F12"`,
//! `"Super+Escape"`, `"Ctrl+Shift+Space"`, `"Ctrl+J+K"`, `"Ctrl+Alt"`) dynamically
//! against the user's live keyboard layout with zero hardcoded keycodes.
//! The combo fires when every listed key is held at once.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub raw: String,
    pub need_ctrl: bool,
    pub need_alt: bool,
    pub need_shift: bool,
    pub need_super: bool,
    /// Non-modifier keys (normalized), all of which must be held. May be empty for modifier-only combos.
    pub keys: Vec<String>,
}

/// Normalize any user-supplied or browser `KeyboardEvent` hotkey spec into a canonical `ParsedHotkey`.
pub fn parse_hotkey(spec: &str) -> Option<ParsedHotkey> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut need_ctrl = false;
    let mut need_alt = false;
    let mut need_shift = false;
    let mut need_super = false;
    let mut keys: Vec<String> = Vec::new();

    for raw_tok in trimmed.split('+') {
        let tok = raw_tok.trim();
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => need_ctrl = true,
            "alt" | "option" | "opt" => need_alt = true,
            "shift" => need_shift = true,
            "super" | "meta" | "cmd" | "command" | "win" | "windows" => need_super = true,
            _ => {
                let k = normalize_key_name(tok);
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
    }

    if keys.is_empty() && !(need_ctrl || need_alt || need_shift || need_super) {
        return None;
    }

    let mut display_parts: Vec<&str> = Vec::new();
    if need_ctrl {
        display_parts.push("Ctrl");
    }
    if need_alt {
        display_parts.push("Alt");
    }
    if need_shift {
        display_parts.push("Shift");
    }
    if need_super {
        display_parts.push("Super");
    }
    let pretty: Vec<String> = keys.iter().map(|k| prettify_key_name(k)).collect();
    let raw = display_parts
        .into_iter()
        .map(str::to_string)
        .chain(pretty)
        .collect::<Vec<_>>()
        .join("+");

    Some(ParsedHotkey {
        raw,
        need_ctrl,
        need_alt,
        need_shift,
        need_super,
        keys,
    })
}

fn normalize_key_name(tok: &str) -> String {
    if tok == " " {
        return "space".into();
    }
    match tok.to_ascii_lowercase().as_str() {
        "esc" | "escape" => "escape".into(),
        "space" | "spacebar" => "space".into(),
        "enter" | "return" => "return".into(),
        "tab" => "tab".into(),
        "backspace" | "bksp" => "backspace".into(),
        "del" | "delete" => "delete".into(),
        "ins" | "insert" => "insert".into(),
        "home" => "home".into(),
        "end" => "end".into(),
        "pageup" | "pgup" | "prior" => "pageup".into(),
        "pagedown" | "pgdn" | "next" => "pagedown".into(),
        "pause" | "break" => "pause".into(),
        "scrolllock" | "scroll_lock" => "scrolllock".into(),
        "printscreen" | "prtsc" | "print" => "print".into(),
        "arrowleft" | "left" => "left".into(),
        "arrowright" | "right" => "right".into(),
        "arrowup" | "up" => "up".into(),
        "arrowdown" | "down" => "down".into(),
        "capslock" | "caps_lock" => "capslock".into(),
        // "+" itself can't survive splitting on '+', so it stays a word.
        "plus" => "plus".into(),
        "minus" => "-".into(),
        "equals" | "equal" => "=".into(),
        "comma" => ",".into(),
        "period" => ".".into(),
        "semicolon" => ";".into(),
        "colon" => ":".into(),
        "slash" => "/".into(),
        "backslash" => "\\".into(),
        "pipe" => "|".into(),
        "questionmark" => "?".into(),
        "exclamationmark" => "!".into(),
        "openbracket" => "[".into(),
        "closebracket" => "]".into(),
        "opencurlybracket" => "{".into(),
        "closecurlybracket" => "}".into(),
        "backtick" => "`".into(),
        "quote" => "'".into(),
        other => other.to_string(),
    }
}

fn prettify_key_name(norm: &str) -> String {
    match norm {
        "escape" => "Escape".into(),
        "space" => "Space".into(),
        "return" => "Enter".into(),
        "tab" => "Tab".into(),
        "backspace" => "Backspace".into(),
        "delete" => "Delete".into(),
        "insert" => "Insert".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "pause" => "Pause".into(),
        "scrolllock" => "ScrollLock".into(),
        "print" => "PrintScreen".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "capslock" => "CapsLock".into(),
        "plus" => "Plus".into(),
        s if s.starts_with('f') && s[1..].parse::<u8>().is_ok() => s.to_ascii_uppercase(),
        s if s.len() == 1 => s.to_ascii_uppercase(),
        other => other.to_string(),
    }
}

/// Convert a normalized key name to its standard X11 keysym.
pub fn key_name_to_x11_keysym(norm: &str) -> Option<u32> {
    if let Some(num_str) = norm.strip_prefix('f')
        && let Ok(n) = num_str.parse::<u32>()
        && (1..=24).contains(&n)
    {
        return Some(0xffbd + n); // F1 = 0xffbe .. F12 = 0xffc9
    }
    match norm {
        "escape" => Some(0xff1b),
        "space" => Some(0x0020),
        "return" => Some(0xff0d),
        "tab" => Some(0xff09),
        "backspace" => Some(0xff08),
        "delete" => Some(0xffff),
        "insert" => Some(0xff63),
        "home" => Some(0xff50),
        "end" => Some(0xff57),
        "pageup" => Some(0xff55),
        "pagedown" => Some(0xff56),
        "pause" => Some(0xff13),
        "scrolllock" => Some(0xff14),
        "print" => Some(0xff61),
        "left" => Some(0xff51),
        "up" => Some(0xff52),
        "right" => Some(0xff53),
        "down" => Some(0xff54),
        "capslock" => Some(0xffe5),
        "plus" => Some(0x2b),
        s if s.chars().count() == 1 => {
            let ch = s.chars().next()?;
            if ch.is_ascii() && (0x20..=0x7e).contains(&(ch as u32)) {
                Some(ch.to_ascii_lowercase() as u32)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Spawn a non-intrusive global hotkey watcher that fires `on_trigger(hotkey_label)`
/// whenever the user presses their configured interrupt shortcut (supports live hotkey updates).
#[cfg(target_os = "linux")]
pub fn spawn_hotkey_watcher<F>(
    hotkey_spec: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    on_trigger: F,
) where
    F: Fn(String) + Send + 'static,
{
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;

    std::thread::Builder::new()
        .name("jarvis-hotkey-guard".into())
        .spawn(move || {
            let Ok((conn, _screen_num)) = x11rb::connect(None) else {
                return;
            };
            let min_kc = conn.setup().min_keycode;
            let max_kc = conn.setup().max_keycode;
            let count = max_kc.saturating_sub(min_kc).saturating_add(1);
            let Ok(km_cookie) = conn.get_keyboard_mapping(min_kc, count) else {
                return;
            };
            let Ok(km) = km_cookie.reply() else {
                return;
            };
            let per = km.keysyms_per_keycode as usize;
            if per == 0 {
                return;
            }

            let find_keycodes = |targets: &[u32]| -> Vec<u8> {
                let mut out = Vec::new();
                for (idx, chunk) in km.keysyms.chunks(per).enumerate() {
                    let kc = min_kc.saturating_add(idx as u8);
                    if chunk.iter().any(|ks| targets.contains(ks)) {
                        out.push(kc);
                    }
                }
                out
            };

            let ctrl_kcs = find_keycodes(&[0xffe3, 0xffe4]); // Control_L / Control_R
            let alt_kcs = find_keycodes(&[0xffe9, 0xffea]); // Alt_L / Alt_R
            let shift_kcs = find_keycodes(&[0xffe1, 0xffe2]); // Shift_L / Shift_R
            let super_kcs = find_keycodes(&[0xffeb, 0xffec]); // Super_L / Super_R

            let is_any_down = |keys: &[u8; 32], kcs: &[u8]| -> bool {
                kcs.iter().any(|&kc| {
                    let byte = (kc as usize) / 8;
                    let bit = (kc as usize) % 8;
                    byte < 32 && (keys[byte] & (1 << bit)) != 0
                })
            };

            let mut cached_spec = String::new();
            let mut cached_parsed: Option<ParsedHotkey> = None;
            // One keycode list per required key; None if some key can't be resolved on this layout.
            let mut cached_keycodes: Option<Vec<Vec<u8>>> = None;
            let mut was_down = false;
            let mut cooldown_until = Instant::now();

            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(30));

                let cur_spec = hotkey_spec
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if cur_spec != cached_spec {
                    cached_spec = cur_spec;
                    cached_parsed = parse_hotkey(&cached_spec);
                    cached_keycodes = cached_parsed.as_ref().and_then(|p| {
                        p.keys
                            .iter()
                            .map(|k| {
                                key_name_to_x11_keysym(k)
                                    .map(|ks| find_keycodes(&[ks]))
                                    .filter(|kcs| !kcs.is_empty())
                            })
                            .collect()
                    });
                    was_down = false;
                }

                let Some(ref parsed) = cached_parsed else {
                    continue;
                };
                let Some(ref key_kcs) = cached_keycodes else {
                    continue;
                };

                let Ok(cookie) = conn.query_keymap() else {
                    continue;
                };
                let Ok(reply) = cookie.reply() else {
                    continue;
                };
                let keys = &reply.keys;

                let key_down = key_kcs.iter().all(|kcs| is_any_down(keys, kcs));
                let ctrl_ok = !parsed.need_ctrl || is_any_down(keys, &ctrl_kcs);
                let alt_ok = !parsed.need_alt || is_any_down(keys, &alt_kcs);
                let shift_ok = !parsed.need_shift || is_any_down(keys, &shift_kcs);
                let super_ok = !parsed.need_super || is_any_down(keys, &super_kcs);
                let combo_down = key_down && ctrl_ok && alt_ok && shift_ok && super_ok;

                if combo_down && !was_down && Instant::now() >= cooldown_until {
                    cooldown_until = Instant::now() + Duration::from_millis(400);
                    on_trigger(parsed.raw.clone());
                }
                was_down = combo_down;
            }
        })
        .ok();
}

#[cfg(not(target_os = "linux"))]
pub fn spawn_hotkey_watcher<F>(
    _hotkey_spec: Arc<Mutex<String>>,
    _stop: Arc<AtomicBool>,
    _on_trigger: F,
) where
    F: Fn(String) + Send + 'static,
{
    // Global hotkey listener hooks for macOS/Windows will plug in here alongside platform backends.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_keys_and_modifier_combos() {
        let esc = parse_hotkey("Escape").unwrap();
        assert_eq!(esc.raw, "Escape");
        assert!(!esc.need_ctrl && !esc.need_alt && !esc.need_shift && !esc.need_super);
        assert_eq!(key_name_to_x11_keysym(&esc.keys[0]), Some(0xff1b));

        let combo = parse_hotkey("ctrl + shift + space").unwrap();
        assert_eq!(combo.raw, "Ctrl+Shift+Space");
        assert!(combo.need_ctrl && combo.need_shift && !combo.need_alt);
        assert_eq!(key_name_to_x11_keysym(&combo.keys[0]), Some(0x0020));

        let f12 = parse_hotkey("F12").unwrap();
        assert_eq!(f12.raw, "F12");
        assert_eq!(key_name_to_x11_keysym(&f12.keys[0]), Some(0xffc9));

        let super_x = parse_hotkey("Meta+x").unwrap();
        assert_eq!(super_x.raw, "Super+X");
        assert!(super_x.need_super);
        assert_eq!(key_name_to_x11_keysym(&super_x.keys[0]), Some(b'x' as u32));
    }

    #[test]
    fn parses_multi_key_and_modifier_only_combos() {
        let jk = parse_hotkey("Ctrl+J+K+j").unwrap();
        assert_eq!(jk.raw, "Ctrl+J+K");
        assert_eq!(jk.keys, vec!["j", "k"]);

        let mods = parse_hotkey("shift+ctrl").unwrap();
        assert_eq!(mods.raw, "Ctrl+Shift");
        assert!(mods.keys.is_empty());

        // egui Key::name() spellings must resolve to real keysyms.
        let p = parse_hotkey("Alt+Minus+Plus+1").unwrap();
        assert_eq!(p.raw, "Alt+-+Plus+1");
        assert!(p.keys.iter().all(|k| key_name_to_x11_keysym(k).is_some()));

        assert!(parse_hotkey("").is_none());
        assert!(parse_hotkey(" + ").is_none());
    }

    /// Opt-in, needs an X display. Driver: hold Ctrl+J (must NOT fire) around t=1s, then Ctrl+J+K at t>=3s.
    ///   DISPLAY=:77 cargo test -p jarvis-live watcher_fires -- --ignored
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an X display and a key driver (xdotool)"]
    fn watcher_fires_only_when_whole_combo_is_held() {
        let spec = Arc::new(Mutex::new("Ctrl+J+K".to_string()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let t0 = Instant::now();
        spawn_hotkey_watcher(spec, stop.clone(), move |label| {
            let _ = tx.send((label, t0.elapsed()));
        });
        let (label, at) = rx.recv_timeout(Duration::from_secs(20)).expect("combo never fired");
        stop.store(true, Ordering::Relaxed);
        assert_eq!(label, "Ctrl+J+K");
        assert!(at >= Duration::from_millis(2800), "fired at {at:?}: partial Ctrl+J triggered it");
    }
}
