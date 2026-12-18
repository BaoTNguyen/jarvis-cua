//! Snapshot-scoped element refs (`@s<id>:e<N>`), web-wrapper flattening,
//! evidence tri-state, and fail-closed strict ref re-identification,
//! inspired by `vercel-labs/agent-desktop`.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Three-way evidence model: never collapse "read failed" (`Unknown`) into "not present" (`Absent`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence<T> {
    Known(T),
    Absent,
    Unknown,
}

impl<T> Evidence<T> {
    pub fn as_known(&self) -> Option<&T> {
        match self {
            Evidence::Known(v) => Some(v),
            _ => None,
        }
    }
}

/// Four-way classification of failed native accessibility reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadOutcome {
    /// Final answer that the property/target does not exist; never retry.
    SettledAbsence,
    /// Transient transport/timeout fault; safe to retry within deadline.
    RetryableFailure,
    /// Element disappeared mid-walk or between snapshot and action (`STALE_REF`).
    UnavailableElement,
    /// Unrecoverable permission denial or unclassified error.
    TerminalFailure,
}

/// Platform-neutral accessibility node produced by Linux AT-SPI2, macOS AX, or Windows UIA.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct A11yNode {
    /// Canonical lowercase role (`button`, `link`, `textbox`, `menuitem`, `statictext`, `panel`, ...).
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub description: Option<String>,
    /// Developer-assigned ID (`accessible-id` / DOM `id` / `AXIdentifier` / `AutomationId`).
    pub native_id: Option<String>,
    /// Platform-native address for direct fast-path lookup (e.g. D-Bus `bus_name|object_path`).
    pub address: Option<String>,
    /// Available semantic actions (`click`, `press`, `activate`, `toggle`, `set_value`, ...).
    pub actions: Vec<String>,
    /// Optional screen-space bounding box `[x, y, width, height]` for coordinate fallback.
    pub bounds: Option<[f64; 4]>,
    pub secure: bool,
    pub enabled: bool,
    pub children: Vec<A11yNode>,
}

impl A11yNode {
    pub fn is_secure_or_password(&self) -> bool {
        let r = self.role.to_ascii_lowercase();
        self.secure || r.contains("password") || r.contains("securetext")
    }

    /// True if this node is a primary interactive control (not merely focusable/scrollable).
    pub fn is_actionable(&self) -> bool {
        if self.is_secure_or_password() {
            return false;
        }
        let r = self.role.to_ascii_lowercase();
        let interactive_role = matches!(
            r.as_str(),
            "button"
                | "push button"
                | "toggle button"
                | "link"
                | "textbox"
                | "entry"
                | "text"
                | "checkbox"
                | "check box"
                | "radio"
                | "radio button"
                | "menuitem"
                | "menu item"
                | "tab"
                | "page tab"
                | "combobox"
                | "combo box"
                | "switch"
                | "slider"
                | "treeitem"
                | "tree item"
                | "listitem"
                | "list item"
        );
        let has_primary_action = self.actions.iter().any(|a| {
            let al = a.to_ascii_lowercase();
            matches!(
                al.as_str(),
                "click" | "press" | "activate" | "jump" | "open" | "toggle" | "select" | "invoke"
            )
        });
        interactive_role || has_primary_action
    }

    /// Transparent web/UI container wrapper that carries no semantic identity of its own.
    pub fn is_transparent_wrapper(&self) -> bool {
        if self.is_secure_or_password() || self.is_actionable() {
            return false;
        }
        let has_identity = !self.name.trim().is_empty()
            || self.value.as_deref().is_some_and(|v| !v.trim().is_empty())
            || self.native_id.as_deref().is_some_and(|v| !v.trim().is_empty());
        if has_identity {
            return false;
        }
        let r = self.role.to_ascii_lowercase();
        matches!(
            r.as_str(),
            "panel"
                | "section"
                | "filler"
                | "group"
                | "grouping"
                | "pane"
                | "generic"
                | "unknown"
                | "scroll pane"
                | "viewport"
                | "redundant object"
        )
    }
}

/// Flattens anonymous web/UI wrapper chains and prunes all password/secure subtrees.
pub fn flatten_web_wrappers(nodes: Vec<A11yNode>) -> Vec<A11yNode> {
    let mut out = Vec::new();
    for mut node in nodes {
        if node.is_secure_or_password() {
            continue;
        }
        node.children = flatten_web_wrappers(node.children);
        if node.is_transparent_wrapper() {
            out.extend(node.children);
        } else {
            out.push(node);
        }
    }
    out
}

/// Parses a snapshot-qualified ref like `@s8f3k2p9:e12` into `(snapshot_id, element_index)`.
/// Rejects bare `@e12` with `INVALID_ARGS` so stale cross-snapshot refs can never silently fire.
pub fn parse_qualified_ref(raw: &str) -> Result<(String, u32), String> {
    let trimmed = raw.trim();
    let Some(body) = trimmed.strip_prefix('@') else {
        return Err(format!("INVALID_ARGS: ref '{trimmed}' must start with '@'"));
    };
    let Some((snap_id, elem_part)) = body.split_once(':') else {
        return Err(format!(
            "INVALID_ARGS: bare ref '{trimmed}' rejected; use snapshot-qualified '@s<id>:e<N>'"
        ));
    };
    if !snap_id.starts_with('s') || snap_id.len() < 2 {
        return Err(format!("INVALID_ARGS: malformed snapshot id in '{trimmed}'"));
    }
    let Some(num_str) = elem_part.strip_prefix('e') else {
        return Err(format!("INVALID_ARGS: malformed element suffix in '{trimmed}'"));
    };
    let idx = num_str
        .parse::<u32>()
        .map_err(|_| format!("INVALID_ARGS: invalid element number in '{trimmed}'"))?;
    if idx == 0 {
        return Err("INVALID_ARGS: element index is 1-based".into());
    }
    Ok((snap_id.to_string(), idx))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefEntry {
    pub ref_id: String,
    pub role: String,
    pub name: String,
    pub native_id: Option<String>,
    pub description: Option<String>,
    pub address: Option<String>,
    pub actions: Vec<String>,
    pub bounds: Option<[f64; 4]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefResolutionError {
    WrongSnapshot { expected: String, got: String },
    UnknownRef(String),
    StaleRef(String),
    AmbiguousTarget { ref_id: String, matches: usize },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub snapshot_id: String,
    pub app: String,
    pub pid: u32,
    pub start_time: String,
    pub complete: bool,
    pub refs: HashMap<String, RefEntry>,
    pub ordered_refs: Vec<String>,
}

impl Snapshot {
    /// Builds a snapshot from raw accessibility roots (applying web-wrapper flattening
    /// and password-subtree pruning automatically).
    pub fn from_tree(
        app: impl Into<String>,
        pid: u32,
        start_time: impl Into<String>,
        roots: Vec<A11yNode>,
        interactive_only: bool,
        complete: bool,
    ) -> Self {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let snapshot_id = format!("s{:x}", (now_ms & 0xffff_ffff) as u32 ^ pid.wrapping_mul(2654435761));
        let cleaned = flatten_web_wrappers(roots);
        let mut refs = HashMap::new();
        let mut ordered_refs = Vec::new();
        let mut next_idx: u32 = 1;
        collect_refs(
            &cleaned,
            &snapshot_id,
            interactive_only,
            &mut next_idx,
            &mut refs,
            &mut ordered_refs,
        );
        Self {
            snapshot_id,
            app: app.into(),
            pid,
            start_time: start_time.into(),
            complete,
            refs,
            ordered_refs,
        }
    }

    /// Strict fail-closed re-identification against a freshly observed live tree.
    pub fn reidentify<'a>(
        &self,
        ref_id: &str,
        live_roots: &'a [A11yNode],
    ) -> Result<&'a A11yNode, RefResolutionError> {
        let (snap_id, _) = parse_qualified_ref(ref_id)
            .map_err(|_| RefResolutionError::UnknownRef(ref_id.to_string()))?;
        if snap_id != self.snapshot_id {
            return Err(RefResolutionError::WrongSnapshot {
                expected: self.snapshot_id.clone(),
                got: snap_id,
            });
        }
        let Some(entry) = self.refs.get(ref_id) else {
            return Err(RefResolutionError::UnknownRef(ref_id.to_string()));
        };

        // Fast path: exact native address match if present & role/name still match.
        let mut matches: Vec<&'a A11yNode> = Vec::new();
        collect_live_matches(live_roots, entry, &mut matches);
        match matches.len() {
            0 => Err(RefResolutionError::StaleRef(ref_id.to_string())),
            1 => Ok(matches[0]),
            n => Err(RefResolutionError::AmbiguousTarget {
                ref_id: ref_id.to_string(),
                matches: n,
            }),
        }
    }

    /// Compact LLM-friendly rendering filtered by an optional case-insensitive substring.
    pub fn render_compact(&self, filter: &str, max_lines: usize) -> Vec<String> {
        let needle = filter.to_ascii_lowercase();
        let mut out = Vec::new();
        for ref_id in &self.ordered_refs {
            let Some(e) = self.refs.get(ref_id) else {
                continue;
            };
            let acts = if e.actions.is_empty() {
                String::new()
            } else {
                format!(" [{}]", e.actions.join(","))
            };
            let line = format!("{} {} {:?}{}", e.ref_id, e.role, e.name, acts);
            if needle.is_empty() || line.to_ascii_lowercase().contains(&needle) {
                out.push(line);
                if out.len() >= max_lines {
                    break;
                }
            }
        }
        out
    }
}

fn collect_refs(
    nodes: &[A11yNode],
    snapshot_id: &str,
    interactive_only: bool,
    next_idx: &mut u32,
    refs: &mut HashMap<String, RefEntry>,
    ordered: &mut Vec<String>,
) {
    for node in nodes {
        if node.is_secure_or_password() {
            continue;
        }
        let include = if interactive_only {
            node.is_actionable()
        } else {
            node.is_actionable() || !node.name.trim().is_empty()
        };
        if include {
            let ref_id = format!("@{snapshot_id}:e{}", *next_idx);
            *next_idx += 1;
            refs.insert(
                ref_id.clone(),
                RefEntry {
                    ref_id: ref_id.clone(),
                    role: node.role.clone(),
                    name: node.name.clone(),
                    native_id: node.native_id.clone(),
                    description: node.description.clone(),
                    address: node.address.clone(),
                    actions: node.actions.clone(),
                    bounds: node.bounds,
                },
            );
            ordered.push(ref_id);
        }
        collect_refs(&node.children, snapshot_id, interactive_only, next_idx, refs, ordered);
    }
}

fn collect_live_matches<'a>(
    nodes: &'a [A11yNode],
    target: &RefEntry,
    out: &mut Vec<&'a A11yNode>,
) {
    for node in nodes {
        if node.is_secure_or_password() {
            continue;
        }
        let role_ok = node.role.eq_ignore_ascii_case(&target.role);
        let name_ok = node.name == target.name;
        let id_ok = match (&target.native_id, &node.native_id) {
            (Some(a), Some(b)) => a == b,
            (None, _) => true,
            (Some(_), None) => false,
        };
        let addr_exact = target.address.is_some() && node.address == target.address;
        if role_ok && name_ok && id_ok && (target.address.is_none() || addr_exact) {
            out.push(node);
        }
        collect_live_matches(&node.children, target, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_ref_is_rejected_and_qualified_ref_parses() {
        assert!(parse_qualified_ref("@e8").is_err());
        assert!(parse_qualified_ref("s123:e8").is_err());
        assert_eq!(parse_qualified_ref("@s8f3k2p9:e8").unwrap(), ("s8f3k2p9".into(), 8));
    }

    #[test]
    fn web_wrapper_flattening_removes_nameless_panels_and_prunes_passwords() {
        let raw = vec![A11yNode {
            role: "panel".into(),
            children: vec![
                A11yNode {
                    role: "section".into(),
                    children: vec![A11yNode {
                        role: "button".into(),
                        name: "Download".into(),
                        actions: vec!["click".into()],
                        enabled: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                A11yNode {
                    role: "password text".into(),
                    name: "secret".into(),
                    secure: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }];

        let flat = flatten_web_wrappers(raw);
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].role, "button");
        assert_eq!(flat[0].name, "Download");
    }

    #[test]
    fn strict_reidentify_catches_stale_and_ambiguous_refs() {
        let live = vec![A11yNode {
            role: "button".into(),
            name: "Download".into(),
            actions: vec!["click".into()],
            enabled: true,
            ..Default::default()
        }];
        let snap = Snapshot::from_tree("Firefox", 100, "1", live.clone(), true, true);
        let ref_id = &snap.ordered_refs[0];

        assert!(snap.reidentify(ref_id, &live).is_ok());

        // Stale when button disappears
        assert!(matches!(
            snap.reidentify(ref_id, &[]),
            Err(RefResolutionError::StaleRef(_))
        ));

        // Ambiguous when two identical buttons exist without distinct addresses
        let dup = vec![live[0].clone(), live[0].clone()];
        assert!(matches!(
            snap.reidentify(ref_id, &dup),
            Err(RefResolutionError::AmbiguousTarget { matches: 2, .. })
        ));
    }
}
