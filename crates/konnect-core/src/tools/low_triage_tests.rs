//! Review fixes 3, item 9: tests for the cheap Lows of parts A-F fixed in
//! this round, one per Low.

use crate::tools::pass32_tests::{handler, raw};
use serde_json::json;

/// C-L7: the netclass pattern matcher is linear, not exponential in `*`.
#[test]
fn c_l7_a_star_heavy_netclass_pattern_matches_at_once() {
    use crate::tools::pcb_routing::glob_matches;
    let pattern = "*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b";
    let name = "a".repeat(40);
    let started = std::time::Instant::now();
    assert!(!glob_matches(pattern, &name));
    assert!(started.elapsed() < std::time::Duration::from_millis(200), "{:?}", started.elapsed());
    assert!(glob_matches("HV_*", "HV_IN") && glob_matches("/P?R/*", "/PWR/VBUS") && !glob_matches("GND", "GNDA"));
}

/// C-L0: delete_zones with an empty filter list deletes nothing and says
/// why; it never selects every zone.
#[tokio::test]
async fn c_l0_an_empty_zone_filter_is_refused() {
    let h = handler().await;
    for key in ["nets", "layers", "names"] {
        let r = raw(&h, 1, "delete_zones", json!({"board": "/nonexistent/x.kicad_pcb", key: [], "dry_run": false})).await;
        assert_eq!(r["isError"], true, "{key}: {r}");
        assert!(r.to_string().contains("empty") || r.to_string().contains("less than 1 item"), "{key}: {r}");
    }
}

/// F-L2: route_path refuses a zero or negative width and a via whose drill
/// is not smaller than its size, before any IPC.
#[tokio::test]
async fn f_l2_route_path_refuses_impossible_widths_and_vias() {
    let h = handler().await;
    let path = json!([{"layer": "F.Cu", "points": [{"x": 0, "y": 0}, {"x": 1, "y": 0}]}]);
    for (args, what) in [
        (json!({"board": "/nonexistent/x.kicad_pcb", "net": "A", "width": 0, "paths": path}), "positive width"),
        (json!({"board": "/nonexistent/x.kicad_pcb", "net": "A", "paths": [{"layer": "F.Cu", "width": -0.2, "points": [{"x": 0, "y": 0}, {"x": 1, "y": 0}]}]}), "positive width"),
        (json!({"board": "/nonexistent/x.kicad_pcb", "net": "A", "vias": [{"x": 0, "y": 0, "size": 0.4, "drill": 0.4}]}), "not smaller than its size"),
        (json!({"board": "/nonexistent/x.kicad_pcb", "net": "A", "vias": [{"x": 0, "y": 0, "size": 0}]}), "positive length"),
    ] {
        let r = raw(&h, 1, "route_path", args.clone()).await;
        assert_eq!(r["isError"], true, "{args}: {r}");
        assert!(r.to_string().contains(what), "{args}: {r}");
    }
}

/// F-L3: delete_vias refuses a negative tolerance.
#[tokio::test]
async fn f_l3_delete_vias_refuses_a_negative_tolerance() {
    let h = handler().await;
    let r = raw(&h, 1, "delete_vias", json!({"board": "/nonexistent/x.kicad_pcb", "at": [{"x": 0, "y": 0}], "tolerance_mm": -1})).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("tolerance"), "{r}");
}

/// F-L4: plan_tie_placement refuses a negative clearance.
#[tokio::test]
async fn f_l4_plan_tie_placement_refuses_a_negative_clearance() {
    let h = handler().await;
    let r = raw(&h, 1, "plan_tie_placement", json!({"project": "/nonexistent/x.kicad_pro", "clearance": -0.1})).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("not a distance") || r.to_string().contains("minimum of 0"), "{r}");
}

/// B-L2: a stack with εr below 1 is not used (board) or refused (intent),
/// so no line formula sees it.
#[test]
fn b_l2_a_dielectric_below_vacuum_is_never_modelled() {
    use crate::tools::layer_stack::LayerStack;
    let board = |er: &str| konnect_sexp::parse_sexp(&format!(
        "(kicad_pcb (layers (0 \"F.Cu\" signal) (31 \"B.Cu\" signal)) (setup (stackup (layer \"F.Cu\" (type \"copper\") (thickness 0.035)) (layer \"dielectric 1\" (type \"core\") (thickness 1.5) (epsilon_r {er})) (layer \"B.Cu\" (type \"copper\") (thickness 0.035)))))"
    )).unwrap();
    assert!(LayerStack::from_board(&board("4.5")).is_some());
    assert!(LayerStack::from_board(&board("0.5")).is_none(), "εr 0.5 is no dielectric");
    assert!(LayerStack::from_board(&board("0")).is_none());
    let intent: crate::tools::design_intent::DesignIntent = serde_json::from_value(json!({"schema": 1, "stackup": {"outer_copper_oz": 1.0, "inner_copper_oz": 0.5, "outer_dielectric_mm": 0.2, "er": 0.5}})).unwrap();
    let why = intent.validate().unwrap_err();
    assert!(why.contains("below 1"), "{why}");
}

/// F-L1: an assumed plane for a net whose name ends in a backslash is kept
/// (its zone text is escaped, so it parses).
#[test]
fn f_l1_an_assumed_plane_keeps_a_backslash_net_name() {
    let tree = konnect_sexp::parse_sexp(
        "(kicad_pcb (layers (0 \"F.Cu\" signal) (1 \"In1.Cu\" signal) (2 \"In2.Cu\" signal) (31 \"B.Cu\" signal))
          (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\")))",
    )
    .unwrap();
    let intent: crate::tools::design_intent::DesignIntent = serde_json::from_value(json!({"schema": 1, "nets": {"GND\\": {"role": "plane"}}})).unwrap();
    let (zones, _, nets) = crate::tools::fanout::virtual_plane_zones(&tree, &intent).expect("an assumed plane");
    assert_eq!(nets, vec!["GND\\".to_string()], "{nets:?}");
    assert!(!zones.is_empty());
    assert_eq!(zones[0].find("net").and_then(konnect_sexp::net::net_name), Some("GND\\"));
}

/// E-L6: the legacy `(attr virtual)` reads as KiCad reads it.
#[test]
fn e_l6_legacy_attr_virtual_is_exclude_from_bom_and_position_files() {
    let fp = konnect_sexp::parse_sexp("(footprint \"X\" (attr virtual))").unwrap();
    let a = crate::tools::library_footprint::attributes(&fp).expect("accepted");
    assert!(a.exclude_from_bill_of_materials && a.exclude_from_position_files && !a.not_in_schematic, "{a:?}");
}

/// B-L4: a rules check that could not run says so; it is not reported as
/// kicad-cli being unconfigured.
#[tokio::test]
async fn b_l4_a_failed_rules_check_is_not_an_unconfigured_cli() {
    let none = crate::tools::design_intent::kicad_accepts_rules("", "(version 1)").await.unwrap_err();
    assert!(none.contains("not configured"), "{none}");
    let failed = crate::tools::design_intent::kicad_accepts_rules("/nonexistent/kicad-cli", "(version 1)").await.unwrap_err();
    assert!(failed.contains("could not run") && !failed.contains("not configured"), "{failed}");
}
