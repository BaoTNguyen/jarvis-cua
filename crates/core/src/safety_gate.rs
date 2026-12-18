//! Layered safety gate: hard deny rules, always-confirm delete combos, and risk classification.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::commands::Command;

static DENY_SHELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(rm\s+-[a-z]*r[a-z]*f|rm\s+-[a-z]*f[a-z]*r|\bsudo\b|\bmkfs\b|\bdd\s+if=|:\(\)\s*\{|curl[^|]*\|\s*(ba|z)?sh|wget[^|]*\|\s*(ba|z)?sh|\bdiskutil\s+erase|csrutil\s+disable|format-volume|diskpart)",
    )
    .unwrap()
});

static DENY_OPEN_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(javascript:|vbscript:|data:text/html|file:///dev/|file:///proc/)").unwrap()
});

static CONFIRM_CARD_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d[ -]?){13,19}\b").unwrap());

static RE_IFS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{IFS\}|\$IFS").unwrap());
static RE_BACKSLASH_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\([A-Za-z0-9])").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictKind {
    Allow,
    Confirm,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub kind: VerdictKind,
    pub reason: String,
}

impl Verdict {
    pub fn allow(reason: impl Into<String>) -> Self {
        Self { kind: VerdictKind::Allow, reason: reason.into() }
    }
    pub fn confirm(reason: impl Into<String>) -> Self {
        Self { kind: VerdictKind::Confirm, reason: reason.into() }
    }
    pub fn deny(reason: impl Into<String>) -> Self {
        Self { kind: VerdictKind::Deny, reason: reason.into() }
    }
}

pub fn normalize_for_deny(text: &str) -> String {
    let s = RE_IFS.replace_all(text, " ");
    RE_BACKSLASH_WORD.replace_all(&s, "$1").into_owned()
}

pub fn evaluate(cmd: &Command) -> Verdict {
    match cmd {
        Command::Type { text } | Command::TypeElement { text, .. } | Command::TypeRef { text, .. } => {
            let norm = normalize_for_deny(text);
            if DENY_SHELL.is_match(&norm) {
                return Verdict::deny("blocked dangerous shell command pattern");
            }
            if CONFIRM_CARD_NUMBER.is_match(text) {
                return Verdict::confirm("looks like a payment card number");
            }
            if text.contains('\n') || text.contains('\r') {
                return Verdict::confirm("multi-line text submits Return mid-input");
            }
            Verdict::allow("ordinary text input")
        }
        Command::Press { keys } => {
            let set: HashSet<String> = keys.iter().map(|k| k.to_ascii_lowercase()).collect();
            let has = |k: &str| set.contains(k);
            let is_delete_combo = (has("shift") && (has("delete") || has("forwarddelete")))
                || (has("cmd") && has("delete"));
            if is_delete_combo {
                return Verdict::confirm("destructive delete shortcut");
            }
            let is_close_or_power = (has("alt") && has("f4"))
                || (has("ctrl") && (has("w") || has("q")))
                || (has("ctrl") && has("alt") && (has("delete") || has("del")));
            if is_close_or_power {
                return Verdict::confirm("window-close or session shortcut");
            }
            Verdict::allow("key combo")
        }
        Command::Hold { .. } => Verdict::confirm("persistent key hold"),
        Command::Open { target } => {
            let t = target.trim();
            if DENY_OPEN_SCHEME.is_match(t) {
                return Verdict::deny("blocked dangerous URI scheme or device path");
            }
            if t.starts_with("http://") || t.starts_with("https://") {
                return Verdict::allow("web URL open");
            }
            Verdict::allow("local app/target open")
        }
        Command::Say { .. }
        | Command::Done { .. }
        | Command::NoInput { .. }
        | Command::Wait { .. }
        | Command::Move { .. }
        | Command::Scroll { .. }
        | Command::FocusElement { .. } => Verdict::allow("non-destructive"),
        _ => Verdict::allow("standard pointer/element action"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_obfuscated_sudo_and_rm_rf() {
        let v1 = evaluate(&Command::Type { text: r"s\udo rm -rf /".into() });
        assert_eq!(v1.kind, VerdictKind::Deny);

        let v2 = evaluate(&Command::Type { text: "hello\nworld".into() });
        assert_eq!(v2.kind, VerdictKind::Confirm);

        let v3 = evaluate(&Command::Press { keys: vec!["shift".into(), "delete".into()] });
        assert_eq!(v3.kind, VerdictKind::Confirm);

        let v4 = evaluate(&Command::Press { keys: vec!["Alt".into(), "F4".into()] });
        assert_eq!(v4.kind, VerdictKind::Confirm);

        let v5 = evaluate(&Command::Open { target: "javascript:alert(1)".into() });
        assert_eq!(v5.kind, VerdictKind::Deny);

        let v6 = evaluate(&Command::Type { text: "4111111111111111".into() });
        assert_eq!(v6.kind, VerdictKind::Confirm);
    }
}
