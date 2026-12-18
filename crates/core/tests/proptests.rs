//! Property-based invariant tests for jarvis-core:
//! - Multi-monitor coordinate mapping bounds & finiteness
//! - Parser panic-freedom & coordinate-format equivalence
//! - Fail-closed Private-mode capture planning & AxNode secure/foreign subtree pruning
//! - Kill-switch latch & reset invariants

use jarvis_core::backend::Mapping;
use jarvis_core::commands::{Button, Command, parse_line};
use jarvis_core::privacy::{
    AxNode, CaptureRefusal, CaptureScope, MAX_ELEMENTS, TargetBinding, WindowInfo, element_table,
    plan_capture,
};
use jarvis_core::safety::KillSwitch;
use proptest::prelude::*;

proptest! {
    #[test]
    fn mapping_stays_within_region_bounds_and_finite(
        rx in -4000.0f64..4000.0,
        ry in -4000.0f64..4000.0,
        rw in 100.0f64..7680.0,
        rh in 100.0f64..4320.0,
        fw in 1u32..3840,
        fh in 1u32..2160,
        fx_frac in 0.0f64..=1.0,
        fy_frac in 0.0f64..=1.0,
    ) {
        let m = Mapping { region: [rx, ry, rw, rh], frame: [fw, fh] };
        let fx = (fx_frac * fw as f64).round() as i64;
        let fy = (fy_frac * fh as f64).round() as i64;
        let (sx, sy) = m.to_screen(fx, fy);
        prop_assert!(sx.is_finite() && sy.is_finite());
        prop_assert!(sx >= rx - 1e-6 && sx <= rx + rw + 1e-6);
        prop_assert!(sy >= ry - 1e-6 && sy <= ry + rh + 1e-6);
    }

    #[test]
    fn parser_never_panics_on_arbitrary_utf8(s in "\\PC{0,160}") {
        let _ = parse_line(&s);
    }

    #[test]
    fn click_coordinate_variants_parse_identically(
        x in 0i64..4000,
        y in 0i64..4000,
    ) {
        let expected = Command::Click { x, y, button: Button::Left, count: 1 };
        for form in [
            format!("click {x} {y} left"),
            format!("click {x},{y} left"),
            format!("click ({x}, {y}) left"),
            format!("click [{x}, {y}] left"),
            format!("click X Y {x} {y} left"),
            format!("click x={x} y={y} left"),
        ] {
            prop_assert_eq!(parse_line(&form).unwrap(), expected.clone());
        }
    }

    #[test]
    fn element_table_never_leaks_secure_or_foreign_nodes(
        node_specs in prop::collection::vec(
            (any::<bool>(), any::<bool>(), 0i64..1280, 0i64..720, 1i64..200, 1i64..80),
            0..220
        )
    ) {
        let target = TargetBinding { pid: 100, start_time: 555 };
        let foreign = TargetBinding { pid: 200, start_time: 999 };

        let mut roots = Vec::new();
        for (idx, (is_secure, is_foreign, x, y, w, h)) in node_specs.into_iter().enumerate() {
            let owner = if is_foreign { foreign } else { target };
            let mut node = AxNode {
                role: "button".into(),
                title: Some(if is_secure { format!("SECRET_{idx}") } else if is_foreign { format!("FOREIGN_{idx}") } else { format!("OK_{idx}") }),
                enabled: true,
                secure: is_secure,
                owner: Some(owner),
                rect: [x, y, w, h],
                ..Default::default()
            };
            // Always attach a child under secure nodes to verify full subtree pruning.
            if is_secure {
                node.children.push(AxNode {
                    role: "text".into(),
                    title: Some(format!("SECRET_CHILD_{idx}")),
                    enabled: true,
                    secure: false,
                    owner: Some(target),
                    rect: [x, y, 20, 20],
                    ..Default::default()
                });
            }
            roots.push(node);
        }

        let (table, _) = element_table(&roots, target, [1280, 720]);
        prop_assert!(table.len() <= MAX_ELEMENTS);
        for el in &table {
            let title = el.title.as_deref().unwrap_or("");
            prop_assert!(!title.starts_with("SECRET_"), "leaked secure node: {title}");
            prop_assert!(!title.starts_with("FOREIGN_"), "leaked foreign node: {title}");
        }
    }

    #[test]
    fn private_capture_plan_stays_within_display_and_fails_closed(
        win_specs in prop::collection::vec(
            (any::<bool>(), any::<bool>(), -500.0f64..2500.0, -500.0f64..1500.0, 0.0f64..800.0, 0.0f64..600.0),
            0..12
        )
    ) {
        let target = TargetBinding { pid: 42, start_time: 7 };
        let other = TargetBinding { pid: 99, start_time: 8 };
        let display_bounds = [0.0, 0.0, 1920.0, 1080.0];
        let scope = CaptureScope::Private { display: 1, binding: target, name: "TargetApp".into() };

        let windows: Vec<WindowInfo> = win_specs
            .into_iter()
            .map(|(is_target, on_screen, x, y, w, h)| WindowInfo {
                owner: if is_target { target } else { other },
                title: "win".into(),
                app_class: None,
                active: false,
                rect: [x, y, w, h],
                on_screen,
            })
            .collect();

        match plan_capture(&scope, display_bounds, &windows) {
            Err(CaptureRefusal::NoTargetWindow) => {}
            Ok(plan) => {
                prop_assert!(plan.region[0] >= display_bounds[0] - 1e-6);
                prop_assert!(plan.region[1] >= display_bounds[1] - 1e-6);
                prop_assert!(plan.region[0] + plan.region[2] <= display_bounds[0] + display_bounds[2] + 1e-6);
                prop_assert!(plan.region[1] + plan.region[3] <= display_bounds[1] + display_bounds[3] + 1e-6);
                prop_assert!(plan.keep.as_ref().is_some_and(|k| !k.is_empty()));
            }
        }
    }

    #[test]
    fn killswitch_stays_latched_until_explicit_reset(
        t1 in 0.0f64..1000.0,
        dt in 0.0f64..0.99,
        extra_events in 0usize..10,
    ) {
        let mut ks = KillSwitch::new();
        prop_assert!(!ks.stopped());
        prop_assert!(!ks.on_escape(t1));
        prop_assert!(ks.on_escape(t1 + dt));
        prop_assert!(ks.stopped());
        for i in 1..=extra_events {
            ks.on_escape(t1 + dt + i as f64 * 2.0);
            prop_assert!(ks.stopped());
        }
        ks.reset();
        prop_assert!(!ks.stopped());
    }
}
