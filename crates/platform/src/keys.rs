//! Portable key-name parsing shared by every OS input backend.
//!
//! The agent speaks one vocabulary (`ctrl`, `enter`, `f5`, `a` ...). Each backend maps the
//! resulting [`Key`] onto its native codes (X11 keysyms, Windows VKs, macOS keycodes).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Space,
    Left,
    Up,
    Right,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Ctrl,
    Shift,
    Alt,
    /// Windows key / Command key / Super key.
    Super,
    F(u8),
    Char(char),
}

impl Key {
    pub fn is_modifier(self) -> bool {
        matches!(self, Key::Ctrl | Key::Shift | Key::Alt | Key::Super)
    }
}

/// Parses an agent-facing key name (case-insensitive). Single characters map to [`Key::Char`].
pub fn parse_key(name: &str) -> Option<Key> {
    let low = name.to_lowercase();
    Some(match low.as_str() {
        "enter" | "return" => Key::Enter,
        "tab" => Key::Tab,
        "escape" | "esc" => Key::Escape,
        "backspace" => Key::Backspace,
        "delete" | "forwarddelete" | "del" => Key::Delete,
        "space" => Key::Space,
        "left" => Key::Left,
        "up" => Key::Up,
        "right" => Key::Right,
        "down" => Key::Down,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "ctrl" | "control" => Key::Ctrl,
        "shift" => Key::Shift,
        "alt" | "option" => Key::Alt,
        "cmd" | "command" | "super" | "meta" | "win" | "windows" => Key::Super,
        s if s.len() >= 2 && s.starts_with('f') && s[1..].chars().all(|c| c.is_ascii_digit()) => {
            let n: u8 = s[1..].parse().ok()?;
            if (1..=24).contains(&n) {
                Key::F(n)
            } else {
                return None;
            }
        }
        s if s.chars().count() == 1 => Key::Char(s.chars().next()?),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_named_keys_case_insensitively() {
        assert_eq!(parse_key("Enter"), Some(Key::Enter));
        assert_eq!(parse_key("RETURN"), Some(Key::Enter));
        assert_eq!(parse_key("Esc"), Some(Key::Escape));
        assert_eq!(parse_key("PageDown"), Some(Key::PageDown));
    }

    #[test]
    fn modifiers_have_cross_platform_aliases() {
        for n in ["cmd", "super", "meta", "win", "Command"] {
            assert_eq!(parse_key(n), Some(Key::Super), "{n}");
        }
        assert_eq!(parse_key("option"), Some(Key::Alt));
        assert_eq!(parse_key("control"), Some(Key::Ctrl));
        assert!(Key::Ctrl.is_modifier() && !Key::Enter.is_modifier());
    }

    #[test]
    fn function_keys_and_chars() {
        assert_eq!(parse_key("f5"), Some(Key::F(5)));
        assert_eq!(parse_key("F12"), Some(Key::F(12)));
        assert_eq!(parse_key("f0"), None);
        assert_eq!(parse_key("f25"), None);
        assert_eq!(parse_key("t"), Some(Key::Char('t')));
        assert_eq!(parse_key("T"), Some(Key::Char('t')));
        assert_eq!(parse_key("é"), Some(Key::Char('é')));
    }

    #[test]
    fn rejects_unknown_names() {
        assert_eq!(parse_key("bogus"), None);
        assert_eq!(parse_key(""), None);
        assert_eq!(parse_key("fx"), None);
    }
}
