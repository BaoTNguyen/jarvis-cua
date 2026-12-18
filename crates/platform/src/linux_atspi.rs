//! Pure-Rust Linux AT-SPI2 accessibility client using `zbus`, inspired by `vercel-labs/agent-desktop`.
//!
//! Reads the live desktop accessibility tree (X11 & Wayland), applies web-wrapper flattening
//! and password-subtree pruning, allocates snapshot-scoped `@s<id>:e<N>` refs, and executes
//! semantic actions (`DoAction` / `SetTextContents`) directly over D-Bus without moving the
//! pointer or stealing foreground focus.

use std::time::{Duration, Instant};

use jarvis_core::refs::{A11yNode, Snapshot};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

const ATSPI_REGISTRY_DEST: &str = "org.a11y.atspi.Registry";
const ATSPI_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_ACTION: &str = "org.a11y.atspi.Action";
const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
const IFACE_EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";

/// Bounding limits for a single tree walk (ensures fast, partial-safe snapshots).
const DEFAULT_MAX_DEPTH: usize = 12;
const DEFAULT_MAX_NODES: usize = 400;
const DEFAULT_BUDGET_MS: u64 = 1_500;

pub struct AtspiClient {
    conn: Connection,
}

impl AtspiClient {
    /// Connects to the session's AT-SPI2 accessibility D-Bus (`org.a11y.Bus.GetAddress`).
    pub fn connect() -> Result<Self, String> {
        let session = Connection::session()
            .map_err(|e| format!("D-Bus session connect failed: {e}"))?;
        let bus_proxy = Proxy::new(
            &session,
            "org.a11y.Bus",
            "/org/a11y/bus",
            "org.a11y.Bus",
        )
        .map_err(|e| format!("org.a11y.Bus proxy failed: {e}"))?;
        let addr: String = bus_proxy
            .call("GetAddress", &())
            .map_err(|e| format!("AT-SPI2 GetAddress failed: {e}"))?;
        if addr.trim().is_empty() {
            return Err("AT-SPI2 bus address is empty (accessibility may be disabled)".into());
        }
        let a11y_conn = zbus::blocking::connection::Builder::address(addr.as_str())
            .map_err(|e| format!("AT-SPI2 address parse failed: {e}"))?
            .build()
            .map_err(|e| format!("AT-SPI2 bus connect failed: {e}"))?;
        Ok(Self { conn: a11y_conn })
    }

    /// Lists accessible application names currently registered on the AT-SPI2 bus.
    pub fn list_apps(&self) -> Result<Vec<(String, String, String)>, String> {
        let children = self.get_children(ATSPI_REGISTRY_DEST, ATSPI_ROOT_PATH)?;
        let mut apps = Vec::new();
        for (bus, path) in children {
            let path_str = path.as_str().to_string();
            let name = self.get_name(&bus, &path_str).unwrap_or_default();
            if !name.is_empty() {
                apps.push((name, bus, path_str));
            }
        }
        Ok(apps)
    }

    /// Captures a bounded, flattened, password-pruned `Snapshot` for a matching application
    /// (or all active applications if `app_query` is `None`).
    pub fn snapshot(
        &self,
        app_query: Option<&str>,
        interactive_only: bool,
    ) -> Result<Snapshot, String> {
        let apps = self.list_apps()?;
        let query_low = app_query.map(|q| q.trim().to_ascii_lowercase());

        let selected: Vec<(String, String, String)> = match query_low.as_deref() {
            Some(q) if !q.is_empty() => apps
                .into_iter()
                .filter(|(name, _, _)| name.to_ascii_lowercase().contains(q))
                .collect(),
            _ => apps,
        };

        if selected.is_empty() {
            return Err(match app_query {
                Some(q) => format!("no AT-SPI2 application matching '{q}'"),
                None => "no AT-SPI2 applications registered on accessibility bus".into(),
            });
        }

        let deadline = Instant::now() + Duration::from_millis(DEFAULT_BUDGET_MS);
        let mut visited: usize = 0;
        let mut complete = true;
        let mut roots = Vec::new();

        let app_label = if selected.len() == 1 {
            selected[0].0.clone()
        } else {
            format!("{} apps", selected.len())
        };

        for (app_name, bus, path) in selected {
            if Instant::now() >= deadline || visited >= DEFAULT_MAX_NODES {
                complete = false;
                break;
            }
            if let Some(node) = self.walk_node(
                &bus,
                &path,
                0,
                DEFAULT_MAX_DEPTH,
                DEFAULT_MAX_NODES,
                deadline,
                &mut visited,
                &mut complete,
            ) {
                let mut n = node;
                if n.name.is_empty() {
                    n.name = app_name;
                }
                roots.push(n);
            }
        }

        Ok(Snapshot::from_tree(
            app_label,
            0,
            "atspi",
            roots,
            interactive_only,
            complete,
        ))
    }

    /// Invokes a semantic AT-SPI2 action (default index 0 = primary click/activate) on an
    /// element address `"bus_name|object_path"` without moving the pointer or stealing focus.
    pub fn do_action(&self, address: &str, action_index: i32) -> Result<bool, String> {
        let (bus, path) = split_address(address)?;
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_ACTION)
            .map_err(|e| format!("AT-SPI2 Action proxy failed: {e}"))?;
        let ok: bool = proxy
            .call("DoAction", &(action_index,))
            .map_err(|e| format!("AT-SPI2 DoAction({action_index}) failed: {e}"))?;
        Ok(ok)
    }

    /// Sets text content directly on an `EditableText` element without keyboard focus.
    pub fn set_text(&self, address: &str, text: &str) -> Result<bool, String> {
        let (bus, path) = split_address(address)?;
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_EDITABLE_TEXT)
            .map_err(|e| format!("AT-SPI2 EditableText proxy failed: {e}"))?;
        let ok: bool = proxy
            .call("SetTextContents", &(text,))
            .map_err(|e| format!("AT-SPI2 SetTextContents failed: {e}"))?;
        Ok(ok)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_node(
        &self,
        bus: &str,
        path: &str,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        deadline: Instant,
        visited: &mut usize,
        complete: &mut bool,
    ) -> Option<A11yNode> {
        if Instant::now() >= deadline || *visited >= max_nodes {
            *complete = false;
            return None;
        }
        *visited += 1;

        let role = self.get_role_name(bus, path).unwrap_or_else(|_| "unknown".into());
        let role_low = role.to_ascii_lowercase();
        let secure = role_low.contains("password") || role_low.contains("securetext");
        if secure {
            // Prune entire password/secure subtree immediately.
            return None;
        }

        let name = self.get_name(bus, path).unwrap_or_default();
        let description = self
            .get_description(bus, path)
            .ok()
            .filter(|s| !s.trim().is_empty());
        let native_id = self
            .get_accessible_id(bus, path)
            .ok()
            .filter(|s| !s.trim().is_empty());
        let actions = self.get_actions(bus, path).unwrap_or_default();
        let bounds = if !actions.is_empty() || !name.is_empty() {
            self.get_extents(bus, path).ok()
        } else {
            None
        };

        let mut node = A11yNode {
            role,
            name,
            value: None,
            description,
            native_id,
            address: Some(format!("{bus}|{path}")),
            actions,
            bounds,
            secure: false,
            enabled: true,
            children: Vec::new(),
        };

        // Transparent web wrappers don't consume logical depth (agent-desktop pattern!).
        let next_depth = if node.is_transparent_wrapper() {
            depth
        } else {
            depth + 1
        };

        if next_depth <= max_depth
            && let Ok(children) = self.get_children(bus, path)
        {
            for (cbus, cpath) in children {
                if Instant::now() >= deadline || *visited >= max_nodes {
                    *complete = false;
                    break;
                }
                if let Some(child) = self.walk_node(
                    &cbus,
                    cpath.as_str(),
                    next_depth,
                    max_depth,
                    max_nodes,
                    deadline,
                    visited,
                    complete,
                ) {
                    node.children.push(child);
                }
            }
        }

        Some(node)
    }

    fn get_children(&self, bus: &str, path: &str) -> Result<Vec<(String, OwnedObjectPath)>, String> {
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_ACCESSIBLE)
            .map_err(|e| format!("proxy failed: {e}"))?;
        proxy
            .call("GetChildren", &())
            .map_err(|e| format!("GetChildren failed: {e}"))
    }

    fn get_name(&self, bus: &str, path: &str) -> Result<String, String> {
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_ACCESSIBLE)
            .map_err(|e| format!("proxy failed: {e}"))?;
        proxy
            .get_property("Name")
            .map_err(|e| format!("Name failed: {e}"))
    }

    fn get_description(&self, bus: &str, path: &str) -> Result<String, String> {
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_ACCESSIBLE)
            .map_err(|e| format!("proxy failed: {e}"))?;
        proxy
            .get_property("Description")
            .map_err(|e| format!("Description failed: {e}"))
    }

    fn get_accessible_id(&self, bus: &str, path: &str) -> Result<String, String> {
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_ACCESSIBLE)
            .map_err(|e| format!("proxy failed: {e}"))?;
        proxy
            .get_property("AccessibleId")
            .map_err(|e| format!("AccessibleId failed: {e}"))
    }

    fn get_role_name(&self, bus: &str, path: &str) -> Result<String, String> {
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_ACCESSIBLE)
            .map_err(|e| format!("proxy failed: {e}"))?;
        proxy
            .call("GetRoleName", &())
            .map_err(|e| format!("GetRoleName failed: {e}"))
    }

    fn get_actions(&self, bus: &str, path: &str) -> Result<Vec<String>, String> {
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_ACTION)
            .map_err(|e| format!("proxy failed: {e}"))?;
        let raw: Vec<(String, String, String)> = proxy
            .call("GetActions", &())
            .map_err(|e| format!("GetActions failed: {e}"))?;
        Ok(raw
            .into_iter()
            .map(|(name, _, _)| name)
            .filter(|n| !n.is_empty())
            .collect())
    }

    fn get_extents(&self, bus: &str, path: &str) -> Result<[f64; 4], String> {
        let proxy = Proxy::new(&self.conn, bus, path, IFACE_COMPONENT)
            .map_err(|e| format!("proxy failed: {e}"))?;
        // 0 = ATSPI_COORD_TYPE_SCREEN
        let (x, y, w, h): (i32, i32, i32, i32) = proxy
            .call("GetExtents", &(0u32,))
            .map_err(|e| format!("GetExtents failed: {e}"))?;
        if w <= 0 || h <= 0 {
            return Err("empty extents".into());
        }
        Ok([x as f64, y as f64, w as f64, h as f64])
    }
}

fn split_address(address: &str) -> Result<(&str, &str), String> {
    address
        .split_once('|')
        .ok_or_else(|| format!("malformed AT-SPI2 address '{address}'"))
}

impl jarvis_core::backend::RefDriver for AtspiClient {
    fn snapshot(&mut self, app_query: Option<&str>, interactive_only: bool) -> Result<Snapshot, String> {
        AtspiClient::snapshot(self, app_query, interactive_only)
    }

    fn invoke_action(&mut self, address: &str) -> Result<bool, String> {
        self.do_action(address, 0)
    }

    fn set_text(&mut self, address: &str, text: &str) -> Result<bool, String> {
        AtspiClient::set_text(self, address, text)
    }
}
