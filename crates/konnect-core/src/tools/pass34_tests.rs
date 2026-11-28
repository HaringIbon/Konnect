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

// ─── #6: hole to hole (board-run N9) ────────────────────────────────────────

/// A 20 × 20 mm four-layer board, GND poured on In1: C1 (0402) with its GND
/// pad 1 at (10, 10) and an NPTH peg (0.65 mm) south of it, 0.31 mm (hole to
/// hole) from the fan-out's cheapest site without the check.
fn npth_board() -> String {
    let fill = |net: &str, layer: &str| format!("(zone (net \"{net}\") (layers \"{layer}\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20))) (filled_polygon (layer \"{layer}\") (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20))))");
    format!(
        "(kicad_pcb (version 20260206) (general (thickness 1.6))
          (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
          (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\"))
          {} {}
          (footprint \"C_0402\" (layer \"F.Cu\") (at 10.48 10) (property \"Reference\" \"C1\")
            (fp_rect (start -0.93 -0.47) (end 0.93 0.47) (layer \"F.CrtYd\") (width 0.05))
            (pad \"1\" smd roundrect (at -0.48 0) (size 0.56 0.62) (layers \"F.Cu\") (roundrect_rratio 0.25) (net \"GND\"))
            (pad \"2\" smd roundrect (at 0.48 0) (size 0.56 0.62) (layers \"F.Cu\") (roundrect_rratio 0.25) (net \"+3V3\")))
          (footprint \"Peg\" (layer \"F.Cu\") (at 10.42 11.47) (property \"Reference\" \"J1\")
            (pad \"\" np_thru_hole circle (at 0 0) (size 0.65 0.65) (drill 0.65) (layers \"*.Cu\" \"*.Mask\"))))",
        fill("GND", "In1.Cu"),
        fill("+3V3", "In2.Cu")
    )
}

fn hole_gap(via: (f64, f64), drill: f64) -> f64 {
    // The peg's hole edge to the via's hole edge.
    (via.0 - 10.42).hypot(via.1 - 11.47) - 0.325 - drill / 2.0
}

#[test]
fn a_fanout_via_keeps_the_rules_hole_to_hole_gap_from_an_npth() {
    use crate::tools::fanout::{plan_low_inductance, FanoutOptions, LowInductance};
    let tree = konnect_sexp::parse_sexp(&npth_board()).unwrap();
    let options = |_: &str| FanoutOptions { via_size_mm: 0.45, via_drill_mm: 0.3, ..FanoutOptions::default() };
    let nets = vec!["GND".to_string()];
    let via_of = |li: &LowInductance| {
        let plan = plan_low_inductance(&tree, &nets, &options, li);
        let f = plan.fanouts.iter().find(|f| f.reference == "C1" && f.pad == "1").unwrap_or_else(|| panic!("{:?}", plan.pads));
        (f.via_x, f.via_y)
    };
    let free = via_of(&LowInductance::default());
    assert!(hole_gap(free, 0.3) < 0.45, "the test needs the unchecked site near the peg: {free:?} gap {}", hole_gap(free, 0.3));
    let strict = via_of(&LowInductance { pad_hole_gap: Some((0.45, "rule 'fab: jlcpcb via hole to pad hole'".into())), ..LowInductance::default() });
    assert!(hole_gap(strict, 0.3) >= 0.45 - 1e-6, "{strict:?}: {}", hole_gap(strict, 0.3));
    let loose = via_of(&LowInductance { pad_hole_gap: Some((0.2, "via figure".into())), ..LowInductance::default() });
    assert!(hole_gap(loose, 0.3) >= 0.2 - 1e-6);
}

#[test]
fn hole_rules_are_read_by_object_type_from_the_dru_and_the_project() {
    use crate::tools::fanout::{condition_can_match, hole_rules_for_board};
    assert!(condition_can_match("A.Type == 'via' && B.Type == 'pad'", "via", "pad"));
    assert!(!condition_can_match("A.Type == 'via' && B.Type == 'pad'", "pad", "via"));
    assert!(!condition_can_match("A.Type == 'pad' && B.Type == 'pad'", "via", "pad") && !condition_can_match("A.Type == 'pad' && B.Type == 'pad'", "pad", "via"));
    assert!(!condition_can_match("A.Type == 'via' && B.Type == 'via'", "via", "pad"));
    // The f4068cc rule ("A.Type == 'pad' && A.Net != B.Net") held vias too.
    assert!(condition_can_match("A.Type == 'pad' && A.Net != B.Net", "pad", "via"));
    assert!(condition_can_match("", "via", "pad"));
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("b.kicad_pcb");
    std::fs::write(board.with_extension("kicad_pro"), r#"{"board": {"design_settings": {"rules": {"min_hole_to_hole": 0.25}}}}"#).unwrap();
    assert_eq!(hole_rules_for_board(&board).map(|r| r.0), Some(0.25));
    std::fs::write(
        board.with_extension("kicad_dru"),
        "(version 1)\n(rule \"fab: jlcpcb pad hole to pad hole\"\n  (layer outer)\n  (condition \"A.Type == 'pad' && B.Type == 'pad'\")\n  (constraint hole_to_hole (min 0.5mm)))\n(rule \"fab: jlcpcb via hole to pad hole\"\n  (layer outer)\n  (condition \"A.Type == 'via' && B.Type == 'pad'\")\n  (constraint hole_to_hole (min 0.45mm)))\n(rule \"fab: jlcpcb via hole to via hole\"\n  (condition \"A.Type == 'via' && B.Type == 'via'\")\n  (constraint hole_to_hole (min 0.6mm)))\n",
    )
    .unwrap();
    let (v, from) = hole_rules_for_board(&board).unwrap();
    assert_eq!(v, 0.45, "the pad/pad 0.5 and via/via 0.6 rules do not hold a via next to a pad hole");
    assert!(from.contains("via hole to pad hole"), "{from}");
}

/// #6 served: the fan-out reports the gap it kept, read from the board's
/// rules, through `tools/call`.
#[tokio::test]
async fn the_served_fanout_reports_the_hole_to_hole_gap_it_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let board = module(dir.path());
    let h = handler().await;
    let f = call(&h, 1, "fanout_to_plane", json!({"board": board, "nets": ["GND", "+3V3"], "dry_run": true, "via_size": 0.45, "via_drill": 0.3, "verbosity": "full"})).await;
    let gap = &f["settings"]["pad_hole_to_hole_mm"];
    assert!(gap["min_mm"].as_f64().is_some_and(|v| v >= 0.45 - 1e-9), "{gap}");
    // Every planned via is clear of every drilled pad by that gap.
    let tree = konnect_sexp::parse_sexp(MODULE).unwrap();
    let holes: Vec<((f64, f64), f64)> = konnect_sexp::board::footprints(&tree)
        .iter()
        .flat_map(|fp| {
            let at = fp.find("at").unwrap();
            let (fx, fy, r) = (at.get_f64(1).unwrap(), at.get_f64(2).unwrap(), at.get_f64(3).unwrap_or(0.0));
            fp.find_all("pad")
                .into_iter()
                .filter_map(move |p| {
                    let d = p.find("drill")?.get_f64(1)?;
                    let pa = p.find("at")?;
                    Some((konnect_sexp::geometry::transform_pad(pa.get_f64(1)?, pa.get_f64(2)?, fx, fy, r), d / 2.0))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    for v in f["fanouts"].as_array().unwrap().iter().filter(|v| v["via"] == true) {
        let (x, y) = (v["via_x"].as_f64().unwrap(), v["via_y"].as_f64().unwrap());
        for ((hx, hy), hr) in &holes {
            let g = (x - hx).hypot(y - hy) - hr - 0.15;
            assert!(g >= gap["min_mm"].as_f64().unwrap() - 1e-6, "via ({x}, {y}) is {g:.3} mm from the hole at ({hx}, {hy})");
        }
    }
}
