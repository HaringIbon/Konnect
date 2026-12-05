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

/// The plan the fan-out handler's own call (`plan_with_judge`) makes; with
/// `raw`, the planner below it on the tree as given (no canonical order).
fn plan_text_with(tree: &konnect_sexp::SexpNode, raw: bool) -> Vec<String> {
    use crate::tools::fanout::{plan_low_inductance, plan_with_judge, FanoutOptions, LowInductance};
    let intent: crate::tools::design_intent::DesignIntent = serde_json::from_str(include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.intent.json")).unwrap();
    let options = |_: &str| FanoutOptions { via_size_mm: 0.45, via_drill_mm: 0.3, ..FanoutOptions::default() };
    let nets = vec!["GND".to_string(), "+3V3".to_string()];
    let plan = if raw {
        let before = crate::tools::design_intent::plane_verdicts(tree, &intent);
        let mut li = LowInductance::default();
        li.absorb(&before);
        li.plane_layers = Some(crate::tools::plane_status::PlaneNets::read(tree, &intent).nets.into_values().map(|n| (n.net, n.layers.into_iter().filter(|l| l.starts_with("In")).collect())).collect());
        plan_low_inductance(tree, &nets, &options, &li)
    } else {
        plan_with_judge(tree, &nets, &options, false, &LowInductance::default(), &intent).0
    };
    let mut rows: Vec<String> = plan.fanouts.iter().map(|f| format!("{}.{} @({},{}) via ({},{}) elbow {:?}", f.reference, f.pad, f.pad_x, f.pad_y, f.via_x, f.via_y, f.elbow)).collect();
    rows.sort();
    rows
}

/// #1 (board-run N3), unit, on the fan-out handler's own call (review L6):
/// `plan_with_judge` gives the same plan for every item order and KIID set;
/// the planner below it on the raw tree does not (so the test can tell:
/// KiCad's item order used to decide equal choices).
#[test]
fn the_fanout_plan_is_a_function_of_the_geometry_only() {
    use crate::tools::canonical::permuted;
    let base = plan_text_with(&konnect_sexp::parse_sexp(MODULE).unwrap(), false);
    let mut raw_differs = false;
    for seed in [1u64, 2, 3, 4, 5] {
        let text = permuted(MODULE, seed, true);
        let tree = konnect_sexp::parse_sexp(&text).unwrap();
        assert_eq!(plan_text_with(&tree, false), base, "seed {seed}");
        raw_differs |= plan_text_with(&tree, true) != base;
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

// ─── #4: via room before the pours (board-run N5) ───────────────────────────

/// A tree without the zones of `nets` (the planes not poured yet).
fn without_zones(tree: &konnect_sexp::SexpNode, nets: &[&str]) -> konnect_sexp::SexpNode {
    let mut out = tree.clone();
    if let konnect_sexp::SexpNode::List(items) = &mut out {
        items.retain(|i| {
            i.head() != Some("zone") || i.find("keepout").is_some() || !i.find("net").and_then(konnect_sexp::net::net_name).is_some_and(|n| nets.contains(&n))
        });
    }
    out
}

fn role_plane_intent() -> crate::tools::design_intent::DesignIntent {
    let mut intent = crate::tools::pass32_tests::via_room_intent();
    intent.nets.insert("GND".into(), serde_json::from_value(json!({"role": "plane", "plane_layers": ["In1.Cu"]})).unwrap());
    intent.nets.insert("+3V3".into(), serde_json::from_value(json!({"role": "plane", "plane_layers": ["In2.Cu"]})).unwrap());
    intent
}

/// #4 unit: with no pour yet the intent's plane roles give the via room its
/// planes, and the plan is the one the poured board gets (Pass 32's window
/// test: C1 is kept off U1.2's only via site).
#[test]
fn the_via_room_is_checked_before_the_pours_from_the_intent_roles() {
    use crate::tools::design_intent::plan_ties_with;
    use crate::tools::fanout::{FanoutOptions, ViaRoom};
    let poured = konnect_sexp::parse_sexp(&crate::tools::pass32_tests::via_room_board()).unwrap();
    let bare = without_zones(&poured, &["GND", "+3V3"]);
    let intent = role_plane_intent();
    let options = |_: &str| FanoutOptions::default();
    // f4068cc: no pour, no check ("no plane nets on the board").
    let room = ViaRoom::new(&bare, &intent, &options).expect("the intent's plane roles make the via room checkable");
    assert!(room.planes_note.contains("no plane pour yet") && room.planes_note.contains("GND on In1.Cu"), "{}", room.planes_note);
    let real = ViaRoom::new(&poured, &intent, &options).unwrap();
    let (a, _) = plan_ties_with(&bare, &intent, 0.2, Some(&room));
    let (b, _) = plan_ties_with(&poured, &intent, 0.2, Some(&real));
    assert_eq!((a[0].x, a[0].y, a[0].rotation), (b[0].x, b[0].y, b[0].rotation), "{a:?} vs {b:?}");
    assert!(a[0].via_room.as_ref().unwrap()["checked"].as_u64().unwrap() > 1, "the check bound: {a:?}");
    // No role and no pour: still not checkable, and the planner says why.
    let mut none = intent.clone();
    none.nets.clear();
    assert!(ViaRoom::new(&bare, &none, &options).is_none());
}

/// #4 served: `via_room.checked` is true on a board with no pours, with the
/// planes it used named.
#[tokio::test]
async fn plan_tie_placement_checks_the_via_room_before_the_pours_through_the_served_tool() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let bare = without_zones(&konnect_sexp::parse_sexp(&crate::tools::pass32_tests::via_room_board()).unwrap(), &["GND", "+3V3"]);
    std::fs::write(&board, crate::tools::pass32_tests::sexp_text(&bare)).unwrap();
    std::fs::write(board.with_extension("kicad_pro"), "{}").unwrap();
    std::fs::write(dir.path().join("t.intent.json"), serde_json::to_string(&role_plane_intent()).unwrap()).unwrap();
    let h = handler().await;
    let r = call(&h, 1, "plan_tie_placement", json!({"project": board.with_extension("kicad_pro")})).await;
    assert_eq!(r["via_room"]["checked"], true, "{}", r["via_room"]);
    assert!(r["via_room"]["planes"].as_str().unwrap().contains("no plane pour yet"), "{}", r["via_room"]);
    assert_eq!(r["detail"][0]["via_room"]["ok"], true, "{}", r["detail"]);
}

/// #4 chained (module): plan the ties before the pours (planes stripped,
/// caps parked), apply, pour (the fixture's own zones), fan out: no plane
/// pad without a site, and plane_status names the same plane nets the via
/// room used.
#[test]
fn ties_planned_before_the_pours_keep_the_fanouts_room_after_them() {
    use crate::tools::design_intent::plan_ties_with;
    use crate::tools::fanout::{plan_with_judge, tree_with_footprint_at, FanoutOptions, LowInductance, ViaRoom};
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let mut poured = konnect_sexp::parse_sexp(MODULE).unwrap();
    for n in [9, 10] {
        poured = tree_with_footprint_at(&poured, &format!("C{n}"), 131.0 + 3.0 * (n % 5) as f64, 100.0, 0.0);
    }
    let mut bare = without_zones(&poured, &["GND", "+3V3"]);
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let options = move |net: &str| FanoutOptions { via_size_mm: 0.45, via_drill_mm: 0.3, ..classes(net) };
    let room = ViaRoom::new(&bare, &intent, &options).expect("checked before the pours");
    let mut placed = 0;
    for _ in 0..2 {
        let (plans, _) = plan_ties_with(&bare, &intent, 0.2, Some(&room));
        if plans.is_empty() {
            break;
        }
        for p in &plans {
            assert_eq!(p.via_room.as_ref().map(|v| v["ok"].clone()), Some(json!(true)), "{p:?}");
            bare = tree_with_footprint_at(&bare, &p.reference, p.x, p.y, p.rotation);
            poured = tree_with_footprint_at(&poured, &p.reference, p.x, p.y, p.rotation);
            placed += 1;
        }
    }
    assert!(placed >= 2, "C9 and C10 placed");
    let nets = crate::tools::plane_status::PlaneNets::read(&poured, &intent).fanout_nets();
    let mut room_nets = room.nets.clone();
    room_nets.sort();
    let mut sorted = nets.clone();
    sorted.sort();
    assert_eq!(room_nets, sorted, "the via room's plane nets are plane_status's");
    let (plan, _) = plan_with_judge(&poured, &nets, &options, false, &LowInductance::default(), &intent);
    let no_site: Vec<&String> = plan.pads.iter().filter(|d| d.action == "no_site").map(|d| &d.pad).collect();
    assert!(no_site.is_empty(), "{no_site:?}");
}

// ─── #5: reserved corridors (board-run N7) ──────────────────────────────────

/// The module build's fixed +5V trunk paths (`build.py` `p5v_routes`, the
/// paths that name no tie-planned part), from the board's pads, in
/// route_path's routes shape.
fn module_trunk(tree: &konnect_sexp::SexpNode) -> Value {
    let pads = crate::tools::fanout::copper_pads(tree);
    let at = |r: &str, n: &str| pads.iter().find(|p| p.reference == r && p.number == n).map(|p| p.center).unwrap();
    let ((xj, yj), (xu, yu), (x4, y4)) = (at("J5", "1"), at("U3", "1"), at("U3", "4"));
    let r3 = |v: f64| (v * 1000.0).round() / 1000.0;
    let yr = r3(y4 - 1.05);
    let xm = r3((x4 + xu) / 2.0 - 0.12);
    json!([{"net": "+5V", "width": 0.2, "paths": [
        {"layer": "B.Cu", "points": [{"ref": "J5", "pad": "1"}, {"x": xj + 1.0, "y": yj}, {"x": r3(xj + 1.0 + (yr - yj)), "y": yr},
            {"x": r3(xm - 0.48), "y": yr}, {"x": xm, "y": r3(yr + 0.48)}, {"x": xm, "y": r3(y4 + 0.27)}, {"x": r3(xm + 0.32), "y": r3(yu - 1.14)},
            {"x": xu, "y": r3(yu - 1.14)}, {"ref": "U3", "pad": "1"}]},
        {"layer": "B.Cu", "points": [{"ref": "U3", "pad": "1"}, {"ref": "C1", "pad": "1"}]},
        {"layer": "B.Cu", "points": [{"ref": "U3", "pad": "1"}, {"ref": "C2", "pad": "1"}]}]}])
}

/// The closest a planned pad of another net comes to a corridor, minus the
/// corridor's half width (pad edge to track edge).
fn nearest_to_corridors(tree: &konnect_sexp::SexpNode, corridors: &[crate::tools::design_intent::Corridor], refs: &[&str]) -> f64 {
    let pads = crate::tools::fanout::copper_pads(tree);
    let mut best = f64::INFINITY;
    for p in pads.iter().filter(|p| refs.contains(&p.reference.as_str())) {
        for c in corridors.iter().filter(|c| c.layer == p.layer && p.net.as_deref() != Some(c.net.as_str())) {
            best = best.min(crate::tools::fanout::polygon_distance(&[c.a, c.b], &p.outline) - c.half_width);
        }
    }
    best
}

/// #5 unit (module): with C2, C3, C4, C9 and C10 parked, the planner keeps
/// every planned pad of another net the clearance from the build's fixed
/// +5V trunk when the trunk is reserved; the path naming C2 (a part this
/// plan places) is skipped and reported.
#[test]
fn the_tie_planner_keeps_reserved_hand_route_corridors_clear() {
    use crate::tools::design_intent::{plan_ties_reserved, reserved_corridors, tie_parts_to_place};
    use crate::tools::fanout::tree_with_footprint_at;
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let mut tree = konnect_sexp::parse_sexp(MODULE).unwrap();
    for (k, r) in ["C2", "C3", "C4", "C9", "C10"].iter().enumerate() {
        tree = tree_with_footprint_at(&tree, r, 135.0 + 3.0 * k as f64, 100.0, 0.0);
    }
    let moving = tie_parts_to_place(&tree, &intent);
    assert!(["C2", "C3", "C4"].iter().all(|r| moving.contains(*r)), "{moving:?}");
    let (corridors, skipped) = reserved_corridors(&module_trunk(&tree), &tree, &moving, &|_| 0.2, &|_| 0.2).unwrap();
    assert_eq!(skipped.len(), 1, "the U3.1 → C2.1 leg follows C2: {skipped:?}");
    assert_eq!(skipped[0]["leg"], json!(["U3.1", "C2.1"]), "{skipped:?}");
    let place = |reserved: &[crate::tools::design_intent::Corridor]| {
        let mut t = tree.clone();
        for _ in 0..2 {
            let (plans, _) = plan_ties_reserved(&t, &intent, 0.2, None, reserved, &|_| 0.2);
            if plans.is_empty() {
                break;
            }
            for p in &plans {
                t = tree_with_footprint_at(&t, &p.reference, p.x, p.y, p.rotation);
            }
        }
        t
    };
    let refs = ["C2", "C3", "C4", "C9", "C10"];
    let with = place(&corridors);
    let gap = nearest_to_corridors(&with, &corridors, &refs);
    assert!(gap >= 0.2 - 1e-6, "a planned pad is {gap:.3} mm from the reserved trunk");
    let without = place(&[]);
    let gap0 = nearest_to_corridors(&without, &corridors, &refs);
    assert!(gap0 < 0.2, "without the reservation the planner crowds the trunk (board-run N7); gap {gap0:.3}");
}

/// #5 served: `reserved_routes` passes the schema, a bad entry is refused,
/// and the reply reports the corridors and the skipped paths.
#[tokio::test]
async fn plan_tie_placement_takes_reserved_routes_through_the_served_tool() {
    use crate::tools::fanout::tree_with_footprint_at;
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let mut tree = konnect_sexp::parse_sexp(MODULE).unwrap();
    for (k, r) in ["C2", "C3", "C4"].iter().enumerate() {
        tree = tree_with_footprint_at(&tree, r, 135.0 + 3.0 * k as f64, 100.0, 0.0);
    }
    std::fs::write(&path, crate::tools::pass32_tests::sexp_text(&tree)).unwrap();
    let h = handler().await;
    let pro = path.with_extension("kicad_pro");
    let r = call(&h, 1, "plan_tie_placement", json!({"project": pro, "via_size": 0.45, "reserved_routes": module_trunk(&tree)})).await;
    assert!(r["reserved"]["segments"].as_u64().unwrap() >= 9, "{}", r["reserved"]);
    assert_eq!(r["reserved"]["skipped"].as_array().unwrap().len(), 1, "{}", r["reserved"]);
    let bad = raw(&h, 2, "plan_tie_placement", json!({"project": pro, "reserved_routes": [{"net": "+5V", "paths": [{"layer": "B.Cu", "points": [{"ref": "Q99", "pad": "1"}, {"x": 1, "y": 1}]}]}]})).await;
    assert_eq!(bad["isError"], true, "{bad}");
    let wrong = raw(&h, 3, "plan_tie_placement", json!({"project": pro, "reserved_routes": "trunk"})).await;
    assert_eq!(wrong["isError"], true, "{wrong}");
}

// ─── #2 and #3: tiebreak ladder and lone-net advice (N4, N6, L-b, L-e) ──────

const HEAD2: &str = "(kicad_pcb (version 20260206) (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal)) (gr_rect (start 0 0) (end 30 40) (layer \"Edge.Cuts\"))";

fn part2(r: &str, x: f64, y: f64, nets: &[&str]) -> String {
    let pads: String = nets.iter().enumerate().map(|(i, n)| format!("(pad \"{}\" smd rect (at 0 {}) (size 0.8 0.8) (layers \"F.Cu\") (net \"{n}\"))", i + 1, 2 * i)).collect::<Vec<_>>().join(" ");
    format!("(footprint \"P\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") {pads})")
}

fn seg2(id: u32, (x1, y1): (f64, f64), (x2, y2): (f64, f64), net: &str, locked: bool, width: f64) -> String {
    format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width {width}) {}(layer \"F.Cu\") (net \"{net}\") (uuid \"00000000-0000-4000-8000-{id:012}\"))", if locked { "(locked yes) " } else { "" })
}

/// Board L: five open nets, one per advice category. +5V (supply, open);
/// VBUS (supply; a locked stub of autorouted copper); /S (a locked stub
/// that an import routed: lock_routing's, with neighbour /S2 on R5/R6);
/// /H (a locked hand-route stub, never imported); /L (nothing at all).
fn board_l(extra: &str) -> String {
    [
        HEAD2.to_string(),
        part2("R1", 5.0, 3.0, &["+5V"]),
        part2("R2", 25.0, 3.0, &["+5V"]),
        part2("R3", 5.0, 9.0, &["VBUS"]),
        part2("R4", 25.0, 9.0, &["VBUS"]),
        part2("R5", 5.0, 15.0, &["/S", "/S2"]),
        part2("R6", 25.0, 15.0, &["/S", "/S2"]),
        part2("R7", 5.0, 23.0, &["/H"]),
        part2("R8", 25.0, 23.0, &["/H"]),
        part2("R9", 5.0, 30.0, &["/L"]),
        part2("R10", 25.0, 30.0, &["/L"]),
        seg2(1, (5.0, 9.0), (10.0, 9.0), "VBUS", true, 0.25),
        seg2(2, (5.0, 15.0), (10.0, 15.0), "/S", true, 0.25),
        seg2(3, (5.0, 17.0), (25.0, 17.0), "/S2", false, 0.25),
        seg2(4, (5.0, 23.0), (10.0, 23.0), "/H", true, 0.25),
        extra.to_string(),
    ]
    .join(" ")
        + ")"
}

/// Log an import (as apply_specctra_ses does) that left this board.
/// Board L's import, logged as apply_specctra_ses logs it, with its
/// before-import checkpoint: the board before the import had neither the
/// VBUS stub nor the /S stub (the import created them; lock_routing then
/// locked them), so their locks are lock_routing's (review M3b).
fn log_board_l_import(board: &Path) {
    use crate::tools::route_log::{append, sha256_hex, Event};
    let before = board_l("").replace(&seg2(1, (5.0, 9.0), (10.0, 9.0), "VBUS", true, 0.25), "").replace(&seg2(2, (5.0, 15.0), (10.0, 15.0), "/S", true, 0.25), "");
    let id = crate::tools::board_history::write_checkpoint(board, &before, "before-import", "test").unwrap();
    let sha = sha256_hex(&std::fs::read_to_string(board).unwrap());
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    append(board, Event { kind: "import".into(), nets: s(&["VBUS", "/S", "/S2"]), open_nets: s(&["+5V", "VBUS", "/S", "/H", "/L"]), board_sha256: Some(sha), before_sha256: Some(sha256_hex(&before)), checkpoint: Some(id), ..Event::default() }).unwrap();
}

fn log_import(board: &Path, nets: &[&str], open: &[&str]) {
    use crate::tools::route_log::{append, sha256_hex, Event};
    let sha = sha256_hex(&std::fs::read_to_string(board).unwrap());
    append(board, Event { kind: "import".into(), nets: nets.iter().map(|s| s.to_string()).collect(), open_nets: open.iter().map(|s| s.to_string()).collect(), board_sha256: Some(sha), ..Event::default() }).unwrap();
}

fn action<'a>(p: &'a Value, name: &str) -> Option<&'a Value> {
    p["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == name)
}

fn hand_rows(p: &Value) -> Vec<(String, String)> {
    p["needs_action"].as_array().unwrap().iter().filter(|a| a["action"] == "route_by_hand").flat_map(|a| a["airwires"].as_array().unwrap().iter().map(|w| (w["net"].as_str().unwrap().to_string(), w["why"].as_str().unwrap_or("").to_string()))).collect()
}

/// #3 served: every net an import left open gets exactly one decision,
/// by category; supply nets are not "fine, no action" (eth +5V, /VDDA) nor
/// "pair, USB or locked" (eth +5V, module VBUS); locked copper an import
/// routed is lock_routing's and gets ripped with its neighbours; a fine
/// verdict carries no tiebreak.
#[tokio::test]
async fn every_net_an_import_left_open_gets_its_own_action_through_the_served_tool() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("L.kicad_pcb");
    std::fs::write(&board, board_l("")).unwrap();
    std::fs::write(dir.path().join("L.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    let p0 = call(&h, 1, "check_routability", args.clone()).await;
    assert_eq!(p0["verdict"], "fine");
    log_board_l_import(&board);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert!(p1["tiebreak"].is_null(), "no tiebreak on a fine verdict (review L-e): {}", p1["tiebreak"]);
    let power = action(&p1, "route_power_by_hand").unwrap_or_else(|| panic!("{}", p1["needs_action"]));
    let pn: Vec<&str> = power["airwires"].as_array().unwrap().iter().map(|w| w["net"].as_str().unwrap()).collect();
    assert_eq!(pn, ["+5V", "VBUS"], "{power}");
    assert!(power["airwires"].as_array().unwrap().iter().all(|w| w["width_mm"].as_f64().is_some_and(|v| v > 0.0)), "{power}");
    let rwn = action(&p1, "route_with_neighbours").unwrap_or_else(|| panic!("{}", p1["needs_action"]));
    assert_eq!(rwn["net"], "/S");
    assert_eq!(rwn["rip_up_args"]["include_locked"], true, "{rwn}");
    assert_eq!(rwn["rip_up_args"]["nets"], json!(["/S", "/S2"]), "{rwn}");
    let hand = hand_rows(&p1);
    assert_eq!(hand, vec![("/H".to_string(), "hand_route_locked".to_string()), ("/L".to_string(), "no_neighbour_no_fence".to_string())], "{}", p1["needs_action"]);
    // Every open net named exactly once.
    let mut named: Vec<String> = hand.iter().map(|(n, _)| n.clone()).collect();
    named.extend(pn.iter().map(|s| s.to_string()));
    named.push("/S".into());
    named.sort();
    assert_eq!(named, ["+5V", "/H", "/L", "/S", "VBUS"]);
    assert!(!p1["recommendation"].as_str().unwrap().contains("pair, USB or locked"));
}

/// #3 chained: follow route_power_by_hand (a track at width_mm between the
/// airwire's ends, as route_path would lay it) and route_by_hand; the open
/// set shrinks by exactly those nets, and the next pre-check names nothing
/// for them.
#[tokio::test]
async fn following_the_lone_advice_closes_those_nets() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("L.kicad_pcb");
    std::fs::write(&board, board_l("")).unwrap();
    std::fs::write(dir.path().join("L.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_board_l_import(&board);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    let open1: Vec<String> = p1["rip_up_state"]["open_nets"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    let mut tracks = String::new();
    let mut id = 100;
    let mut follow = |rows: &Value, width: Option<f64>| {
        for w in rows.as_array().unwrap() {
            let a = (w["from"]["at"][0].as_f64().unwrap(), w["from"]["at"][1].as_f64().unwrap());
            let b = (w["to"]["at"][0].as_f64().unwrap(), w["to"]["at"][1].as_f64().unwrap());
            tracks += &seg2(id, a, b, w["net"].as_str().unwrap(), true, width.or(w["width_mm"].as_f64()).unwrap_or(0.25));
            id += 1;
        }
    };
    follow(&action(&p1, "route_power_by_hand").unwrap()["airwires"], None);
    follow(&action(&p1, "route_by_hand").unwrap()["airwires"], Some(0.25));
    std::fs::write(&board, board_l(&tracks)).unwrap();
    let p2 = call(&h, 3, "check_routability", args).await;
    let open2: Vec<String> = p2["rip_up_state"]["open_nets"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert!(open2.len() < open1.len(), "the open set shrinks: {open1:?} → {open2:?}");
    assert_eq!(open2, ["/S"], "only the net whose advice was a grouped pass is left: {open2:?}");
}

/// Board X: /P and /P2 share R1/R2 and both cross /Q (K/E 0.67: tight).
fn board_x() -> String {
    [HEAD2.to_string(), part2("R1", 5.0, 5.0, &["/P", "/P2"]), part2("R2", 25.0, 25.0, &["/P", "/P2"]), part2("R3", 5.0, 27.0, &["/Q"]), part2("R4", 25.0, 3.0, &["/Q"])].join(" ") + ")"
}

/// #2 served and chained (board-run N4): the tiebreak is followed through
/// imports that route nothing. It escalates (plain, then the lone group
/// with its rip-up first) and then stops with tiebreak_exhausted and a
/// hand-route action; the same tiebreak is never offered twice. At f4068cc
/// the plain group came back unchanged every time.
#[tokio::test]
async fn the_tiebreak_escalates_and_then_stops_through_the_served_tool() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    std::fs::write(&board, board_x()).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    let mut seen: Vec<Value> = Vec::new();
    let mut last = Value::Null;
    for round in 0..4 {
        let p = call(&h, 10 + round, "check_routability", args.clone()).await;
        assert_eq!(p["verdict"], "tight", "{}", p["reasons"]);
        if !p["tiebreak"].is_null() {
            let key = json!({"kind": p["tiebreak"]["kind"], "nets": p["tiebreak"]["nets"]});
            assert!(!seen.contains(&key), "round {round}: the same tiebreak again: {key}");
            seen.push(key);
        }
        last = p;
        // Follow it: a grouped pass that routes nothing.
        log_import(&board, &[], &["/P", "/P2", "/Q"]);
    }
    assert_eq!(seen[0]["kind"], "plain", "{seen:?}");
    assert_eq!(seen[1]["kind"], "neighbours", "{seen:?}");
    assert_eq!(seen.len(), 2, "then it stops: {seen:?}");
    assert!(last["tiebreak"].is_null() && last["tiebreak_exhausted"]["nets"] == json!(["/P", "/P2", "/Q"]), "{}", last["tiebreak_exhausted"]);
    let hand: Vec<String> = hand_rows(&last).into_iter().map(|(n, _)| n).collect();
    assert_eq!(hand, ["/P", "/P2", "/Q"], "{}", last["needs_action"]);
    assert!(action(&last, "route_with_neighbours").is_none(), "the tried group is not re-offered in needs_action either");
}

/// #2 unit (L-e): the lone group as a tiebreak carries its rip-up as data.
#[tokio::test]
async fn the_neighbours_tiebreak_carries_its_rip_up_first() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    std::fs::write(&board, board_x()).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_import(&board, &[], &["/P", "/P2", "/Q"]);
    let p = call(&h, 2, "check_routability", args).await;
    let t = &p["tiebreak"];
    assert_eq!(t["kind"], "neighbours", "{t}");
    assert_eq!(t["rip_up"]["tool"], "rip_up_nets");
    assert_eq!(t["rip_up"]["args"]["nets"], json!(["/P", "/P2"]));
    assert_eq!(t["steps"][0].as_str().unwrap().split(' ').next(), Some("rip_up_nets"));
    assert_eq!(t["nets"], t["export_args"]["nets"]);
    assert!(p["recommendation"].as_str().unwrap().contains("rip up /P, /P2 first"), "{}", p["recommendation"]);
}

// ─── #7: Pass 32 final-check items ──────────────────────────────────────────

/// N1: a tie no scanned place can meet (limit 0.05 mm: every place within
/// it overlaps U1's courtyard) is reported `not_met` with what crowds it,
/// never `stretched` "the via room wins" (eth C40 at f4068cc).
#[test]
fn a_tie_no_place_can_meet_is_not_met_not_stretched() {
    use crate::tools::design_intent::plan_ties_with;
    use crate::tools::fanout::{FanoutOptions, ViaRoom};
    let tree = konnect_sexp::parse_sexp(&crate::tools::pass32_tests::via_room_board()).unwrap();
    let mut intent = crate::tools::pass32_tests::via_room_intent();
    intent.ties[0].max_mm = Some(0.05);
    let options = |_: &str| FanoutOptions::default();
    let room = ViaRoom::new(&tree, &intent, &options).unwrap();
    let (with, _) = plan_ties_with(&tree, &intent, 0.2, Some(&room));
    let q = &with[0];
    assert!(!q.meets, "{q:?}");
    assert!(q.stretched.is_none(), "no tie-meeting place was refused for room, so the via room did not win: {q:?}");
    let nm = q.not_met.as_ref().unwrap_or_else(|| panic!("{q:?}"));
    assert!(nm["why"].as_str().unwrap().contains("no place within the limit"), "{nm}");
    assert!(nm["crowded_by"].is_array());
    assert_eq!(q.via_room.as_ref().unwrap()["meeting_places_refused"], 0, "{q:?}");
    // Without the via room the same: not met, not stretched.
    let (plain, _) = crate::tools::design_intent::plan_ties(&tree, &intent, 0.2);
    assert!(plain[0].stretched.is_none() && plain[0].not_met.is_some(), "{:?}", plain[0]);
}

/// N1 (the 12-place cap): with every tie-meeting place over U1.2's only
/// via site, the via room wins and the tie is stretched; the note says how
/// many tie-meeting places were checked, of how many there are.
#[test]
fn the_via_room_note_counts_the_places_it_refused() {
    use crate::tools::design_intent::plan_ties_with;
    use crate::tools::fanout::{FanoutOptions, ViaRoom};
    let tree = konnect_sexp::parse_sexp(&d3_board()).unwrap();
    let mut intent = crate::tools::pass32_tests::via_room_intent();
    intent.ties[0].max_mm = Some(1.0);
    let options = |_: &str| FanoutOptions::default();
    let room = ViaRoom::new(&tree, &intent, &options).unwrap();
    let (with, _) = plan_ties_with(&tree, &intent, 0.2, Some(&room));
    let q = &with[0];
    let n = q.via_room.as_ref().unwrap()["meeting_places_refused"].as_u64().unwrap();
    assert!(n == 12 && q.stretched.is_some() && q.not_met.is_none(), "{q:?}");
    let note = q.via_room.as_ref().unwrap()["note"].as_str().unwrap();
    assert!(note.contains("none of the 12 best of") && !note.contains("none of the 12 best of 12 "), "the cap is named, with the larger total: {note}");
    // At 0.45 mm no place meets the tie (the blockers crowd U1.2; the
    // nearest is 0.59 mm): not_met names them, nothing is "stretched".
    intent.ties[0].max_mm = Some(0.45);
    let room = ViaRoom::new(&tree, &intent, &options).unwrap();
    let (tight, _) = plan_ties_with(&tree, &intent, 0.2, Some(&room));
    assert!(tight[0].stretched.is_none(), "{:?}", tight[0]);
    assert_eq!(tight[0].not_met.as_ref().unwrap()["crowded_by"], json!(["B1", "B2"]), "{:?}", tight[0]);
}

/// The window board with two pad-less blocker parts north and south of
/// U1.2, so every place that meets a tight tie covers window E (U1.2's only
/// via site): the via room must win there (user decision D3).
pub(crate) fn d3_board() -> String {
    let b = crate::tools::pass32_tests::via_room_board();
    let blocker = |r: &str, y0: f64, y1: f64| format!("(footprint \"B\" (layer \"F.Cu\") (at 16 15) (property \"Reference\" \"{r}\") (fp_rect (start -0.7 {y0}) (end 0.7 {y1}) (layer \"F.CrtYd\") (width 0.05)))");
    let cut = b.rfind(')').unwrap();
    format!("{} {} {})", &b[..cut], blocker("B1", -2.5, -0.45), blocker("B2", 0.45, 3.0))
}

/// Review L-c2 (M4 scope parity): a plane pad near the candidate that has
/// no site with or without the part (U9.1, inside the via keep-out north of
/// U1) is not "starved" by it: the candidate and its baseline are planned
/// on the same scope, so the difference is the part's doing only.
#[test]
fn a_pad_with_no_site_either_way_does_not_refuse_a_place() {
    use crate::tools::design_intent::plan_ties_with;
    use crate::tools::fanout::{tree_with_footprint_at, FanoutOptions, ViaRoom};
    let b = crate::tools::pass32_tests::via_room_board();
    let cut = b.rfind(')').unwrap();
    let boxed = "(footprint \"P\" (layer \"F.Cu\") (at 17 13) (property \"Reference\" \"U9\") (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"+3V3\")))";
    let tree = konnect_sexp::parse_sexp(&format!("{} {boxed})", &b[..cut])).unwrap();
    let intent = crate::tools::pass32_tests::via_room_intent();
    let options = |_: &str| FanoutOptions::default();
    let room = ViaRoom::new(&tree, &intent, &options).unwrap();
    let away = crate::tools::fanout::tree_without_footprint(&tree, "C1");
    assert!(room.no_site(&away, (0.0, 0.0, 30.0, 30.0)).contains("U9.1"), "U9.1 has no site without C1");
    let (with, _) = plan_ties_with(&tree, &intent, 0.2, Some(&room));
    let q = &with[0];
    assert!(q.meets && q.via_room.as_ref().unwrap()["ok"] == true, "{q:?}");
    let placed = tree_with_footprint_at(&tree, "C1", q.x, q.y, q.rotation);
    let starved: Vec<String> = room.no_site(&placed, (0.0, 0.0, 30.0, 30.0)).into_iter().filter(|p| p != "U9.1").collect();
    assert!(starved.is_empty(), "{starved:?}");
}

/// The cross-tool chain (Pass 34): module, planes not poured, C2/C3/C4/C9/
/// C10 parked, the build's fixed +5V trunk reserved. Tie planner (via room
/// from the intent roles, trunk kept clear) → pour (the fixture's zones) →
/// fan-out with the board's hole-to-hole rule → pre-check. Every tie is met,
/// no planned pad touches the trunk, every plane pad gets a via that keeps
/// the hole gap, and the pre-check sees no open plane pad and the same
/// plane nets as the via room and the fan-out.
#[test]
fn tie_planner_reserved_trunk_fanout_and_precheck_agree_on_the_module() {
    use crate::tools::design_intent::{check_board_json, plan_ties_reserved, reserved_corridors, tie_parts_to_place};
    use crate::tools::fanout::{board_with_plan, hole_rules_for_board, plan_with_judge, tree_with_footprint_at, FanoutOptions, LowInductance, ViaRoom};
    use crate::tools::routability::{analyse, mst_airwires, BoardModel, NetRules, Options, DEFAULT_LAYOUT_EFFICIENCY};
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let mut poured = konnect_sexp::parse_sexp(MODULE).unwrap();
    for (k, r) in ["C2", "C3", "C4", "C9", "C10"].iter().enumerate() {
        poured = tree_with_footprint_at(&poured, r, 135.0 + 3.0 * k as f64, 100.0, 0.0);
    }
    let mut bare = without_zones(&poured, &["GND", "+3V3"]);
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let options = move |net: &str| FanoutOptions { via_size_mm: 0.45, via_drill_mm: 0.3, ..classes(net) };
    let mut room = ViaRoom::new(&bare, &intent, &options).unwrap();
    room.li.pad_hole_gap = hole_rules_for_board(&path);
    let moving = tie_parts_to_place(&bare, &intent);
    let (corridors, _) = reserved_corridors(&module_trunk(&bare), &bare, &moving, &|_| 0.2, &|_| 0.2).unwrap();
    for _ in 0..2 {
        let (plans, _) = plan_ties_reserved(&bare, &intent, 0.2, Some(&room), &corridors, &|_| 0.2);
        if plans.is_empty() {
            break;
        }
        for p in &plans {
            bare = tree_with_footprint_at(&bare, &p.reference, p.x, p.y, p.rotation);
            poured = tree_with_footprint_at(&poured, &p.reference, p.x, p.y, p.rotation);
        }
    }
    let text = crate::tools::pass32_tests::sexp_text(&poured);
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let ties: Vec<Value> = check_board_json(&tree, &intent).into_iter().filter(|c| c["kind"] == "tie").collect();
    assert!(ties.iter().all(|c| c["status"] == "pass"), "{:?}", ties.iter().filter(|c| c["status"] != "pass").collect::<Vec<_>>());
    assert!(nearest_to_corridors(&tree, &corridors, &["C2", "C3", "C4", "C9", "C10"]) >= 0.2 - 1e-6);
    let nets = crate::tools::plane_status::PlaneNets::read(&tree, &intent).fanout_nets();
    let li = LowInductance { pad_hole_gap: hole_rules_for_board(&path), ..LowInductance::default() };
    let (plan, _) = plan_with_judge(&tree, &nets, &options, false, &li, &intent);
    let no_site: Vec<&String> = plan.pads.iter().filter(|d| d.action == "no_site").map(|d| &d.pad).collect();
    assert!(no_site.is_empty(), "{no_site:?}");
    let fanned = konnect_sexp::parse_sexp(&board_with_plan(&text, &plan)).unwrap();
    let model = BoardModel::read_with_intent(&crate::tools::canonical::canonical_board(&fanned), &intent);
    let rules = NetRules::for_board(&path).unwrap();
    let opts = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: false, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() };
    let pre: Value = analyse(&model, &rules, &mst_airwires(&model), None, &opts).unwrap();
    let actions: Vec<&str> = pre["needs_action"].as_array().unwrap().iter().filter_map(|a| a["action"].as_str()).collect();
    assert!(!actions.contains(&"fan_out_plane_pads"), "{actions:?}");
    let mut a = room.nets.clone();
    a.sort();
    let mut b = crate::tools::plane_status::PlaneNets::read(&fanned, &intent).fanout_nets();
    b.sort();
    assert_eq!(a, b, "via room, fan-out and pre-check share the plane nets");
}

// ─── Review fixes M1–M3 (agreed decision 2026-11-28 row 2) ─────────────────

/// Board X with /P2 copper the neighbours rung must rip, and a far hole H1.
fn board_xc(p2_copper: bool, hole_x: f64) -> String {
    let mut parts = vec![
        HEAD2.to_string(),
        part2("R1", 5.0, 5.0, &["/P", "/P2"]),
        part2("R2", 25.0, 25.0, &["/P", "/P2"]),
        part2("R3", 5.0, 27.0, &["/Q"]),
        part2("R4", 25.0, 3.0, &["/Q"]),
        format!("(footprint \"H\" (layer \"F.Cu\") (at {hole_x} 38) (property \"Reference\" \"H1\") (pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\")))"),
    ];
    if p2_copper {
        parts.push(seg2(9, (5.0, 7.0), (12.0, 7.0), "/P2", false, 0.25));
    }
    parts.join(" ") + ")"
}

fn log_kind(board: &Path, kind: &str, nets: &[&str], open: &[&str], tool: Option<&str>) {
    use crate::tools::route_log::{append, sha256_hex, Event};
    let sha = sha256_hex(&std::fs::read_to_string(board).unwrap());
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    append(board, Event { kind: kind.into(), tool: tool.map(str::to_string), nets: s(nets), open_nets: s(open), board_sha256: Some(sha), ..Event::default() }).unwrap();
}

/// M3 (agreed row 2, item 1): a neighbours rung whose rip set has copper is
/// not tried by an import that ran without its rip-up: the rung stays
/// offered (and the ladder is not exhausted). Its in-progress state after
/// the rip-up is reported with the remaining steps.
#[tokio::test]
async fn a_rung_whose_rip_up_did_not_run_is_not_tried_and_a_half_run_rung_is_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    std::fs::write(&board, board_xc(true, 2.0)).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    assert_eq!(call(&h, 1, "check_routability", args.clone()).await["tiebreak"]["kind"], "plain");
    log_kind(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    // The grouped pass ran without the rip-up (nothing deleted): no try.
    log_kind(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p2 = call(&h, 3, "check_routability", args.clone()).await;
    assert!(p2["tiebreak_exhausted"].is_null(), "{}", p2["tiebreak_exhausted"]);
    assert_eq!(p2["tiebreak"]["kind"], "neighbours", "{}", p2["tiebreak"]);
    // Now the rip-up (it deletes /P2's segment), and a check before the export.
    std::fs::write(&board, board_xc(false, 2.0)).unwrap();
    log_kind(&board, "rip_up", &["/P2"], &[], None);
    let p3 = call(&h, 4, "check_routability", args.clone()).await;
    assert_eq!((p3["tiebreak"]["kind"].as_str(), p3["tiebreak"]["in_progress"].as_bool()), (Some("neighbours"), Some(true)), "{}", p3["tiebreak"]);
    assert_eq!(p3["tiebreak"]["steps_remaining"][0], "export_specctra_dsn");
    // The import: now the neighbours rung is tried. Its rip-up removed /P2's
    // copper, which is in the plain rung's basis too: the plain job on this
    // board is another one, so it is offered once more (released, said so).
    log_kind(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p4 = call(&h, 5, "check_routability", args.clone()).await;
    assert_eq!(p4["tiebreak"]["kind"], "plain", "{}", p4["tiebreak"]);
    assert!(p4["rip_up_state"]["ladder"]["released"].as_array().unwrap().iter().any(|r| r.as_str().unwrap().starts_with("the plain pass")), "{}", p4["rip_up_state"]["ladder"]);
    // That plain pass fails too: the ladder stops, each rung once per basis.
    log_kind(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p5 = call(&h, 6, "check_routability", args).await;
    assert!(p5["tiebreak"].is_null() && !p5["tiebreak_exhausted"].is_null(), "{} {}", p5["tiebreak"], p5["tiebreak_exhausted"]);
    let mut kinds: Vec<&str> = p5["tiebreak_exhausted"]["tried"].as_array().unwrap().iter().filter_map(|t| t["kind"].as_str()).collect();
    kinds.sort();
    assert_eq!(kinds, ["neighbours", "plain"], "{}", p5["tiebreak_exhausted"]);
}

/// Agreed row 2, item 2: when a neighbour's copper changes, the neighbours
/// rung is released (with the reason) and the plain rung is kept.
#[tokio::test]
async fn a_change_to_the_rip_sets_copper_releases_the_neighbours_rung_only() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    // /P2 is not open here: only /P and /Q are; /P2's route is the neighbour.
    let text = |p2_end: f64| {
        [
            HEAD2.to_string(),
            part2("R1", 5.0, 5.0, &["/P", "/P2"]),
            part2("R2", 25.0, 25.0, &["/P", "/P2"]),
            part2("R3", 5.0, 27.0, &["/Q"]),
            part2("R4", 25.0, 3.0, &["/Q"]),
            seg2(9, (5.0, 7.0), (p2_end, 7.0), "/P2", false, 0.25),
            seg2(10, (p2_end, 7.0), (25.0, 27.0), "/P2", false, 0.25),
        ]
        .join(" ")
            + ")"
    };
    std::fs::write(&board, text(12.0)).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    let p0 = call(&h, 1, "check_routability", args.clone()).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain", "{}", p0["tiebreak"]);
    log_kind(&board, "import", &[], &["/P", "/Q"], None);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    log_kind(&board, "rip_up", &["/P2"], &[], None);
    log_kind(&board, "import", &["/P2"], &["/P", "/Q"], None);
    let p2 = call(&h, 3, "check_routability", args.clone()).await;
    assert!(!p2["tiebreak_exhausted"].is_null(), "both rungs tried: {} {}", p2["tiebreak"], p2["tiebreak_exhausted"]);
    // A hand edit of /P2's route (the neighbour), logged.
    std::fs::write(&board, text(14.0)).unwrap();
    log_kind(&board, "tool", &[], &[], Some("route_path"));
    let p3 = call(&h, 4, "check_routability", args).await;
    let released = p3["rip_up_state"]["ladder"]["released"].as_array().unwrap();
    assert!(released.iter().any(|r| r.as_str().unwrap().starts_with("the neighbours pass")), "{}", p3["rip_up_state"]["ladder"]);
    assert!(!released.iter().any(|r| r.as_str().unwrap().starts_with("the plain pass")), "the plain rung is kept: {}", p3["rip_up_state"]["ladder"]);
    assert_ne!(p3["tiebreak"]["kind"], "plain", "{}", p3["tiebreak"]);
}

/// Review M3b: imports undone by a restore do not make a lock lock_routing's.
#[test]
fn imports_undone_by_a_restore_are_not_in_effect() {
    use crate::tools::route_log::Event;
    use crate::tools::routability::ladder::imports_in_effect;
    let ev = |kind: &str, sha: &str| Event { kind: kind.into(), board_sha256: Some(sha.into()), ..Event::default() };
    let mut imp = ev("import", "B");
    imp.before_sha256 = Some("A".into());
    let events = vec![ev("precheck", "A"), imp, ev("precheck", "B")];
    assert_eq!(imports_in_effect(&events, "B"), vec![1], "the import's result");
    assert!(imports_in_effect(&events, "A").is_empty(), "restored to before the import");
    let mut more = events.clone();
    more.push(ev("tool", "A"));
    assert!(imports_in_effect(&more, "A").is_empty());
    // An import that routed nothing leaves the board as it was: still in effect.
    let same = vec![ev("precheck", "A"), ev("import", "A")];
    assert_eq!(imports_in_effect(&same, "A"), vec![1]);
}

/// Review M4: where the governing minimum allows it (the class width 0.2 mm,
/// no width rule, the board minimum below the pad), the neck goes to the
/// pad's width and says it is possible.
#[tokio::test]
async fn a_neck_the_rules_allow_is_advised_at_the_pads_width() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("N.kicad_pcb");
    let narrow = |r: &str, x: f64| format!("(footprint \"P\" (layer \"F.Cu\") (at {x} 10) (property \"Reference\" \"{r}\") (pad \"1\" smd rect (at 0 0) (size 0.15 1.0) (layers \"F.Cu\") (net \"+5V\")))");
    std::fs::write(&board, format!("{HEAD2} {} {})", narrow("U1", 5.0), narrow("U2", 25.0))).unwrap();
    std::fs::write(dir.path().join("N.intent.json"), r#"{"schema": 1}"#).unwrap();
    std::fs::write(board.with_extension("kicad_pro"), r#"{"board": {"design_settings": {"rules": {"min_track_width": 0.1}}}}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_kind(&board, "import", &[], &["+5V"], None);
    let p = call(&h, 2, "check_routability", args).await;
    let row = &action(&p, "route_power_by_hand").unwrap()["airwires"][0];
    let nd = &row["neck_down"];
    assert_eq!((nd["possible"].as_bool(), nd["to_mm"].as_f64()), (Some(true), Some(0.15)), "{row}");
    assert!(nd["governing_min"]["min_mm"].as_f64().unwrap() <= 0.15 + 1e-9, "{row}");
}

/// Review D-8 / L1 / L2 (agreed row 3): corridor widths follow route_path's
/// resolution (path, route, top level, net class), clearance is the net's
/// rule, and a path naming a moving part keeps its fixed-to-fixed legs.
#[test]
fn reserved_corridors_resolve_width_and_drop_only_the_moving_legs() {
    use crate::tools::design_intent::{reserved_corridors, tie_parts_to_place};
    use crate::tools::fanout::tree_with_footprint_at;
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let tree = tree_with_footprint_at(&konnect_sexp::parse_sexp(MODULE).unwrap(), "C2", 135.0, 100.0, 0.0);
    let moving = tie_parts_to_place(&tree, &intent);
    assert!(moving.contains("C2"));
    // One path J5.1 → (x, y) → U3.1 → C2.1: the last leg goes, the rest stay.
    let pads = crate::tools::fanout::copper_pads(&tree);
    let j5 = pads.iter().find(|p| p.reference == "J5" && p.number == "1").unwrap().center;
    let pts = json!([{"ref": "J5", "pad": "1"}, {"x": j5.0 + 1.0, "y": j5.1}, {"ref": "U3", "pad": "1"}, {"ref": "C2", "pad": "1"}]);
    let class = |_: &str| 0.3;
    let rule = |_: &str| 0.25;
    let (c, sk) = reserved_corridors(&json!([{"net": "+5V", "paths": [{"layer": "B.Cu", "points": pts}]}]), &tree, &moving, &class, &rule).unwrap();
    assert_eq!(c.len(), 2, "the fixed legs J5.1 → waypoint → U3.1 are kept: {c:?}");
    assert_eq!(sk.len(), 1);
    assert!(c.iter().all(|k| (k.half_width - 0.15).abs() < 1e-9 && (k.clearance - 0.25).abs() < 1e-9), "no width: the net class; clearance: the net rule: {c:?}");
    let (c, _) = reserved_corridors(&json!([{"net": "+5V", "width": 0.2, "paths": [{"layer": "B.Cu", "points": pts}]}]), &tree, &moving, &class, &rule).unwrap();
    assert!(c.iter().all(|k| (k.half_width - 0.1).abs() < 1e-9), "the route's width");
    let (c, _) = reserved_corridors(&json!({"width": 0.26, "routes": [{"net": "+5V", "paths": [{"layer": "B.Cu", "width": 0.4, "points": pts}, {"layer": "B.Cu", "points": pts}]}]}), &tree, &moving, &class, &rule).unwrap();
    assert!((c[0].half_width - 0.2).abs() < 1e-9 && (c[2].half_width - 0.13).abs() < 1e-9, "path width first, then the top-level width: {c:?}");
}

/// Review D-8: the refusal note names the blocking nets and their lock
/// state, and the reply names the route_path dry run as the check.
#[tokio::test]
async fn plan_tie_placement_names_what_blocks_and_the_check() {
    use crate::tools::fanout::tree_with_footprint_at;
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let mut tree = konnect_sexp::parse_sexp(MODULE).unwrap();
    for (k, r) in ["C2", "C3", "C4"].iter().enumerate() {
        tree = tree_with_footprint_at(&tree, r, 135.0 + 3.0 * k as f64, 100.0, 0.0);
    }
    std::fs::write(&path, crate::tools::pass32_tests::sexp_text(&tree)).unwrap();
    let h = handler().await;
    let r = call(&h, 1, "plan_tie_placement", json!({"project": path.with_extension("kicad_pro"), "via_size": 0.45, "reserved_routes": module_trunk(&tree)})).await;
    assert!(r["reserved"]["check"].as_str().unwrap().contains("route_path"), "{}", r["reserved"]);
    let note = r["notes"].as_array().unwrap().iter().find(|n| n["status"] == "places_refused_for_copper").unwrap_or_else(|| panic!("{}", r["notes"]));
    assert!(note["blocking"].as_object().unwrap().keys().any(|k| k.starts_with("+5V (reserved)")), "{note}");
    // The {width, routes} form passes the served schema too.
    let o = call(&h, 2, "plan_tie_placement", json!({"project": path.with_extension("kicad_pro"), "via_size": 0.45, "reserved_routes": {"width": 0.2, "routes": module_trunk(&tree)}})).await;
    assert_eq!(o["reserved"]["segments"], r["reserved"]["segments"], "{}", o["reserved"]);
}

/// Review L3: each role plane net gets a virtual plane only on its own
/// layers (stated, else one free plane layer each, said to be assumed);
/// a partial pour gets a virtual plane for the missing net; a 2-layer board
/// is "no inner layer", not "no plane role".
#[test]
fn virtual_planes_are_per_net_cover_partial_pours_and_give_the_right_reason() {
    use crate::tools::fanout::{virtual_plane_zones, FanoutOptions, ViaRoom};
    // The module: no per-net plane_layers, intent plane_layers [In1, In2].
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let bare = without_zones(&konnect_sexp::parse_sexp(MODULE).unwrap(), &["GND", "+3V3"]);
    let (zones, note, nets) = virtual_plane_zones(&bare, &intent).unwrap();
    assert_eq!(zones.len(), 2, "one layer each, not both nets on both layers: {note}");
    assert_eq!(nets, ["GND", "+3V3"]);
    assert!(note.contains("GND on In1.Cu; +3V3 on In2.Cu") && note.contains("assumption"), "{note}");
    // A partial pour: GND poured, +3V3 not.
    let partial = without_zones(&konnect_sexp::parse_sexp(MODULE).unwrap(), &["+3V3"]);
    let (_, note, nets) = virtual_plane_zones(&partial, &intent).unwrap();
    assert_eq!(nets, ["+3V3"], "{note}");
    let options = |_: &str| FanoutOptions::default();
    let room = ViaRoom::new(&partial, &intent, &options).unwrap();
    assert!(room.nets.contains(&"GND".to_string()) && room.nets.contains(&"+3V3".to_string()), "{:?}", room.nets);
    assert!(room.planes_note.contains("the board's plane pours (GND)") && room.planes_note.contains("+3V3"), "{}", room.planes_note);
    // A 2-layer board with a role plane GND: the reason is the layers.
    let two = konnect_sexp::parse_sexp(&format!("{HEAD2} {} {})", part2("R1", 5.0, 5.0, &["GND", "/A"]), part2("R2", 9.0, 5.0, &["GND", "/A"]))).unwrap();
    let mut gi = crate::tools::design_intent::DesignIntent { schema: 1, ..Default::default() };
    gi.nets.insert("GND".into(), serde_json::from_value(json!({"role": "plane", "plane_layers": ["B.Cu"]})).unwrap());
    assert!(ViaRoom::new(&two, &gi, &options).is_none());
    assert!(ViaRoom::why_none(&two, &gi).contains("no inner copper layer"), "{}", ViaRoom::why_none(&two, &gi));
}

/// Review L5: the hole-gap reader follows KiCad's order (the last matching
/// rule governs; Board Setup only where no rule matches, measured with
/// kicad-cli), and `from` names the governing rule.
#[test]
fn the_hole_gap_is_the_governing_rule_in_kicads_order() {
    use crate::tools::fanout::{condition_decided, hole_rules_for_board};
    assert_eq!(condition_decided("A.Type == 'via' && B.Type == 'pad'", "via", "pad"), Some(true));
    assert_eq!(condition_decided("A.Type == 'via' && B.Type == 'via'", "via", "pad"), Some(false));
    assert_eq!(condition_decided("A.Type == 'via' && A.NetName == 'GND'", "via", "pad"), None);
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("b.kicad_pcb");
    std::fs::write(board.with_extension("kicad_pro"), r#"{"board": {"design_settings": {"rules": {"min_hole_to_hole": 0.25}}}}"#).unwrap();
    let rule = |name: &str, cond: &str, min: f64| format!("(rule \"{name}\"\n  (condition \"{cond}\")\n  (constraint hole_to_hole (min {min}mm)))\n");
    // A via/pad rule below the board minimum governs (KiCad: the custom rule wins).
    std::fs::write(board.with_extension("kicad_dru"), format!("(version 1)\n{}", rule("vp", "A.Type == 'via' && B.Type == 'pad'", 0.2))).unwrap();
    let (v, from) = hole_rules_for_board(&board).unwrap();
    assert!((v - 0.2).abs() < 1e-9 && from.contains("'vp'"), "{v} {from}");
    // A later general rule overrides an earlier specific one: the last wins.
    std::fs::write(board.with_extension("kicad_dru"), format!("(version 1)\n{}{}", rule("vp", "A.Type == 'via' && B.Type == 'pad'", 0.45), rule("any", "", 0.3))).unwrap();
    let (v, from) = hole_rules_for_board(&board).unwrap();
    assert!((v - 0.3).abs() < 1e-9 && from.contains("'any'"), "{v} {from}");
    // A later conditional rule may govern some pads: the larger, said so.
    std::fs::write(board.with_extension("kicad_dru"), format!("(version 1)\n{}{}", rule("vp", "A.Type == 'via' && B.Type == 'pad'", 0.45), rule("gnd", "A.Type == 'via' && A.NetName == 'GND'", 0.6))).unwrap();
    let (v, from) = hole_rules_for_board(&board).unwrap();
    assert!((v - 0.6).abs() < 1e-9 && from.contains("'gnd'") && from.contains("'vp' governs the rest"), "{v} {from}");
    // No rule matches: the Board Setup minimum.
    std::fs::write(board.with_extension("kicad_dru"), format!("(version 1)\n{}", rule("vv", "A.Type == 'via' && B.Type == 'via'", 0.2))).unwrap();
    let (v, from) = hole_rules_for_board(&board).unwrap();
    assert!((v - 0.25).abs() < 1e-9 && from.contains("min_hole_to_hole"), "{v} {from}");
}

/// Agreed row 1 (note): apply_fab_rules says where the project's Board Setup
/// hole minimums govern instead of the fab rules (KiCad: a matching custom
/// rule wins over Board Setup; Board Setup governs only unmatched pairs).
#[tokio::test]
async fn apply_fab_rules_says_where_the_board_setup_hole_minimums_govern() {
    let dir = tempfile::tempdir().unwrap();
    let board = module(dir.path());
    let pro = board.with_extension("kicad_pro");
    let mut p: Value = serde_json::from_str(&std::fs::read_to_string(&pro).unwrap()).unwrap();
    p["board"]["design_settings"]["rules"]["min_hole_to_hole"] = json!(0.25);
    p["board"]["design_settings"]["rules"]["min_hole_clearance"] = json!(0.25);
    std::fs::write(&pro, p.to_string()).unwrap();
    let h = handler().await;
    let r = call(&h, 1, "apply_fab_rules", json!({"project": pro, "dry_run": true})).await;
    let setup = r["board_setup_minimums"].as_array().unwrap_or_else(|| panic!("{r}"));
    let h2h = setup.iter().find(|s| s["setting"] == "min_hole_to_hole").unwrap();
    let vv = h2h["by_pair"].as_array().unwrap().iter().find(|x| x["pair"] == "via/via").unwrap();
    // The fixture still has the 2026-11-25 build's own rule after the fab set: it governs.
    assert!(vv["governed_by"].as_str().unwrap().contains("via hole to via hole"), "{vv}");
    assert!(vv["note"].as_str().unwrap().contains("0.2 mm is enforced"), "{vv}");
    let hc = setup.iter().find(|s| s["setting"] == "min_hole_clearance").unwrap();
    assert!(hc["by_pair"].as_array().unwrap().iter().any(|x| x["governed_by"] == "Board Setup min_hole_clearance"), "{hc}");
}

/// Review L6: the cross-tool chain through the served tools. Module, planes
/// not poured, C2/C3/C4/C9/C10 parked, the build's fixed +5V trunk reserved:
/// plan_tie_placement → set_component_placements → plan again (nothing left)
/// → check_design_intent (ties met) → pour (the fixture's zones put back, as
/// the build's planes phase pours them) → fanout_to_plane dry run (no
/// no_site, the hole gap kept) → check_routability (no open plane pad).
#[tokio::test]
async fn the_cross_tool_chain_through_the_served_tools() {
    use crate::tools::fanout::tree_with_footprint_at;
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let pro = path.with_extension("kicad_pro");
    let mut poured = konnect_sexp::parse_sexp(MODULE).unwrap();
    for (k, r) in ["C2", "C3", "C4", "C9", "C10"].iter().enumerate() {
        poured = tree_with_footprint_at(&poured, r, 135.0 + 3.0 * k as f64, 100.0, 0.0);
    }
    let zones: Vec<konnect_sexp::SexpNode> = poured.children().unwrap().iter().filter(|c| c.head() == Some("zone") && c.find("keepout").is_none() && c.find("net").and_then(konnect_sexp::net::net_name).is_some_and(|n| n == "GND" || n == "+3V3")).cloned().collect();
    assert_eq!(zones.len(), 2);
    let bare = without_zones(&poured, &["GND", "+3V3"]);
    std::fs::write(&path, crate::tools::pass32_tests::sexp_text(&bare)).unwrap();
    let h = handler().await;
    let trunk = module_trunk(&bare);
    let mut id = 1;
    for round in 0..3 {
        let plan = call(&h, id, "plan_tie_placement", json!({"project": pro, "via_size": 0.45, "reserved_routes": trunk})).await;
        id += 1;
        assert_eq!(plan["via_room"]["checked"], true, "{}", plan["via_room"]);
        let moves = plan["placements"].as_array().unwrap().clone();
        if moves.is_empty() {
            assert!(round > 0, "the first plan places the parked parts");
            break;
        }
        assert!(round < 2, "a second plan has nothing left to do: {moves:?}");
        call(&h, id, "set_component_placements", json!({"board": path, "placements": moves})).await;
        id += 1;
    }
    let intent = call(&h, id, "check_design_intent", json!({"project": pro})).await;
    id += 1;
    let failing: Vec<&Value> = intent["checks"].as_array().unwrap().iter().filter(|c| c["kind"] == "tie" && c["status"] != "pass").collect();
    assert!(failing.is_empty(), "{failing:?}");
    // Pour: the fixture's two plane zones back into the placed board.
    let mut placed = konnect_sexp::parse_sexp(&std::fs::read_to_string(&path).unwrap()).unwrap();
    if let konnect_sexp::SexpNode::List(items) = &mut placed {
        items.extend(zones);
    }
    std::fs::write(&path, crate::tools::pass32_tests::sexp_text(&placed)).unwrap();
    assert!(nearest_to_corridors(&placed, &crate::tools::design_intent::reserved_corridors(&trunk, &placed, &Default::default(), &|_| 0.2, &|_| 0.2).unwrap().0, &["C2", "C3", "C4", "C9", "C10"]) >= 0.2 - 1e-6, "the trunk stays clear");
    let fan = call(&h, id, "fanout_to_plane", json!({"board": path, "nets": ["GND", "+3V3"], "dry_run": true, "via_size": 0.45, "via_drill": 0.3, "verbosity": "full"})).await;
    id += 1;
    assert!(fan["decisions"].get("no_site").is_none(), "{}", fan["decisions"]);
    assert!(fan["settings"]["pad_hole_to_hole_mm"]["min_mm"].as_f64().is_some(), "{}", fan["settings"]);
    let pre = call(&h, id, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    let actions: Vec<&str> = pre["needs_action"].as_array().unwrap().iter().filter_map(|a| a["action"].as_str()).collect();
    assert!(!actions.contains(&"doomed"), "{actions:?}");
    // The pre-check runs on the unfanned board here: its open plane pads are
    // exactly the fan-out's planned pads (one rule in both tools).
    let open_plane = pre["planes"]["unconnected_pads"].as_u64().unwrap();
    let planned = fan["planned"].as_u64().unwrap();
    assert_eq!(open_plane, planned, "pre-check open plane pads {open_plane} vs fan-out planned {planned}");
}
