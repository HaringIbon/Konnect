//! Pass 34 (placement, fan-out and pre-check advice): unit, served
//! (`tools/call`: schema validation and dispatch) and chained tests.

use crate::tools::pass32_tests::{call, handler, module, raw};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const MODULE: &str = include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_pcb");

/// The module fixture as a project in `dir`, with its board text replaced.
fn module_with(dir: &Path, board_text: &str) -> PathBuf {
    let board = module(dir);
    std::fs::write(&board, board_text).unwrap();
    board
}

fn fanout_rows(plan: &Value) -> Vec<String> {
    let mut rows: Vec<String> = plan["fanouts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| format!("{}.{} @({},{}) via ({},{}) elbow {}", f["reference"], f["pad"], f["pad_x"], f["pad_y"], f["via_x"], f["via_y"], f["elbow"]))
        .collect();
    rows.sort();
    rows
}

fn plan_text(tree: &konnect_sexp::SexpNode) -> Vec<String> {
    use crate::tools::fanout::{plan_with_judge, FanoutOptions, LowInductance};
    let intent: crate::tools::design_intent::DesignIntent = serde_json::from_str(include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.intent.json")).unwrap();
    let options = |_: &str| FanoutOptions { via_size_mm: 0.45, via_drill_mm: 0.3, ..FanoutOptions::default() };
    let nets = vec!["GND".to_string(), "+3V3".to_string()];
    let (plan, _) = plan_with_judge(tree, &nets, &options, false, &LowInductance::default(), &intent);
    let mut rows: Vec<String> = plan.fanouts.iter().map(|f| format!("{}.{} @({},{}) via ({},{}) elbow {:?}", f.reference, f.pad, f.pad_x, f.pad_y, f.via_x, f.via_y, f.elbow)).collect();
    rows.sort();
    rows
}

/// #1 (board-run N3), unit: the fan-out planned on the canonical tree is the
/// same for every item order and KIID set; on the raw tree it is not (so
/// the test can tell: KiCad's item order used to decide equal choices).
#[test]
fn the_fanout_plan_is_a_function_of_the_geometry_only() {
    use crate::tools::canonical::{canonical_board, permuted};
    let base = plan_text(&canonical_board(&konnect_sexp::parse_sexp(MODULE).unwrap()));
    let mut raw_differs = false;
    for seed in [1u64, 2, 3, 4, 5] {
        let text = permuted(MODULE, seed, true);
        let tree = konnect_sexp::parse_sexp(&text).unwrap();
        assert_eq!(plan_text(&canonical_board(&tree)), base, "seed {seed}");
        raw_differs |= plan_text(&tree) != base;
    }
    assert!(raw_differs, "the permutations never changed the raw plan: the test would not see the fault");
}

/// #1, served: two copies of one board, one shuffled and re-KIIDed. The
/// fan-out dry run, the pre-check and the pin-swap advice agree.
#[tokio::test]
async fn permuted_boards_get_the_same_advice_through_the_served_tools() {
    let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = module(d1.path());
    let b = module_with(d2.path(), &crate::tools::canonical::permuted(MODULE, 11, true));
    let h = handler().await;
    let fan = |board: &Path| json!({"board": board, "nets": ["GND", "+3V3"], "dry_run": true, "via_size": 0.45, "via_drill": 0.3, "verbosity": "full"});
    let (fa, fb) = (call(&h, 1, "fanout_to_plane", fan(&a)).await, call(&h, 2, "fanout_to_plane", fan(&b)).await);
    assert_eq!(fanout_rows(&fa), fanout_rows(&fb));
    let pre = |board: &Path| json!({"board": board, "airwires": "mst"});
    let (pa, pb) = (call(&h, 3, "check_routability", pre(&a)).await, call(&h, 4, "check_routability", pre(&b)).await);
    for key in ["verdict", "recommendation", "needs_action", "reasons", "tiebreak", "crossings"] {
        assert_eq!(pa[key], pb[key], "{key}");
    }
    let strip = |mut s: Value| {
        s.as_object_mut().unwrap().remove("log");
        s
    };
    assert_eq!(strip(pa["rip_up_state"].clone()), strip(pb["rip_up_state"].clone()));
}
