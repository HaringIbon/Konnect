use super::capacity::{self, Board, Obstacle, Rules};
use super::crossings::{self, Airwire, AirwireEnd, EndLayers};
use super::escape::{self, Package, PackagePad};
use super::geom::{self, Axis, Raster, Shape};
use super::*;
use konnect_sexp::parse_sexp;

const LAYERS: &str = "(layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))";

/// A `w × h` board with F.Cu / In1.Cu (power) / B.Cu and `extra` items.
fn board_text(w: f64, h: f64, extra: &str) -> String {
    format!("(kicad_pcb (version 20260206) {LAYERS} (gr_rect (start 0 0) (end {w} {h}) (layer \"Edge.Cuts\")) {extra})")
}

fn model(w: f64, h: f64, extra: &str) -> BoardModel {
    BoardModel::read(&parse_sexp(&board_text(w, h, extra)).unwrap())
}

/// A two-pad 0603-ish part at (x, y) with nets n1, n2, pads 1.6 mm apart along x.
fn part(reference: &str, x: f64, y: f64, n1: &str, n2: &str) -> String {
    format!(
        "(footprint \"R\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{reference}\") \
         (pad \"1\" smd rect (at -0.8 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"{n1}\")) \
         (pad \"2\" smd rect (at 0.8 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"{n2}\")))"
    )
}

fn rules() -> NetRules {
    NetRules::from_project(None)
}

fn options() -> Options {
    Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: true, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() }
}

fn end(x: f64, y: f64, layers: EndLayers) -> AirwireEnd {
    AirwireEnd { at: (x, y), layers, pad: None }
}

fn wire(net: &str, a: (f64, f64), b: (f64, f64)) -> Airwire {
    Airwire { net: net.into(), a: end(a.0, a.1, EndLayers::One("F.Cu".into())), b: end(b.0, b.1, EndLayers::One("F.Cu".into())) }
}

fn reasons(out: &Value) -> Vec<(String, String)> {
    out["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["metric"].as_str().unwrap().to_string(), r["level"].as_str().unwrap().to_string()))
        .collect()
}

// ─── Formulas ───────────────────────────────────────────────────────────────

#[test]
fn wang_channel_capacities_match_the_papers_worked_examples() {
    // 225/100/25/25 µm: C = 2, D = 3; 350/200/50/50 µm: C = 1, D = 2.
    assert_eq!(escape::channel_capacity(0.225 - 0.100, 0.025, 0.025), 2);
    assert_eq!(escape::diagonal_capacity(0.225, 0.100, 0.025, 0.025), 3);
    assert_eq!(escape::channel_capacity(0.350 - 0.200, 0.050, 0.050), 1);
    assert_eq!(escape::diagonal_capacity(0.350, 0.200, 0.050, 0.050), 2);
    // With 2p instead of √2·p the first example would give 6, not 3.
    assert_eq!(escape::channel_capacity(2.0 * 0.225 - 0.100, 0.025, 0.025), 6);
    // A 0.5 mm QFN with 0.25 mm pads at 0.2/0.2 rules: nothing between pads.
    assert_eq!(escape::channel_capacity(0.5 - 0.25, 0.2, 0.2), 0);
    // 1.0 mm BGA, 0.5 mm pads, 0.1/0.1: two traces.
    assert_eq!(escape::channel_capacity(0.5, 0.1, 0.1), 2);
}

#[test]
fn ug1099_row_rule_and_equation_2_1() {
    assert_eq!(escape::array_layers_needed(0, 1), Some(0));
    assert_eq!(escape::array_layers_needed(2, 1), Some(1)); // outermost row + one more
    assert_eq!(escape::array_layers_needed(3, 1), Some(2));
    assert_eq!(escape::array_layers_needed(5, 2), Some(2)); // 3 rows, then 2
    assert_eq!(escape::array_layers_needed(6, 2), Some(3));
    assert_eq!(escape::array_layers_needed(1, 0), Some(1));
    assert_eq!(escape::array_layers_needed(2, 0), None);
    // 120 signals, 10×10 array: 36 channels × 1 route → 4 layers.
    assert_eq!(escape::ug1099_layers(120, 10, 1), Some(4));
    assert_eq!(escape::ug1099_layers(120, 10, 2), Some(2));
}

#[test]
fn line_intervals_of_each_shape() {
    let square = Shape::Poly(vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)]);
    assert_eq!(square.line_intervals(Axis::Horizontal, 1.0), vec![(0.0, 2.0)]);
    assert_eq!(square.line_intervals(Axis::Vertical, 0.5), vec![(0.0, 2.0)]);
    assert!(square.line_intervals(Axis::Horizontal, 3.0).is_empty());
    let circle = Shape::Circle { c: (5.0, 5.0), r: 1.0 };
    let i = circle.line_intervals(Axis::Horizontal, 5.0);
    assert!((i[0].0 - 4.0).abs() < 1e-9 && (i[0].1 - 6.0).abs() < 1e-9);
    let track = Shape::Capsule { a: (0.0, 0.0), b: (10.0, 0.0), r: 0.1 };
    let i = track.line_intervals(Axis::Horizontal, 0.0);
    assert!((i[0].0 + 0.1).abs() < 1e-9 && (i[0].1 - 10.1).abs() < 1e-9, "{i:?}");
    let i = track.line_intervals(Axis::Vertical, 5.0);
    assert!((i[0].0 + 0.1).abs() < 1e-9 && (i[0].1 - 0.1).abs() < 1e-9, "{i:?}");
    let base = vec![(0.0, 10.0)];
    let cuts = geom::merge(vec![(2.0, 3.0), (2.5, 4.0), (8.0, 12.0)]);
    assert_eq!(geom::subtract(&base, &cuts), vec![(0.0, 2.0), (4.0, 8.0)]);
}

#[test]
fn the_raster_measures_free_area() {
    let edges = vec![((0.0, 0.0), (10.0, 0.0)), ((10.0, 0.0), (10.0, 10.0)), ((10.0, 10.0), (0.0, 10.0)), ((0.0, 10.0), (0.0, 0.0))];
    let mut r = Raster::new((0.0, 0.0, 10.0, 10.0), 0.05, 2);
    r.mark_board(&edges);
    assert!((r.total_inside_area() - 100.0).abs() < 0.5);
    r.mark_obstacle(&Shape::Poly(vec![(2.0, 2.0), (4.0, 2.0), (4.0, 7.0), (2.0, 7.0)]), &[0]);
    assert!((r.total_free_area(0) - 90.0).abs() < 0.5, "{}", r.total_free_area(0));
    assert!((r.total_free_area(1) - 100.0).abs() < 0.5);
    assert!((r.free_area_in(0, (0.0, 0.0, 5.0, 5.0)) - 19.0).abs() < 0.3);
}

// ─── Crossings ──────────────────────────────────────────────────────────────

#[test]
fn crossings_are_proper_and_between_different_nets() {
    let ws = vec![
        wire("A", (0.0, 0.0), (10.0, 10.0)),
        wire("B", (0.0, 10.0), (10.0, 0.0)),
        wire("A", (10.0, 10.0), (20.0, 10.0)), // shares an end with the first A
        wire("C", (10.0, 10.0), (10.0, 20.0)), // touches A's end, does not cross
    ];
    let c = crossings::airwire_crossings(&ws);
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!((c[0].i, c[0].j), (0, 1));
    assert!((c[0].at.0 - 5.0).abs() < 1e-9 && (c[0].at.1 - 5.0).abs() < 1e-9);
}

#[test]
fn dsatur_colours_triangles_and_bipartite_graphs() {
    assert_eq!(crossings::dsatur(3, &[(0, 1), (1, 2), (0, 2)]).iter().max(), Some(&2));
    let c = crossings::dsatur(4, &[(0, 1), (1, 2), (2, 3), (3, 0)]);
    assert_eq!(c.iter().max(), Some(&1));
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        assert_ne!(c[a], c[b]);
    }
}

#[test]
fn a_crossing_bundle_needs_vias_and_more_layers_than_two() {
    // Three mutually crossing SMD airwires (a star through one point region).
    let ws = vec![
        wire("A", (0.0, 5.0), (10.0, 5.2)),
        wire("B", (5.0, 0.0), (5.2, 10.0)),
        wire("C", (0.0, 0.0), (10.0, 10.0)),
    ];
    let c = crossings::airwire_crossings(&ws);
    assert_eq!(c.len(), 3);
    let layers = vec!["F.Cu".to_string(), "B.Cu".to_string()];
    let plan = crossings::plan_layers(&ws, &c, &layers);
    assert_eq!(plan.colours, 3);
    // Best mapping: two classes on F (one unresolved crossing, 2 vias) or
    // one class on B (2 end vias each): 2 + 2 + … ; at least 2 vias.
    assert!(plan.vias_estimate >= 2, "{plan:?}");
    // Two crossing wires only: one goes to B.Cu with 2 end vias.
    let two = &ws[..2];
    let plan = crossings::plan_layers(two, &crossings::airwire_crossings(two), &layers);
    assert_eq!((plan.colours, plan.vias_estimate, plan.unresolved_crossings), (2, 2, 0));
    // Through-hole ends cost nothing on any layer.
    let tht: Vec<Airwire> = two
        .iter()
        .map(|w| Airwire { net: w.net.clone(), a: end(w.a.at.0, w.a.at.1, EndLayers::All), b: end(w.b.at.0, w.b.at.1, EndLayers::All) })
        .collect();
    assert_eq!(crossings::plan_layers(&tht, &crossings::airwire_crossings(&tht), &layers).vias_estimate, 0);
}

#[test]
fn a_crossing_bundle_makes_the_board_tight_never_doomed() {
    // Four parts on a column at x = 5 wired to four parts at x = 15 in
    // reversed order: every pair of airwires crosses.
    let mut extra = String::new();
    for i in 0..4 {
        extra.push_str(&part(&format!("L{i}"), 5.0, 4.0 + 4.0 * i as f64, &format!("N{i}"), "X"));
        extra.push_str(&part(&format!("R{i}"), 15.0, 16.0 - 4.0 * i as f64, &format!("N{i}"), "Y"));
    }
    let m = model(20.0, 20.0, &extra);
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('N')).collect();
    assert_eq!(airwires.len(), 4);
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert_eq!(out["crossings"]["crossings"], 6, "{}", out["crossings"]);
    assert_eq!(out["verdict"], "tight", "{:?}", reasons(&out));
    assert!(reasons(&out).iter().any(|r| r == &("crossings".to_string(), "tight".to_string())));
    assert!(!reasons(&out).iter().any(|r| r.1 == "doomed"));
    let pairs = out["crossings"]["worst_net_pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 6);
    // Two-pad parts get no rotation what-if.
    assert!(out["rotation_hints"].as_array().unwrap().is_empty());
}

#[test]
fn a_rotation_what_if_finds_the_turn_that_uncrosses_a_part() {
    // U1's west pad goes east and its east pad goes west: the two airwires
    // cross over the part. Turned 180° they do not.
    let extra = format!("{}{}{}", qfn("U1", 10.0, 10.0, 4, "GNDX"), part("R1", 17.0, 9.0, "U1_W1", "Q"), part("R2", 3.0, 9.0, "U1_E2", "Q2"));
    let m = model(20.0, 20.0, &extra);
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_eq!(out["crossings"]["crossings"], 1, "{}", out["crossings"]);
    let hint = out["rotation_hints"].as_array().unwrap().iter().find(|h| h["reference"] == "U1").expect("a hint for U1");
    assert_eq!(hint["best"]["rotate_by_deg"], 180.0, "{hint}");
    assert_eq!(hint["best"]["crossings"], 0);
    assert!(hint["best"]["airwire_mm"].as_f64().unwrap() < hint["now"]["airwire_mm"].as_f64().unwrap());
}

// ─── Escape ─────────────────────────────────────────────────────────────────

/// A QFN-like part: `n` pads per side at 0.5 mm pitch, 0.25 × 0.8 mm pads,
/// a 2 × 2 mm centre pad on net `ep`. Pad k of the south side is net Sk.
fn qfn(reference: &str, x: f64, y: f64, n: usize, ep: &str) -> String {
    let mut s = format!("(footprint \"QFN\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{reference}\")");
    let span = (n as f64 - 1.0) * 0.5;
    let mut number = 1;
    for k in 0..n {
        let t = -span / 2.0 + k as f64 * 0.5;
        let sides = [
            (-2.0, t, 0.8, 0.25, format!("W{k}")),
            (t, 2.0, 0.25, 0.8, format!("S{k}")),
            (2.0, -t, 0.8, 0.25, format!("E{k}")),
            (-t, -2.0, 0.25, 0.8, format!("N{k}")),
        ];
        for (px, py, w, h, net) in sides {
            s.push_str(&format!(" (pad \"{number}\" smd rect (at {px} {py}) (size {w} {h}) (layers \"F.Cu\") (net \"{reference}_{net}\"))"));
            number += 1;
        }
    }
    s.push_str(&format!(" (pad \"{number}\" smd rect (at 0 0) (size 2 2) (layers \"F.Cu\") (net \"{ep}\")))"));
    s
}

#[test]
fn a_qfn_with_no_channel_sends_its_interior_net_down_a_via() {
    // EP on a signal net that goes to a resistor west of the part.
    let extra = format!("{}{}", qfn("U1", 10.0, 10.0, 4, "SIG"), part("R1", 3.0, 10.0, "SIG", "U1_W0"));
    let m = model(20.0, 20.0, &extra);
    let airwires = mst_airwires(&m);
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    let u1 = out["escape"].as_array().unwrap().iter().find(|e| e["reference"] == "U1").expect("U1 analysed");
    assert_eq!(u1["kind"], "perimeter");
    assert_eq!(u1["sides"].as_array().unwrap().len(), 4);
    for side in u1["sides"].as_array().unwrap() {
        assert_eq!(side["channel_capacity"], 0, "{side}");
        assert_eq!(side["pitch_mm"], 0.5);
    }
    assert_eq!(u1["interior_demand"][0]["net"], "SIG");
    assert_eq!(u1["interior_needs_via"][0]["net"], "SIG", "{u1}");
    assert_eq!(u1["layers_needed"], 2);
    assert!(!reasons(&out).iter().any(|r| r.1 == "doomed"), "{:?}", reasons(&out));
    // On one signal layer the channel estimate needs a via, but the ring's
    // corner gaps (about 1 mm here) carry the centre net out: not a proof,
    // so `tight` (Pass 26, Tier 2 review H4).
    let one = Options { signal_layers: Some(vec!["F.Cu".into()]), ..options() };
    let out = analyse(&m, &rules(), &airwires, None, &one).unwrap();
    assert_eq!(out["verdict"], "tight", "{:?}", reasons(&out));
    let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["metric"] == "escape").unwrap();
    assert_eq!(reason["threshold"]["id"], "escape.row_rule");
    let u1 = out["escape"].as_array().unwrap().iter().find(|e| e["reference"] == "U1").unwrap();
    assert_eq!((u1["interior_crossing_ring"].as_u64(), u1["layers_lower_bound"].as_u64()), (Some(1), Some(1)), "{u1}");
    assert!(u1["ring_gap_capacity"].as_u64().unwrap() >= 4, "four corner gaps: {u1}");
    // With traces so wide that no gap, corners included, takes one even at
    // the fab minimum, one layer is a proof (sourced threshold).
    let coarse = NetRules::from_project(Some(&json!({
        "net_settings": { "classes": [ { "name": "Default", "track_width": 0.6, "clearance": 0.6 } ] },
        "board": { "design_settings": { "rules": { "min_track_width": 0.6, "min_clearance": 0.6 } } }
    })));
    let out = analyse(&m, &coarse, &airwires, None, &one).unwrap();
    assert_eq!(out["verdict"], "doomed", "{:?}", reasons(&out));
    let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["metric"] == "escape" && r["level"] == "doomed").unwrap();
    assert_eq!(reason["threshold"]["kind"], "sourced");
    assert!(reason["threshold"]["source"].as_str().unwrap().contains("wang-iccad06"));
    assert!(reason["detail"].as_str().unwrap().contains("must cross the pad ring"), "{reason}");
}

/// Tier 2 review H4: an 8×8 BGA at 0.8 mm with C = 1 at the fab minimum on
/// two layers. The row rule says 3 layers, yet rows 1-2 escape on top and
/// rows 3-4 on the bottom through dog-bones: `tight`, never `doomed`.
#[test]
fn review_h4_the_row_rule_is_an_estimate_and_never_dooms() {
    let mut pads = Vec::new();
    for j in 0..8 {
        for i in 0..8 {
            pads.push(PackagePad { number: format!("{i}{j}"), net: Some(format!("B{i}{j}")), local: (i as f64 * 0.8, j as f64 * 0.8), half: (0.2, 0.2), demand: true, round: true, rule: None });
        }
    }
    let package = Package { reference: "U9".into(), pads, rotation: 0.0 };
    let report = escape::analyse_package(&package, &vec![Vec::new(); 64], 0.127, 0.127, (0.127, 0.127));
    assert_eq!(report.grid.as_ref().unwrap().c, 1);
    assert_eq!(report.layers_needed, Some(3), "UG1099 row rule: 4 rows, C = 1");
    // 36 interior balls; 28 ring gaps × 1 on top; the loop (22.4 mm) holds 88
    // fab-minimum traces on the bottom: at least 2 layers.
    assert_eq!((report.interior_crossing_ring, report.ring_gap_capacity, report.layers_lower_bound), (36, 28, Some(2)));
}

/// Review G-L3: an interior ball whose airwires all end inside the ring (a
/// part under the BGA, another interior ball) need not cross it, so the
/// lower bound does not count it; one wired outside still counts.
#[test]
fn the_grid_lower_bound_counts_only_nets_that_leave_the_ring() {
    let mut pads = Vec::new();
    for j in 0..8 {
        for i in 0..8 {
            pads.push(PackagePad { number: format!("{i}{j}"), net: Some(format!("B{i}{j}")), local: (i as f64 * 0.8, j as f64 * 0.8), half: (0.2, 0.2), demand: true, round: true, rule: None });
        }
    }
    let package = Package { reference: "U9".into(), pads, rotation: 0.0 };
    // Every pad's airwire ends 10 mm away (outside), except the 36 interior
    // balls, whose far ends sit under the package centre.
    let destinations: Vec<Vec<(f64, f64)>> = package
        .pads
        .iter()
        .map(|p| {
            let interior = p.local.0 > 0.1 && p.local.0 < 5.5 && p.local.1 > 0.1 && p.local.1 < 5.5;
            vec![if interior { (2.8, 2.8) } else { (p.local.0 - 10.0, p.local.1) }]
        })
        .collect();
    let report = escape::analyse_package(&package, &destinations, 0.127, 0.127, (0.127, 0.127));
    assert_eq!((report.interior_crossing_ring, report.layers_lower_bound), (0, Some(1)), "nothing must cross the ring");
    let mut one_out = destinations.clone();
    one_out[9] = vec![(-10.0, 0.8)]; // ball (1,1) is wired outside
    let report = escape::analyse_package(&package, &one_out, 0.127, 0.127, (0.127, 0.127));
    assert_eq!(report.interior_crossing_ring, 1);
}

#[test]
fn a_ring_pad_wired_to_a_part_underneath_needs_a_via_outside_the_ring() {
    let under = "(footprint \"C\" (layer \"B.Cu\") (at 10 10) (property \"Reference\" \"C9\") \
        (pad \"1\" smd rect (at -0.5 0) (size 0.5 0.5) (layers \"B.Cu\") (net \"U1_S1\")) \
        (pad \"2\" smd rect (at 0.5 0) (size 0.5 0.5) (layers \"B.Cu\") (net \"Z\")))";
    let m = model(20.0, 20.0, &format!("{}{under}", qfn("U1", 10.0, 10.0, 4, "GNDX")));
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    let u1 = out["escape"].as_array().unwrap().iter().find(|e| e["reference"] == "U1").unwrap();
    assert_eq!(u1["via_outside_ring"][0]["net"], "U1_S1", "{u1}");
}

#[test]
fn a_net_whose_far_end_is_behind_the_part_is_flagged() {
    // U1's west pad W0 goes to a part east of U1.
    let extra = format!("{}{}", qfn("U1", 8.0, 10.0, 4, "GNDX"), part("R1", 16.0, 10.0, "U1_W0", "Q"));
    let m = model(20.0, 20.0, &extra);
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    let u1 = out["escape"].as_array().unwrap().iter().find(|e| e["reference"] == "U1").unwrap();
    let west = u1["sides"].as_array().unwrap().iter().find(|s| s["faces"] == "west").unwrap();
    assert_eq!(west["behind"][0]["net"], "U1_W0", "{west}");
}

#[test]
fn a_bga_grid_counts_rows_and_layers() {
    // 6×6 array at 0.8 mm, 0.4 mm round pads, every ball a signal: C at
    // 0.2/0.2 is 0, so the inner rows cannot escape at all.
    let mut pads = Vec::new();
    for j in 0..6 {
        for i in 0..6 {
            pads.push(PackagePad { number: format!("{i}{j}"), net: Some(format!("B{i}{j}")), local: (i as f64 * 0.8, j as f64 * 0.8), half: (0.2, 0.2), demand: true, round: true, rule: None });
        }
    }
    let package = Package { reference: "U9".into(), pads, rotation: 0.0 };
    let report = escape::analyse_package(&package, &vec![Vec::new(); 36], 0.2, 0.2, (0.2, 0.2));
    let grid = report.grid.as_ref().unwrap();
    assert_eq!((grid.columns, grid.rows, grid.signal_rows, grid.c), (6, 6, 3, 0));
    assert_eq!(report.layers_needed, None);
    // At 0.1/0.1, C = 1 and D = floor((1.131 − 0.4 − 0.1)/0.2) = 3: 3 rows → 2 layers.
    let report = escape::analyse_package(&package, &vec![Vec::new(); 36], 0.1, 0.1, (0.1, 0.1));
    let grid = report.grid.as_ref().unwrap();
    assert_eq!((grid.c, grid.d), (1, 3));
    assert_eq!(report.layers_needed, Some(2));
    assert_eq!(grid.boundary_channels, 20);
}

// ─── Cuts ───────────────────────────────────────────────────────────────────

/// A wall keep-out across the board at y 9.5..10.5 from x = 0 to `to`.
fn wall(to: f64) -> String {
    format!(
        "(zone (layers \"F.Cu\" \"In1.Cu\" \"B.Cu\") (keepout (tracks not_allowed) (vias not_allowed)) \
         (polygon (pts (xy -1 9.5) (xy {to} 9.5) (xy {to} 10.5) (xy -1 10.5))))"
    )
}

fn crossing_nets(n: usize) -> String {
    (0..n).map(|i| format!("{}{}", part(&format!("T{i}"), 2.0 + 2.0 * i as f64, 4.0, &format!("V{i}"), "TA"), part(&format!("B{i}"), 2.0 + 2.0 * i as f64, 16.0, &format!("V{i}"), "BA"))).collect()
}

#[test]
fn a_keepout_wall_with_a_narrow_gap_proves_doom() {
    // Gap of 1 mm at x 19..20: ⌊(1 − 0.2)/0.4⌋ = 2 lanes per layer, 4 in all.
    // Six nets must get from the top half to the bottom half.
    let m = model(20.0, 20.0, &format!("{}{}", wall(19.0), crossing_nets(6)));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    assert_eq!(airwires.len(), 6);
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert_eq!(out["verdict"], "doomed", "{:?}", reasons(&out));
    let doomed = &out["cuts"]["doomed"][0];
    assert_eq!(doomed["axis"], "horizontal");
    assert_eq!(doomed["demand_nets_lower_bound"], 6);
    assert_eq!(doomed["capacity_lanes"], 4, "{doomed}");
    let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["metric"] == "cuts").unwrap();
    assert_eq!(reason["threshold"]["kind"], "sourced");
    // Four nets fit through the same gap.
    let m = model(20.0, 20.0, &format!("{}{}", wall(19.0), crossing_nets(4)));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert!(out["cuts"]["doomed"].as_array().unwrap().is_empty(), "{}", out["cuts"]);
}

/// Tier 2 review M1: a cut is judged at the fab minimum. Six nets against
/// the 1 mm gap: 4 lanes at 0.2/0.2, but 10 at a 0.1/0.1 fab minimum (5 per
/// layer; the edge end gets its clearance back): `tight` (`cut.neck_down`),
/// not doomed.
#[test]
fn review_m1_a_cut_that_fits_only_necked_down_is_tight_not_doomed() {
    let m = model(20.0, 20.0, &format!("{}{}", wall(19.0), crossing_nets(6)));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let fine_fab = NetRules::from_project(Some(&json!({
        "net_settings": { "classes": [ { "name": "Default", "track_width": 0.2, "clearance": 0.2 } ] },
        "board": { "design_settings": { "rules": { "min_track_width": 0.1, "min_clearance": 0.1 } } }
    })));
    let out = analyse(&m, &fine_fab, &airwires, None, &options()).unwrap();
    assert!(out["cuts"]["doomed"].as_array().unwrap().is_empty(), "{}", out["cuts"]);
    assert_eq!(out["verdict"], "tight", "{:?}", reasons(&out));
    let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["threshold"]["id"] == "cut.neck_down").expect("neck-down reason");
    assert_eq!(reason["level"], "tight");
    assert!(reason["detail"].as_str().unwrap().contains("necked to the fab minimum"), "{reason}");
}

/// Tier 2 review (Low): a net whose own via or pour straddles the cut line
/// already crosses it, and owes the cut no crossing.
#[test]
fn a_net_with_its_own_via_or_pour_on_the_cut_line_owes_no_crossing() {
    let via = "(via (at 19.5 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"V0\"))";
    let m = model(20.0, 20.0, &format!("{}{}{via}", wall(19.0), crossing_nets(6)));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert_eq!(out["cuts"]["doomed"][0]["demand_nets_lower_bound"], 5, "{}", out["cuts"]);
    let pour = "(zone (net \"V1\") (layers \"B.Cu\") (polygon (pts (xy 19.1 2) (xy 19.9 2) (xy 19.9 18) (xy 19.1 18))))";
    let m = model(20.0, 20.0, &format!("{}{}{via}{pour}", wall(19.0), crossing_nets(6)));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert_eq!(out["cuts"]["doomed"][0]["demand_nets_lower_bound"], 4, "{}", out["cuts"]);
}

#[test]
fn a_wall_that_routes_can_go_round_is_not_a_proof() {
    // The wall stops 6 mm short of the right edge: plenty of room round it.
    let m = model(20.0, 20.0, &format!("{}{}", wall(14.0), crossing_nets(6)));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert!(out["cuts"]["doomed"].as_array().unwrap().is_empty());
    assert_ne!(out["verdict"], "doomed", "{:?}", reasons(&out));
}

#[test]
fn a_partly_routed_net_already_across_the_cut_owes_no_crossing() {
    // V0 has its own track across y = 10 (through the gap): it can join on
    // either side, so only the other five must cross.
    let track = "(segment (start 19.5 4) (end 19.5 16) (width 0.2) (layer \"B.Cu\") (net \"V0\"))";
    let m = model(20.0, 20.0, &format!("{}{}{track}", wall(19.0), crossing_nets(6)));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    let doomed = &out["cuts"]["doomed"][0];
    assert_eq!(doomed["demand_nets_lower_bound"], 5, "{doomed}");
    // The track splits B.Cu's 1 mm gap: 19.0–19.4 holds nothing, 19.6–20.0
    // ends on the board edge (no edge clearance here), so one track fits.
    assert_eq!(doomed["capacity_lanes_per_layer"], json!([2, 1]), "{doomed}");
}

#[test]
fn channel_cuts_name_the_parts_and_never_doom() {
    // A1: an 8-pad column at x = 7 (copper 6.75..7.25); A2: one 1 × 3 mm pad
    // at x = 10 (copper 9.5..10.5). The channel is measured between copper.
    let m = model(20.0, 20.0, &channel_parts());
    let airwires: Vec<Airwire> = (0..15).map(|i| wire(&format!("W{i}"), (8.0 + 0.1 * i as f64, 1.0), (8.05 + 0.1 * i as f64, 19.0))).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    let channel = out["channels"].as_array().unwrap().iter().find(|c| c["between"] == json!(["A1", "A2"])).expect("the A1–A2 channel");
    assert!((channel["gap_mm"].as_f64().unwrap() - 2.25).abs() < 1e-6, "{channel}");
    assert_eq!(channel["demand_airwires"], 15);
    assert!(channel["utilization"].as_f64().unwrap() > 1.0, "{channel}");
    assert_eq!(channel["proves_doom"], false);
    // Review N2: informational only, never a verdict reason.
    assert!(!out["reasons"].as_array().unwrap().iter().any(|r| r["metric"] == "channels"), "{}", out["reasons"]);
}

fn channel_parts() -> String {
    let pads: String = (0..8).map(|k| format!("(pad \"{}\" smd rect (at 2 {}) (size 0.5 0.3) (layers \"F.Cu\") (net \"Q{k}\"))", k + 1, -2.0 + 0.5 * k as f64)).collect();
    let a = format!("(footprint \"A\" (layer \"F.Cu\") (at 5 10) (property \"Reference\" \"A1\") (fp_rect (start -3 -3) (end 3 3) (layer \"F.CrtYd\")) {pads})");
    let b = "(footprint \"A\" (layer \"F.Cu\") (at 13 10) (property \"Reference\" \"A2\") (fp_rect (start -4 -3) (end 3 3) (layer \"F.CrtYd\")) (pad \"1\" smd rect (at -3 0) (size 1 3) (layers \"F.Cu\") (net \"Q\")))";
    format!("{a}{b}")
}

// ─── Partial routing, airwires ──────────────────────────────────────────────

#[test]
fn the_spanning_tree_joins_existing_copper_at_zero_weight() {
    // Three pads of N; R1.2 and R2.1 joined by a track: one airwire left,
    // from the joined pair's nearest anchor to R3.
    let extra = format!(
        "{}{}{}(segment (start 5.8 5) (end 9.2 5) (width 0.2) (layer \"F.Cu\") (net \"N\"))",
        part("R1", 5.0, 5.0, "A", "N"),
        part("R2", 10.0, 5.0, "N", "B"),
        part("R3", 10.0, 12.0, "N", "C")
    );
    let m = model(20.0, 20.0, &extra);
    let ws: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net == "N").collect();
    assert_eq!(ws.len(), 1, "{ws:?}");
    let length = ws[0].length();
    assert!(length < 7.5, "{ws:?}");
}

#[test]
fn airwires_crossing_existing_copper_are_counted_per_layer() {
    let track = "(segment (start 10 0.5) (end 10 19.5) (width 0.2) (layer \"F.Cu\") (net \"OTHER\"))";
    let m = model(20.0, 20.0, &format!("{}{}{track}", part("R1", 4.0, 10.0, "A", "N"), part("R2", 16.0, 10.0, "N", "B")));
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_eq!(out["crossings"]["crossing_existing_copper_per_layer"]["F.Cu"], 1, "{}", out["crossings"]);
    assert_eq!(out["crossings"]["crossing_existing_copper_per_layer"]["B.Cu"], 0);
}

#[test]
fn drc_unconnected_items_become_airwires_between_the_nearest_anchors() {
    use crate::tools::cli::{DrcViolation, ReportItem, ReportPos};
    let text = board_text(
        20.0,
        20.0,
        "(footprint \"R\" (layer \"F.Cu\") (at 5 5) (property \"Reference\" \"R1\") \
           (pad \"1\" smd rect (at 0 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"N\") (uuid \"pad-1\"))) \
         (segment (start 9 5) (end 15 5) (width 0.2) (layer \"B.Cu\") (net \"N\") (uuid \"trk-1\"))",
    );
    let m = BoardModel::read(&parse_sexp(&text).unwrap());
    let item = |description: &str, uuid: &str, x: f64, y: f64| ReportItem {
        description: description.into(),
        pos: Some(ReportPos { x, y }),
        uuid: Some(uuid.into()),
        kicad_reported_pos: None,
        ownership_status: None,
        item_kind: None,
        layer: None,
        owner: None,
    };
    let violation = DrcViolation {
        severity: "error".into(),
        description: "Missing connection between items".into(),
        rule: "unconnected_items".into(),
        pos: None,
        items: vec![item("Pad 1 [N] of R1 on F.Cu", "pad-1", 5.0, 5.0), item("Track [N] on B.Cu, length 6 mm", "trk-1", 15.0, 5.0)],
    };
    let ws = airwires_from_drc(&[violation], &m);
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].net, "N");
    assert_eq!(ws[0].a.pad, Some(("R1".to_string(), "1".to_string())));
    assert_eq!(ws[0].b.at, (9.0, 5.0), "the track end nearest the pad, not KiCad's reported start");
    assert_eq!(ws[0].b.layers, EndLayers::One("B.Cu".into()));
}

// ─── Planes, group, density, congestion ─────────────────────────────────────

/// A filled zone over the whole `w × h` board on `layer`.
fn filled_zone(net: &str, layer: &str, w: f64, h: f64) -> String {
    let pts = format!("(pts (xy 0 0) (xy {w} 0) (xy {w} {h}) (xy 0 {h}))");
    format!("(zone (net \"{net}\") (layers \"{layer}\") (polygon {pts}) (filled_polygon (layer \"{layer}\") {pts}))")
}

#[test]
fn plane_nets_are_not_demand() {
    let parts = format!("{}{}", part("R1", 4.0, 10.0, "GND", "N"), part("R2", 16.0, 10.0, "N", "GND"));
    let m = model(20.0, 20.0, &format!("{parts}{}", filled_zone("GND", "In1.Cu", 20.0, 20.0)));
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_eq!(out["airwires"]["plane_net_airwires"], 1);
    assert_eq!(out["airwires"]["demand"], 1);
    assert_eq!(out["airwires"]["plane_nets"]["GND"], "plane on In1.Cu");
    // Pass 26 (H1): the GND pads have no way down, and the export leaves GND
    // to its plane, so no autoroute connects them: tight, with the action.
    assert_eq!(out["planes"]["unconnected_pads"], 2, "{}", out["planes"]);
    assert!(reasons(&out).contains(&("planes".to_string(), "tight".to_string())), "{:?}", reasons(&out));
    assert_eq!(out["needs_action"][0]["action"], "fan_out_plane_pads");
    assert!(out["recommendation"].as_str().unwrap().starts_with("First connect the 2 plane pad(s)"), "{}", out["recommendation"]);
    // An unfilled zone: still left to its plane (the export drops it too),
    // with a note to refill.
    let unfilled = model(20.0, 20.0, &format!("{parts}(zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20))))"));
    let out = analyse(&unfilled, &rules(), &mst_airwires(&unfilled), None, &options()).unwrap();
    assert_eq!(out["airwires"]["plane_net_airwires"], 1);
    assert!(out["planes"]["nets"][0]["fill_note"].as_str().unwrap().contains("no fill"), "{}", out["planes"]);
}

#[test]
fn a_mixed_layer_pour_is_blocked_and_its_net_is_demand() {
    let text = format!(
        "(kicad_pcb (version 20260206) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" mixed) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)) \
         (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\")) {}{} \
         (zone (net \"P\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 10) (xy 0 10))))",
        part("R1", 4.0, 15.0, "P", "N"),
        part("R2", 16.0, 15.0, "N", "P")
    );
    let m = BoardModel::read(&parse_sexp(&format!("{text})")).unwrap());
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_eq!(out["rules"]["signal_layers"], json!(["F.Cu", "In1.Cu", "B.Cu"]));
    // Pass 26 (H1): the export keeps a mixed-layer plane net in the routing
    // job; but its open pads (no via yet) are left out of the job (re-review
    // Q1), so their airwire is fan-out work, not demand.
    assert_eq!(out["airwires"]["plane_net_airwires"], 1);
    assert_eq!(out["airwires"]["demand"], 1);
    assert!(out["needs_action"].as_array().unwrap().iter().any(|a| a["action"] == "fan_out_kept_plane_net_pads"));
    assert!(out["airwires"]["plane_nets_in_job"]["P"].as_str().unwrap().contains("mixed"), "{}", out["airwires"]);
    let caps = &out["density"]["per_layer_capacity_mm"];
    assert!(caps["In1.Cu"].as_f64().unwrap() < 0.55 * caps["B.Cu"].as_f64().unwrap(), "{caps}");
}

#[test]
fn a_group_limits_demand_and_unknown_names_are_refused() {
    let m = model(20.0, 20.0, &format!("{}{}", part("R1", 4.0, 10.0, "A", "N"), part("R2", 16.0, 10.0, "N", "A")));
    let r = rules();
    let group = Group::resolve(vec!["N".into()], vec![], &m, &r).unwrap();
    let out = analyse(&m, &r, &mst_airwires(&m), Some(&group), &options()).unwrap();
    assert_eq!(out["airwires"]["demand"], 1);
    assert_eq!(out["airwires"]["outside_group"], 1);
    assert!(Group::resolve(vec!["NOPE".into()], vec![], &m, &r).unwrap_err().contains("NOPE"));
    assert!(Group::resolve(vec![], vec!["Power".into()], &m, &r).unwrap_err().contains("Power"));
    let all = Group::resolve(vec![], vec!["Default".into()], &m, &r).unwrap();
    assert!(all.nets.contains("A") && all.nets.contains("N"));
}

#[test]
fn net_classes_come_from_the_project_patterns() {
    let project = json!({
        "net_settings": {
            "classes": [ { "name": "Default", "track_width": 0.2, "clearance": 0.2 }, { "name": "Power", "track_width": 0.5, "clearance": 0.25 } ],
            "netclass_patterns": [ { "pattern": "+5V", "netclass": "Power" }, { "pattern": "/VBUS*", "netclass": "Power" } ]
        },
        "board": { "design_settings": { "rules": { "min_track_width": 0.127, "min_clearance": 0.15, "min_copper_edge_clearance": 0.5 } } }
    });
    let r = NetRules::from_project(Some(&project));
    assert_eq!(r.rule("+5V"), (0.5, 0.25));
    assert_eq!(r.rule("/VBUS_F"), (0.5, 0.25));
    assert_eq!(r.rule("/SDA"), (0.2, 0.2));
    assert_eq!(r.class_of("/SDA"), "Default");
    assert_eq!((r.fab_w, r.fab_s, r.edge_clearance), (0.127, 0.15, 0.5));
}

#[test]
fn holden_density_verdicts_follow_u() {
    let m = model(20.0, 20.0, &format!("{}{}", part("R1", 2.0, 2.0, "A", "N"), part("R2", 18.0, 18.0, "N", "B")));
    let ws = mst_airwires(&m);
    let out = analyse(&m, &rules(), &ws, None, &options()).unwrap();
    let raw = out["density"]["raw_utilization"].as_f64().unwrap();
    assert!(raw > 0.0 && raw < 0.1, "{}", out["density"]);
    assert_eq!(out["verdict"], "fine", "{:?}", reasons(&out));
    assert!(out["density"]["layout_efficiency_source"].as_str().unwrap().contains("calibrated"));
    // Review H2: E is a one-board fit, so density never dooms. U 0.9 is
    // tight (20 % margin), U 1.5 is tight "beyond calibration"; both judgement.
    for (u, id) in [(0.9, "density.u_tight"), (1.5, "density.beyond_calibration")] {
        let o = Options { efficiency: raw / u, efficiency_given: true, ..options() };
        let out = analyse(&m, &rules(), &ws, None, &o).unwrap();
        assert_eq!(out["verdict"], "tight", "{}", out["density"]);
        let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["metric"] == "density").unwrap();
        assert_eq!(reason["threshold"]["id"], id);
        assert_eq!(reason["threshold"]["kind"], "judgement");
        assert!(!out["recommendation"].as_str().unwrap().contains("no router can finish"));
    }
}

#[test]
fn rudy_conserves_wire_length_and_finds_overflow() {
    let edges = vec![((0.0, 0.0), (20.0, 0.0)), ((20.0, 0.0), (20.0, 20.0)), ((20.0, 20.0), (0.0, 20.0)), ((0.0, 20.0), (0.0, 0.0))];
    let mut raster = Raster::new((0.0, 0.0, 20.0, 20.0), 0.1, 1);
    raster.mark_board(&edges);
    let layers = vec!["F.Cu".to_string()];
    let rules = Rules { w: 0.2, s: 0.2, s_min: 0.2, fab_w: 0.2, fab_s: 0.2 };
    let board = Board { layers: &layers, edges: &edges, obstacles: &[], tracks: &[], raster: &raster, rules, straddlers: &[] };
    let ws = vec![wire("A", (2.0, 2.0), (12.0, 7.0))];
    let c = capacity::congestion(&board, &ws, &[0.4], 1.0);
    // One wire, 15 mm of RUDY over 50 mm² of 400 cells: no overflow.
    assert_eq!(c.overflow_cells, 0);
    assert_eq!(c.cells, 400);
    // 40 parallel wires through one 1 mm row: 40 tracks against 2.5 per cell.
    let many: Vec<Airwire> = (0..40).map(|i| wire(&format!("W{i}"), (1.0, 10.5), (19.0, 10.5))).collect();
    let c = capacity::congestion(&board, &many, &vec![0.4; 40], 1.0);
    assert!(c.overflow_cells >= 18, "{c:?}");
    assert!(c.worst_cells[0].utilization > 5.0);
    assert!((c.worst_cells[0].y - 10.5).abs() < 1e-9);
    // A pad covering a cell takes its supply away (SimPLR: obstacles count).
    let pad = Obstacle { shape: Shape::Poly(vec![(5.0, 5.0), (6.0, 5.0), (6.0, 6.0), (5.0, 6.0)]), layers: vec![0], net: None, pad: true, edge: false };
    raster.mark_obstacle(&pad.shape, &pad.layers);
    let board = Board { layers: &layers, edges: &edges, obstacles: std::slice::from_ref(&pad), tracks: &[], raster: &raster, rules, straddlers: &[] };
    let c = capacity::congestion(&board, &[wire("A", (5.2, 5.5), (5.8, 5.5))], &[0.4], 1.0);
    assert_eq!((c.overflow_cells, c.blocked_cells_with_demand), (0, 1), "a wholly blocked cell is a pin field, not overflow: {c:?}");
    // A pad covering 90 % of a cell leaves 0.25 mm of track; 3 wires through it overflow.
    let mut raster = Raster::new((0.0, 0.0, 20.0, 20.0), 0.1, 1);
    raster.mark_board(&edges);
    raster.mark_obstacle(&Shape::Poly(vec![(5.0, 5.0), (6.0, 5.0), (6.0, 5.9), (5.0, 5.9)]), &[0]);
    let board = Board { layers: &layers, edges: &edges, obstacles: &[], tracks: &[], raster: &raster, rules, straddlers: &[] };
    let three: Vec<Airwire> = (0..3).map(|i| wire(&format!("W{i}"), (5.0, 5.95), (6.0, 5.95))).collect();
    let c = capacity::congestion(&board, &three, &[0.4; 3], 1.0);
    assert_eq!(c.overflow_cells, 1, "{c:?}");
}

#[test]
fn every_threshold_is_labelled() {
    for t in THRESHOLDS {
        assert!(matches!(t.kind, "sourced" | "judgement"), "{}", t.id);
        assert!(matches!(t.level, "doomed" | "tight"), "{}", t.id);
        if t.kind == "sourced" {
            assert!(t.source.contains('-'), "{}: a sourced threshold names a doc-DB slug", t.id);
        }
        if t.level == "doomed" {
            assert_eq!(t.kind, "sourced", "{}: only sourced thresholds may doom a board", t.id);
        }
    }
}

#[test]
fn signal_layers_override_is_checked() {
    let m = model(20.0, 20.0, &part("R1", 4.0, 10.0, "A", "N"));
    let bad = Options { signal_layers: Some(vec!["In9.Cu".into()]), ..options() };
    assert!(analyse(&m, &rules(), &[], None, &bad).unwrap_err().contains("In9.Cu"));
    let empty = model(20.0, 20.0, "");
    let out = analyse(&empty, &rules(), &[], None, &options()).unwrap();
    assert_eq!(out["verdict"], "fine");
}

#[tokio::test]
async fn the_tool_answers_from_a_saved_board_with_the_spanning_tree() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.kicad_pcb");
    std::fs::write(&path, board_text(20.0, 20.0, &format!("{}{}", part("R1", 4.0, 10.0, "A", "N"), part("R2", 16.0, 10.0, "N", "A")))).unwrap();
    let ctx = crate::tools::ToolContext::new(crate::tools::ServerConfig::default(), std::sync::Arc::new(crate::router::ToolRouter::new()));
    let result = handle_check_routability(&json!({ "board": path, "airwires": "mst" }), &ctx).await.unwrap();
    assert!(!result.is_error, "{result:?}");
    let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else { panic!() };
    let out: Value = serde_json::from_str(text).unwrap();
    assert_eq!(out["verdict"], "fine");
    assert_eq!(out["board_source"], "saved_file");
    assert_eq!(out["airwires"]["source"], "mst");
    assert_eq!(out["airwires"]["demand"], 2);
    let refused = handle_check_routability(&json!({ "board": path, "airwires": "mst", "nets": ["NOPE"] }), &ctx).await.unwrap();
    assert!(refused.is_error);
}

/// Prints the full report for `ROUTABILITY_BOARD` (KiCad's ratsnest via
/// kicad-cli). Used for the Pass 23 calibration on the benchmark boards.
#[tokio::test]
#[ignore = "needs kicad-cli and ROUTABILITY_BOARD"]
async fn report_for_a_real_board() {
    let board = std::env::var("ROUTABILITY_BOARD").expect("set ROUTABILITY_BOARD");
    let mut args = json!({ "board": board });
    if let Ok(extra) = std::env::var("ROUTABILITY_ARGS") {
        for (k, v) in serde_json::from_str::<serde_json::Map<String, Value>>(&extra).unwrap() {
            args[k] = v;
        }
    }
    let ctx = crate::tools::ToolContext::new(crate::tools::ServerConfig::default(), std::sync::Arc::new(crate::router::ToolRouter::new()));
    let started = std::time::Instant::now();
    let result = handle_check_routability(&args, &ctx).await.unwrap();
    let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else { panic!() };
    println!("ELAPSED {:.2}", started.elapsed().as_secs_f64());
    println!("REPORT {text}");
}

#[test]
fn fanout_pitch_uses_each_neighbours_own_track_width() {
    // An SOIC-like column of 8 pads at 0.5 mm pitch on each side.
    let column = |x: f64, power: Option<usize>| -> Vec<PackagePad> {
        (0..8)
            .map(|k| PackagePad {
                number: format!("{x}{k}"),
                net: Some(format!("N{x}{k}")),
                local: (x, k as f64 * 0.5),
                half: (0.6, 0.15),
                demand: true,
                round: false,
                rule: Some(if Some(k) == power { (0.53, 0.2) } else { (0.2, 0.2) }),
            })
            .collect()
    };
    let far = vec![Vec::new(); 16];
    let plain = Package { reference: "U5".into(), pads: [column(-3.0, None), column(3.0, None)].concat(), rotation: 0.0 };
    let report = escape::analyse_package(&plain, &far, 0.2, 0.2, (0.2, 0.2));
    assert!(report.sides.iter().all(|s| s.fanout_pitch_ok), "{:?}", report.sides);
    // One 0.53 mm power trace beside a 0.2 mm one needs 0.565 mm: too tight at 0.5.
    let power = Package { reference: "U5".into(), pads: [column(-3.0, Some(3)), column(3.0, None)].concat(), rotation: 0.0 };
    let report = escape::analyse_package(&power, &far, 0.2, 0.2, (0.2, 0.2));
    let west = report.sides.iter().find(|s| s.faces == "west").unwrap();
    assert!(!west.fanout_pitch_ok);
    assert_eq!((west.tightest_demand_pitch_mm, west.needed_pitch_mm), (Some(0.5), Some(0.565)));
    assert!(report.sides.iter().find(|s| s.faces == "east").unwrap().fanout_pitch_ok);
}

#[test]
fn stacked_pads_of_one_net_share_a_trace() {
    // Live validation (Pass 25): the HRO TYPE-C-31-M-12 receptacle stacks A4
    // and B9 (VBUS) at one position. With both on an airwire (airwires
    // "mst" on the demo board) the north side read "0 mm apart, need
    // 0.35 mm" and the board went `tight`.
    let pad = |number: &str, net: &str, x: f64| PackagePad {
        number: number.into(),
        net: Some(net.into()),
        local: (x, -4.0),
        half: (0.3, 0.7),
        demand: net != "GND",
        round: false,
        rule: Some((0.15, 0.2)),
    };
    let mut pads: Vec<PackagePad> = (0..12).map(|k| pad(&format!("S{k}"), "GND", -3.0 + k as f64 * 0.5)).collect();
    pads.push(pad("A4", "VBUS", -2.45));
    pads.push(pad("B9", "VBUS", -2.45));
    pads.extend((0..8).map(|k| PackagePad { local: (-3.0 + k as f64 * 0.8, 4.0), ..pad(&format!("N{k}"), "GND", 0.0) }));
    let far = vec![Vec::new(); pads.len()];
    let usb = Package { reference: "J1".into(), pads: pads.clone(), rotation: 0.0 };
    let report = escape::analyse_package(&usb, &far, 0.15, 0.2, (0.15, 0.2));
    assert!(report.sides.iter().all(|s| s.fanout_pitch_ok), "{:?}", report.sides);
    // Two different nets at the same spot still need two traces.
    let mut other = pads;
    other.iter_mut().find(|p| p.number == "B9").unwrap().net = Some("CC1".into());
    let report = escape::analyse_package(&Package { reference: "J1".into(), pads: other, rotation: 0.0 }, &far, 0.15, 0.2, (0.15, 0.2));
    assert!(report.sides.iter().any(|s| !s.fanout_pitch_ok), "{:?}", report.sides);
}

#[test]
fn pads_too_close_even_for_fab_minimum_traces_make_the_board_tight() {
    // Two neighbouring south pads (0.5 mm apart) both wired out.
    let extra = format!("{}{}{}", qfn("U1", 10.0, 8.0, 4, "GNDX"), part("R1", 9.0, 16.0, "U1_S1", "Q1"), part("R2", 12.0, 16.0, "U1_S2", "Q2"));
    let m = model(20.0, 20.0, &extra);
    let airwires = mst_airwires(&m);
    // Default rules (0.2/0.2, fab minimum the same): 0.5 mm is enough.
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert!(!out["reasons"].as_array().unwrap().iter().any(|r| r["threshold"]["id"] == "escape.fanout_pitch"), "{}", out["reasons"]);
    // A 0.3/0.3 process: 0.6 mm needed even necked down.
    let project = json!({
        "net_settings": { "classes": [ { "name": "Default", "track_width": 0.3, "clearance": 0.3 } ] },
        "board": { "design_settings": { "rules": { "min_track_width": 0.3, "min_clearance": 0.3 } } }
    });
    let coarse = NetRules::from_project(Some(&project));
    let out = analyse(&m, &coarse, &airwires, None, &options()).unwrap();
    let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["threshold"]["id"] == "escape.fanout_pitch").expect("fan-out reason");
    assert_eq!(reason["level"], "tight");
    assert!(reason["detail"].as_str().unwrap().contains("U1 south"), "{reason}");
}


// ─── Review fixes (Pass 23 review of f1dd99e) ──────────────────────────────

fn bga_package() -> Package {
    let mut pads = Vec::new();
    for j in 0..6 {
        for i in 0..6 {
            pads.push(PackagePad { number: format!("{i}{j}"), net: Some(format!("B{i}{j}")), local: (i as f64 * 0.8, j as f64 * 0.8), half: (0.2, 0.2), demand: true, round: true, rule: None });
        }
    }
    Package { reference: "U9".into(), pads, rotation: 0.0 }
}

#[test]
fn review_h1_bga_escape_is_judged_at_the_fab_minimum() {
    // 0.8 mm BGA, 0.4 mm balls: C = 0 at 0.2/0.2 but 1 at 0.1/0.1 (neck-down
    // in the breakout is allowed, UG1099).
    let report = escape::analyse_package(&bga_package(), &vec![Vec::new(); 36], 0.2, 0.2, (0.1, 0.1));
    assert_eq!(report.layers_needed, Some(2), "{report:?}");
    assert_eq!(report.layers_needed_at_class_rules, None);
    assert!(report.needs_neck_down);
    let grid = report.grid.as_ref().unwrap();
    assert_eq!((grid.c, grid.c_at_fab_minimum), (0, 1));
    // Without a finer fab minimum it still cannot escape.
    let stuck = escape::analyse_package(&bga_package(), &vec![Vec::new(); 36], 0.2, 0.2, (0.2, 0.2));
    assert_eq!(stuck.layers_needed, None);
    assert!(!stuck.needs_neck_down);
}

#[test]
fn review_m5_a_pin_wired_to_its_own_exposed_pad_is_a_stub_not_escape() {
    // EP and ring pad W1 share a non-plane net; on one layer this must not doom.
    let mut extra = qfn("U1", 10.0, 10.0, 4, "AGND");
    extra = extra.replace("(net \"U1_W1\")", "(net \"AGND\")");
    let m = model(20.0, 20.0, &extra);
    let airwires = mst_airwires(&m);
    assert!(airwires.iter().any(|w| w.net == "AGND"), "{airwires:?}");
    let one = Options { signal_layers: Some(vec!["F.Cu".into()]), ..options() };
    let out = analyse(&m, &rules(), &airwires, None, &one).unwrap();
    assert_ne!(out["verdict"], "doomed", "{:?}", reasons(&out));
    let u1 = out["escape"].as_array().unwrap().iter().find(|e| e["reference"] == "U1").unwrap();
    assert!(u1["interior_needs_via"].as_array().unwrap().is_empty(), "{u1}");
    assert!(u1["via_outside_ring"].as_array().unwrap().is_empty(), "{u1}");
}

#[test]
fn review_m3_a_signal_typed_inner_layer_poured_over_the_board_is_a_plane() {
    let text = format!(
        "(kicad_pcb (version 20260206) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)) \
         (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\")) {}{}{})",
        part("R1", 4.0, 10.0, "GND", "N"),
        part("R2", 16.0, 10.0, "N", "GND"),
        filled_zone("GND", "In1.Cu", 20.0, 20.0)
    );
    let m = BoardModel::read(&parse_sexp(&text).unwrap());
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_eq!(out["rules"]["signal_layers"], json!(["F.Cu", "B.Cu"]), "{}", out["rules"]);
    // Follow-up N1: reported as ambiguous (advisory metrics read it as a plane).
    assert_eq!(out["rules"]["ambiguous_plane_layers"], json!(["In1.Cu"]));
    assert_eq!(out["airwires"]["plane_net_airwires"], 1);
    assert_eq!(out["airwires"]["demand"], 1);
    // Named by the caller, the layer is routed on with its pour blocked.
    let with = Options { signal_layers: Some(vec!["F.Cu".into(), "In1.Cu".into(), "B.Cu".into()]), ..options() };
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &with).unwrap();
    let caps = &out["density"]["per_layer_capacity_mm"];
    assert!(caps["In1.Cu"].as_f64().unwrap() < 0.05 * caps["B.Cu"].as_f64().unwrap(), "{caps}");
}

#[test]
fn review_l8_zone_layer_wildcards_are_expanded() {
    let extra = format!(
        "{}{}(zone (net \"GND\") (layers \"F&B.Cu\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20))))",
        part("R1", 4.0, 10.0, "GND", "N"),
        part("R2", 16.0, 10.0, "N", "GND")
    );
    let m = model(20.0, 20.0, &extra);
    let zone = m.zones.iter().find(|z| z.net.as_deref() == Some("GND")).unwrap();
    assert_eq!(zone.layers, vec!["F.Cu".to_string(), "B.Cu".to_string()]);
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    // Pass 26: an outer pour alone is not a plane net (the export routes it
    // as a net), so its airwire is demand.
    assert!(out["airwires"]["plane_nets"].get("GND").is_none(), "{}", out["airwires"]);
    assert_eq!(out["airwires"]["demand"], 2);
    // `*.Cu` reaches the inner layer, and makes GND a plane net there.
    let all = model(20.0, 20.0, &extra.replace("\"F&B.Cu\"", "\"*.Cu\"").replace("(polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20)))", "(polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20))) (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20)))"));
    let zone = all.zones.iter().find(|z| z.net.as_deref() == Some("GND")).unwrap();
    assert_eq!(zone.layers, vec!["F.Cu".to_string(), "In1.Cu".to_string(), "B.Cu".to_string()]);
    let out = analyse(&all, &rules(), &mst_airwires(&all), None, &options()).unwrap();
    assert!(out["airwires"]["plane_nets"]["GND"].as_str().unwrap().contains("In1.Cu"), "{}", out["airwires"]);
}

#[tokio::test]
async fn review_m4_groups_are_read_as_export_specctra_dsn_reads_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.kicad_pcb");
    let extra = format!("{}{}{}", part("R1", 4.0, 10.0, "GND", "N"), part("R2", 16.0, 10.0, "N", "GND"), filled_zone("GND", "In1.Cu", 20.0, 20.0));
    std::fs::write(&path, board_text(20.0, 20.0, &extra)).unwrap();
    let ctx = crate::tools::ToolContext::new(crate::tools::ServerConfig::default(), std::sync::Arc::new(crate::router::ToolRouter::new()));
    let text = |r: &CallToolResult| match &r.content[0] {
        crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
        _ => String::new(),
    };
    // An empty array, a blank name, and a group left entirely to its plane are refused.
    for (args, needle) in [
        (json!({ "board": path, "airwires": "mst", "nets": [] }), "at least one"),
        (json!({ "board": path, "airwires": "mst", "nets": ["  "] }), "non-empty"),
        (json!({ "board": path, "airwires": "mst", "nets": ["GND"] }), "left to its plane"),
    ] {
        let r = handle_check_routability(&args, &ctx).await.unwrap();
        assert!(r.is_error, "{args}");
        assert!(text(&r).contains(needle), "{}: {}", args, text(&r));
    }
    // Names are trimmed.
    let r = handle_check_routability(&json!({ "board": path, "airwires": "mst", "nets": [" N "] }), &ctx).await.unwrap();
    assert!(!r.is_error, "{}", text(&r));
}

#[test]
fn review_m4_netclass_assignments_come_before_patterns() {
    let project = json!({
        "net_settings": {
            "classes": [ { "name": "Default", "track_width": 0.2, "clearance": 0.2 }, { "name": "Power", "track_width": 0.5, "clearance": 0.25 }, { "name": "Fast", "track_width": 0.3, "clearance": 0.2 } ],
            "netclass_assignments": { "/CLK": ["Fast"], "/VIN": "Power" },
            "netclass_patterns": [ { "pattern": "/*", "netclass": "Power" } ]
        }
    });
    let r = NetRules::from_project(Some(&project));
    assert_eq!(r.class_of("/CLK"), "Fast");
    assert_eq!(r.class_of("/VIN"), "Power");
    assert_eq!(r.class_of("/OTHER"), "Power");
}

#[test]
fn review_l6_a_crossing_counts_once_per_part() {
    // Two airwires from U1 that cross each other: one crossing, U1 counted once.
    let extra = format!("{}{}{}", qfn("U1", 10.0, 10.0, 4, "GNDX"), part("R1", 17.0, 9.0, "U1_W1", "Q"), part("R2", 3.0, 9.0, "U1_E2", "Q2"));
    let m = model(20.0, 20.0, &extra);
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_eq!(out["crossings"]["crossings"], 1);
    let u1 = out["crossings"]["crossings_by_part"].as_array().unwrap().iter().find(|p| p["reference"] == "U1").unwrap();
    assert_eq!(u1["crossings"], 1, "{}", out["crossings"]);
}

#[test]
fn review_l9_the_edge_band_is_not_charged_a_clearance_twice() {
    // 20 mm wide board, 0.5 mm edge clearance, nothing else on the line:
    // free 0.5..19.5 = 19 mm, both ends on the edge band. 48 tracks need
    // 48·0.2 + 47·0.2 = 19.0 mm, so 48 fit; charging s at the edges again gave 47.
    let project = json!({ "board": { "design_settings": { "rules": { "min_copper_edge_clearance": 0.5 } } } });
    let r = NetRules::from_project(Some(&project));
    let m = model(20.0, 20.0, &crossing_nets(1));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let out = analyse(&m, &r, &airwires, None, &options()).unwrap();
    let cut = out["cuts"]["worst"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["axis"] == "horizontal" && (5.0..15.0).contains(&c["at"].as_f64().unwrap()))
        .expect("a horizontal cut clear of the parts");
    assert_eq!(cut["capacity_lanes_per_layer"], json!([48, 48]), "{cut}");
}

#[test]
fn review_l7_channel_cuts_span_only_the_gap() {
    let m = model(20.0, 20.0, &channel_parts());
    // An airwire left of A1's copper (x = 6) is not in the gap (7.25..9.5).
    let airwires = vec![wire("W0", (6.0, 1.0), (6.0, 19.0)), wire("W1", (9.0, 1.0), (9.0, 19.0))];
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    let channel = out["channels"].as_array().unwrap().iter().find(|c| c["between"] == json!(["A1", "A2"])).unwrap();
    assert_eq!(channel["demand_airwires"], 1, "{channel}");
    assert_eq!((channel["from"].as_f64().unwrap(), channel["to"].as_f64().unwrap()), (7.25, 9.5));
}


// ─── Follow-up (re-review of 457f664) ───────────────────────────────────────

/// F.Cu / In1.Cu (power, GND plane) / In2.Cu (signal, flooded with `flood`) /
/// B.Cu, a QFN whose centre pad carries a signal net to a resistor.
fn flooded_inner_board(flood: bool) -> BoardModel {
    let zone = if flood { "(zone (net \"GND\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20))))" } else { "" };
    let text = format!(
        "(kicad_pcb (version 20260206) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (6 \"In2.Cu\" signal) (2 \"B.Cu\" power) (25 \"Edge.Cuts\" user)) \
         (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\")) {}{} \
         (zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20)))) {zone})",
        qfn("U1", 10.0, 10.0, 4, "SIG"),
        part("R1", 3.0, 10.0, "SIG", "GND")
    );
    BoardModel::read(&parse_sexp(&text).unwrap())
}

#[test]
fn followup_n1_a_flooded_signal_typed_inner_layer_never_proves_doom() {
    // Routing layers: F.Cu, and In2.Cu if its flood is read as routable. The
    // centre pad needs a second layer: favourable reading → no doom.
    let m = flooded_inner_board(true);
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_ne!(out["verdict"], "doomed", "{:?}", reasons(&out));
    assert_eq!(out["rules"]["ambiguous_plane_layers"], json!(["In2.Cu"]));
    assert_eq!(out["rules"]["proof_layers"], json!(["F.Cu", "In2.Cu"]));
    assert_eq!(out["rules"]["signal_layers"], json!(["F.Cu"]), "advisory metrics read it as a plane");
    assert!(out["rules"]["ambiguous_plane_layers_note"].as_str().unwrap().contains("layer type to power"));
    let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["threshold"]["id"] == "escape.ambiguous_layers").expect("tight, with the layer named");
    assert!(reason["detail"].as_str().unwrap().contains("In2.Cu"));
    // Without the flood In2.Cu is an ordinary routing layer: no ambiguity.
    let m = flooded_inner_board(false);
    let out = analyse(&m, &rules(), &mst_airwires(&m), None, &options()).unwrap();
    assert_eq!(out["rules"]["signal_layers"], json!(["F.Cu", "In2.Cu"]));
    assert!(out["rules"]["ambiguous_plane_layers"].as_array().unwrap().is_empty());
}

#[test]
fn followup_n1_the_cut_proof_reads_the_flood_as_routable() {
    // A keep-out wall on F.Cu only, gap 1 mm: on F.Cu alone 6 nets cannot
    // cross, but In2.Cu (flooded, signal-typed) could carry them.
    let text = format!(
        "(kicad_pcb (version 20260206) (layers (0 \"F.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" power) (25 \"Edge.Cuts\" user)) \
         (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\")) {} \
         (zone (layers \"F.Cu\") (keepout (tracks not_allowed) (vias not_allowed)) (polygon (pts (xy -1 9.5) (xy 19 9.5) (xy 19 10.5) (xy -1 10.5)))) \
         (zone (net \"GND\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20)))))",
        crossing_nets(6)
    );
    let m = BoardModel::read(&parse_sexp(&text).unwrap());
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('V')).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert_ne!(out["verdict"], "doomed", "{:?}", reasons(&out));
    assert!(out["cuts"]["doomed"].as_array().unwrap().is_empty());
    assert!(reasons(&out).contains(&("cuts".to_string(), "tight".to_string())), "advisory: the F.Cu-only cut is over: {:?}", reasons(&out));
}

#[tokio::test]
async fn followup_n3_a_fully_routed_group_is_fine_with_a_note() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.kicad_pcb");
    let extra = format!(
        "{}{}(segment (start 4.8 10) (end 15.2 10) (width 0.2) (layer \"F.Cu\") (net \"N\"))",
        part("R1", 4.0, 10.0, "A", "N"),
        part("R2", 16.0, 10.0, "N", "B")
    );
    std::fs::write(&path, board_text(20.0, 20.0, &extra)).unwrap();
    let ctx = crate::tools::ToolContext::new(crate::tools::ServerConfig::default(), std::sync::Arc::new(crate::router::ToolRouter::new()));
    let r = handle_check_routability(&json!({ "board": path, "airwires": "mst", "nets": ["N"] }), &ctx).await.unwrap();
    let crate::mcp::protocol::ToolContent::Text { text } = &r.content[0] else { panic!() };
    assert!(!r.is_error, "{text}");
    let out: Value = serde_json::from_str(text).unwrap();
    assert_eq!(out["verdict"], "fine");
    assert!(out["group"]["note"].as_str().unwrap().contains("nothing left to route"), "{}", out["group"]);
}

#[test]
fn followup_n4_via_lists_follow_layers_needed_at_the_fab_minimum() {
    // 0.5 mm QFN, 0.25 mm pads: C = 0 at 0.2/0.2 but 1 at 0.075/0.075. The
    // centre pad's net fits a channel when necked down.
    let project = json!({
        "net_settings": { "classes": [ { "name": "Default", "track_width": 0.2, "clearance": 0.2 } ] },
        "board": { "design_settings": { "rules": { "min_track_width": 0.075, "min_clearance": 0.075 } } }
    });
    let fine_process = NetRules::from_project(Some(&project));
    let m = model(20.0, 20.0, &format!("{}{}", qfn("U1", 10.0, 10.0, 4, "SIG"), part("R1", 3.0, 10.0, "SIG", "Z")));
    let one = Options { signal_layers: Some(vec!["F.Cu".into()]), ..options() };
    let out = analyse(&m, &fine_process, &mst_airwires(&m), None, &one).unwrap();
    let u1 = out["escape"].as_array().unwrap().iter().find(|e| e["reference"] == "U1").unwrap();
    assert_eq!(u1["layers_needed"], 1, "{u1}");
    assert!(u1["interior_needs_via"].as_array().unwrap().is_empty(), "{u1}");
    assert_eq!(u1["interior_needs_via_at_class_rules_only"][0]["net"], "SIG", "{u1}");
    assert_eq!(u1["needs_neck_down"], true);
    assert_ne!(out["verdict"], "doomed");
}

#[test]
fn followup_n5_pin_to_pin_across_the_part_stays_demand() {
    // W1 and E2 share a net; the straight stub between them crosses the
    // centre pad (another net), so it is escape demand on both sides.
    let extra = qfn("U1", 10.0, 10.0, 4, "GNDX").replace("(net \"U1_E2\")", "(net \"U1_W1\")");
    let m = model(20.0, 20.0, &extra);
    let airwires = mst_airwires(&m);
    assert!(airwires.iter().any(|w| w.net == "U1_W1"), "{airwires:?}");
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    let u1 = out["escape"].as_array().unwrap().iter().find(|e| e["reference"] == "U1").unwrap();
    for faces in ["west", "east"] {
        let side = u1["sides"].as_array().unwrap().iter().find(|s| s["faces"] == faces).unwrap();
        assert_eq!(side["demand_pads"], 1, "{faces}: {side}");
    }
}

/// Tier 2 review H3: an open airwire whose line crosses other nets' copper
/// on every routing layer gives `tight`, with the blocking nets as rip-up
/// candidates and the group to route again.
#[test]
fn review_h3_an_airwire_blocked_on_every_layer_names_the_nets_to_rip_up() {
    let blockers = "(segment (start 10 2) (end 10 18) (width 0.2) (layer \"F.Cu\") (net \"X\")) \
                    (segment (start 11 2) (end 11 18) (width 0.2) (layer \"B.Cu\") (net \"Y\"))";
    let m = model(20.0, 20.0, &format!("{}{}{blockers}", part("R1", 3.0, 10.0, "A", "N"), part("R2", 17.0, 10.0, "N", "B")));
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net == "N").collect();
    assert_eq!(airwires.len(), 1);
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert_eq!(out["verdict"], "tight", "{:?}", reasons(&out));
    let reason = out["reasons"].as_array().unwrap().iter().find(|r| r["threshold"]["id"] == "crossings.blocked_everywhere").expect("blocked reason");
    assert!(reason["detail"].as_str().unwrap().contains("X, Y"), "{reason}");
    let action = out["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "rip_up_and_reroute").expect("rip-up action");
    assert_eq!(action["rip_up_nets"], json!([{ "net": "X", "blocks": ["N"], "supply": false }, { "net": "Y", "blocks": ["N"], "supply": false }]));
    assert_eq!(action["then_route_group"], json!(["N", "X", "Y"]));
    // Pass 27 (N1): one plan. The grouped pass leads; the rip-up is its fallback.
    let advice = out["recommendation"].as_str().unwrap();
    assert!(advice.starts_with("Tight") && advice.contains("the fallback is to rip up X, Y"), "{advice}");
    // A locked blocker (or a pair half, a USB net) is never proposed, only listed.
    let locked_x = blockers.replacen("(net \"X\"))", "(net \"X\") (locked yes) (uuid \"tx\"))", 1);
    let m2 = model(20.0, 20.0, &format!("{}{}{locked_x}", part("R1", 3.0, 10.0, "A", "N"), part("R2", 17.0, 10.0, "N", "B")));
    let aw: Vec<Airwire> = mst_airwires(&m2).into_iter().filter(|w| w.net == "N").collect();
    let out2 = analyse(&m2, &rules(), &aw, None, &options()).unwrap();
    let a2 = out2["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "rip_up_and_reroute").unwrap();
    assert_eq!(a2["rip_up_nets"], json!([{ "net": "Y", "blocks": ["N"], "supply": false }]), "{a2}");
    assert_eq!(a2["protected_blockers"], json!([{ "net": "X", "protected": "locked", "blocks": ["N"] }]));
    assert!(!out2["recommendation"].as_str().unwrap().contains("rip up X"), "{}", out2["recommendation"]);
    // Pass 37: a replayed blocker is protected like a locked one.
    let mut replayed = options();
    replayed.replayed = ["X".to_string()].into_iter().collect();
    let out3 = analyse(&m, &rules(), &airwires, None, &replayed).unwrap();
    let a3 = out3["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "rip_up_and_reroute").unwrap();
    assert_eq!(a3["rip_up_nets"], json!([{ "net": "Y", "blocks": ["N"], "supply": false }]), "{a3}");
    assert_eq!(a3["protected_blockers"], json!([{ "net": "X", "protected": "replayed", "blocks": ["N"] }]));
    // Blocked on one layer only: no such reason.
    let one = model(20.0, 20.0, &format!("{}{}{}", part("R1", 3.0, 10.0, "A", "N"), part("R2", 17.0, 10.0, "N", "B"), "(segment (start 10 2) (end 10 18) (width 0.2) (layer \"F.Cu\") (net \"X\"))"));
    let airwires: Vec<Airwire> = mst_airwires(&one).into_iter().filter(|w| w.net == "N").collect();
    let out = analyse(&one, &rules(), &airwires, None, &options()).unwrap();
    assert!(!out["reasons"].as_array().unwrap().iter().any(|r| r["threshold"]["id"] == "crossings.blocked_everywhere"));
}

/// Tier 2 review M3: one resolver for every tool: assignments, then
/// patterns, then Default, the width raised to a `.kicad_dru` minimum that
/// names the net (the form apply_design_intent writes, layer-limited or
/// not), and the class via.
#[test]
fn review_m3_one_rule_resolver_reads_assignments_patterns_and_the_dru() {
    let project = json!({
        "net_settings": {
            "classes": [
                { "name": "Default", "track_width": 0.2, "clearance": 0.2, "via_diameter": 0.6, "via_drill": 0.3 },
                { "name": "Power", "track_width": 0.15, "clearance": 0.25, "via_diameter": 0.8, "via_drill": 0.4 }
            ],
            "netclass_assignments": { "VBUS": "Power" },
            "netclass_patterns": [ { "pattern": "+*", "netclass": "Power" } ]
        }
    });
    let dru = "(version 1)\n(rule \"intent: width VBUS\"\n  (condition \"A.NetName == 'VBUS'\")\n  (constraint track_width (min 0.5mm)))\n\
               (rule \"intent: impedance /D_N//D_P F.Cu\"\n  (layer \"F.Cu\")\n  (condition \"A.NetName == '/D_N' || A.NetName == '/D_P'\")\n  (constraint track_width (min 0.25mm) (opt 0.3mm)))\n\
               (rule \"not this\"\n  (condition \"A.NetName != 'GND'\")\n  (constraint track_width (min 0.9mm)))\n\
               (rule \"fab\"\n  (condition \"A.Type == 'track'\")\n  (constraint track_width (min 0.127mm)))\n";
    let r = NetRules::from_project(Some(&project)).with_dru(dru);
    assert_eq!(r.class_of("VBUS"), "Power");
    assert_eq!(r.class_rule("VBUS"), (0.15, 0.25));
    assert_eq!(r.rule("VBUS"), (0.5, 0.25), "the dru minimum wins over the class width");
    assert_eq!(r.dru_width("VBUS"), Some((0.5, "intent: width VBUS")));
    assert_eq!(r.rule("/D_P"), (0.25, 0.2));
    assert_eq!(r.rule("GND"), (0.2, 0.2), "a != condition names no net");
    assert_eq!(r.rule("+5V").0, 0.15);
    assert_eq!(r.via("+5V"), Some((0.8, 0.4)));
    assert_eq!(r.via("/X"), Some((0.6, 0.3)));
    // Review Low 8: NetClass width rules and clearance rules on either item.
    let more = "(version 1)\n(rule \"power width\"\n  (condition \"A.NetClass == 'Power'\")\n  (constraint track_width (min 0.4mm)))\n\
                (rule \"keep away\"\n  (condition \"A.NetName == '/X' || B.NetName == '/Y'\")\n  (constraint clearance (min 0.3mm)))\n";
    let r = NetRules::from_project(Some(&project)).with_dru(more);
    assert_eq!(r.rule("+5V"), (0.4, 0.25), "class width rule");
    assert_eq!(r.dru_width("+5V"), Some((0.4, "power width")));
    assert_eq!((r.rule("/X").1, r.rule("/Y").1, r.rule("/Z").1), (0.3, 0.3, 0.2));
}

/// Pass 26 final check (Lows): an outer-only plane net (intent role
/// `plane`, GND poured on B.Cu) cannot be fanned out, so its open pads get
/// `join_outer_plane_pads` (route_path, or the no_plane exception); and an
/// airwire that ends on a left-out pad's own track is fan-out work, not
/// demand.
#[test]
fn final_check_outer_only_plane_pads_and_track_ended_airwires() {
    let intent: crate::tools::design_intent::DesignIntent =
        serde_json::from_value(json!({"schema": 1, "nets": {"GND": {"role": "plane"}}})).unwrap();
    let pour = "(zone (net \"GND\") (layers \"B.Cu\") (polygon (pts (xy 0 15) (xy 20 15) (xy 20 20) (xy 0 20))) \
                (filled_polygon (layer \"B.Cu\") (pts (xy 0 15) (xy 20 15) (xy 20 20) (xy 0 20))))";
    let stub = "(segment (start 3.2 10) (end 6 10) (width 0.2) (layer \"F.Cu\") (net \"GND\") (uuid \"g1\"))";
    let text = board_text(20.0, 20.0, &format!("{}{}{pour}{stub}", part("R1", 4.0, 10.0, "GND", "A"), part("R2", 16.0, 10.0, "B", "GND")));
    let m = BoardModel::read_with_intent(&parse_sexp(&text).unwrap(), &intent);
    assert_eq!(m.plane.nets.nets["GND"].disposition, crate::tools::plane_status::Disposition::KeptNoInnerPlane);
    let gnd: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net == "GND").collect();
    assert!(!gnd.is_empty());
    let out = analyse(&m, &rules(), &gnd, None, &options()).unwrap();
    let action = out["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "join_outer_plane_pads").expect("outer-plane action");
    assert_eq!(action["tool"], "route_path");
    assert!(action["why"].as_str().unwrap().contains("no_plane"));
    assert!(!out["needs_action"].as_array().unwrap().iter().any(|a| a["action"] == "fan_out_kept_plane_net_pads"));
    assert_eq!(out["airwires"]["demand"], 0, "GND's airwires are fan-out work: {}", out["airwires"]);
    // An airwire from R1.1's own stub end (no pad) to the pour.
    let track_ended = vec![Airwire { net: "GND".into(), a: end(6.0, 10.0, EndLayers::One("F.Cu".into())), b: end(10.0, 17.0, EndLayers::One("B.Cu".into())) }];
    let out = analyse(&m, &rules(), &track_ended, None, &options()).unwrap();
    assert_eq!((out["airwires"]["demand"].as_u64(), out["airwires"]["plane_net_airwires"].as_u64()), (Some(0), Some(1)), "{}", out["airwires"]);
}

/// Pass 27 (N1), following the tool's own advice: rip up what it names, let
/// the reroute come back the same way (the worst case the live run saw), call
/// again with `previous_state`. The open set did not shrink, so the tool must
/// say stop and must not name the nets it just had routed; if the airwire
/// does route, the open set shrinks and there is nothing to stop.
#[test]
fn n1_rip_up_advice_followed_converges_or_says_stop() {
    let parts = format!("{}{}", part("R1", 3.0, 10.0, "A", "N"), part("R2", 17.0, 10.0, "N", "B"));
    let blockers = "(segment (start 10 2) (end 10 18) (width 0.2) (layer \"F.Cu\") (net \"X\")) \
                    (segment (start 11 2) (end 11 18) (width 0.2) (layer \"B.Cu\") (net \"Y\"))";
    let run = |extra: &str, previous: Option<Value>| {
        let m = model(20.0, 20.0, &format!("{parts}{extra}"));
        let aw: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net == "N").collect();
        analyse(&m, &rules(), &aw, None, &Options { previous, ..options() }).unwrap()
    };
    let first = run(blockers, None);
    let advice = first["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "rip_up_and_reroute").unwrap();
    let ripped: Vec<String> = advice["rip_up_nets"].as_array().unwrap().iter().map(|r| r["net"].as_str().unwrap().to_string()).collect();
    assert_eq!(ripped, ["X", "Y"]);
    // Followed: X and Y ripped and routed again along the same lines; N still open.
    // Review D5: the caller says it ran the advice (`rerouted: true`).
    let mut followed = first["rip_up_state"].clone();
    followed["rerouted"] = json!(true);
    let second = run(blockers, Some(followed.clone()));
    let names: Vec<&str> = second["needs_action"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap()).collect();
    assert!(names.contains(&"stop_rip_up") && !names.contains(&"rip_up_and_reroute"), "{names:?}");
    let stop = second["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "stop_rip_up").unwrap();
    assert_eq!(stop["tool"], "route_path");
    assert_eq!(stop["route_by_hand"].as_array().unwrap().len(), 1);
    assert!(second["recommendation"].as_str().unwrap().starts_with("Stop ripping up"), "{}", second["recommendation"]);
    assert!(!second["recommendation"].as_str().unwrap().contains("rip up X"));
    // Followed, and N routed this time: the open set shrank; no stop, no rip-up.
    let routed = format!("{blockers}(segment (start 3.8 10) (end 16.2 10) (width 0.2) (layer \"F.Cu\") (net \"N\"))");
    let m = model(20.0, 20.0, &format!("{parts}{routed}"));
    let third = analyse(&m, &rules(), &[], None, &Options { previous: Some(followed), ..options() }).unwrap();
    assert!(third["needs_action"].as_array().unwrap().iter().all(|a| a["action"] != "stop_rip_up" && a["action"] != "rip_up_and_reroute"), "{}", third["needs_action"]);
}

/// Pass 31 (board run #11): the tight tiebreak's group is data, the same
/// nets the sentence names; other verdicts carry null.
#[test]
fn the_tiebreak_group_is_a_structured_field() {
    let mut extra = String::new();
    for i in 0..4 {
        extra.push_str(&part(&format!("L{i}"), 5.0, 4.0 + 4.0 * i as f64, &format!("N{i}"), "X"));
        extra.push_str(&part(&format!("R{i}"), 15.0, 16.0 - 4.0 * i as f64, &format!("N{i}"), "Y"));
    }
    let m = model(20.0, 20.0, &extra);
    let airwires: Vec<Airwire> = mst_airwires(&m).into_iter().filter(|w| w.net.starts_with('N')).collect();
    let out = analyse(&m, &rules(), &airwires, None, &options()).unwrap();
    assert_eq!(out["verdict"], "tight");
    let recommendation = out["recommendation"].as_str().unwrap();
    assert!(recommendation.contains("tiebreaker"), "{recommendation}");
    let nets: Vec<&str> = out["tiebreak"]["nets"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
    assert!(!nets.is_empty());
    assert!(recommendation.contains(&serde_json::to_string(&out["tiebreak"]["nets"]).unwrap()), "the sentence names the same group: {recommendation}");
    assert_eq!(out["tiebreak"]["export_args"]["nets"], out["tiebreak"]["nets"]);
    assert_eq!(out["tiebreak"]["import_args"]["accept"], "per_net");
    // The key order keeps tiebreak beside the recommendation.
    let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
    assert_eq!(keys[..3], ["verdict", "recommendation", "tiebreak"]);
    // Fine: no tiebreak.
    let empty = model(20.0, 20.0, "");
    let fine = analyse(&empty, &rules(), &[], None, &options()).unwrap();
    assert!(fine["tiebreak"].is_null(), "{}", fine["verdict"]);
}

/// Review H-L2: the fab rules' board-wide spacing floors (physical
/// clearance, no net) raise a smaller class clearance for planning; a rule
/// for pads or plated holes only, or one naming a net, is no floor.
#[test]
fn a_board_wide_fab_floor_raises_a_smaller_class_clearance() {
    let project = json!({"net_settings": {"classes": [{"name": "Default", "track_width": 0.15, "clearance": 0.15}]}});
    let dru = "(version 1)
(rule \"fab: jlcpcb track spacing, outer\"
  (severity error)
  (layer outer)
  (condition \"A.Type == 'track' && B.Type == A.Type && A.Net != B.Net\")
  (constraint physical_clearance (min 0.127mm)))
(rule \"fab: jlcpcb track to pad\"
  (severity error)
  (condition \"A.Type == 'pad' && B.Type == 'track' && A.Net != B.Net\")
  (constraint physical_clearance (min 0.2mm)))
(rule \"fab: jlcpcb pad/via to pad/via\"
  (condition \"A.isPlated() && B.isPlated() && A.Net != B.Net\")
  (constraint physical_clearance (min 0.3mm)))
(rule \"pads\"
  (condition \"A.Type == 'pad' && B.Type == 'pad'\")
  (constraint clearance (min 0.4mm)))
(rule \"hv\"
  (condition \"A.NetName == '/HV'\")
  (constraint clearance (min 0.5mm)))
";
    let r = NetRules::from_project(Some(&project)).with_dru(dru);
    assert_eq!(r.clearance_floor(), Some((0.2, "fab: jlcpcb track to pad")));
    assert_eq!(r.rule("/SIG"), (0.15, 0.2), "planned at the floor, not the class 0.15");
    assert_eq!(r.rule("/HV"), (0.15, 0.5), "a net's own rule still wins when larger");
    assert_eq!(r.class_rule("/SIG"), (0.15, 0.15), "the class itself is unchanged");
    assert_eq!(NetRules::from_project(Some(&project)).clearance_floor(), None);
}

/// Review R3-M2 / R3-L1 (the reviewer's probe as assertions): only a rule
/// on item types alone (any case), on every layer, is the planning floor;
/// class, region, part, pair, zone, graphic and layer rules are listed as
/// not applied, with why.
#[test]
fn only_rules_on_item_types_on_every_layer_are_the_planning_floor() {
    let cases: &[(&str, &str, Option<f64>)] = &[
        ("fab track to pad", "(condition \"A.Type == 'pad' && B.Type == 'track' && A.Net != B.Net\") (constraint physical_clearance (min 0.2mm))", Some(0.2)),
        ("capital types", "(condition \"A.Type == 'Pad' && B.Type == 'Track'\") (constraint clearance (min 0.3mm))", Some(0.3)),
        ("no condition", "(constraint clearance (min 0.25mm))", Some(0.25)),
        ("hasNetclass", "(condition \"A.hasNetclass('HV')\") (constraint clearance (min 1.5mm))", None),
        ("insideArea", "(condition \"A.insideArea('HV')\") (constraint clearance (min 1.5mm))", None),
        ("intersectsCourtyard", "(condition \"A.intersectsCourtyard('U3')\") (constraint clearance (min 0.6mm))", None),
        ("track to zone", "(condition \"A.Type == 'track' && B.Type == 'zone'\") (constraint clearance (min 0.5mm))", None),
        ("track to graphic", "(condition \"A.Type == 'track' && B.Type == 'graphic'\") (constraint physical_clearance (min 0.8mm))", None),
        ("inDiffPair", "(condition \"A.inDiffPair('*')\") (constraint clearance (min 0.4mm))", None),
        ("via to via", "(condition \"A.Type == 'via' && B.Type == 'via'\") (constraint clearance (min 0.7mm))", None),
        ("one layer", "(layer \"In1.Cu\") (constraint clearance (min 0.4mm))", None),
        ("or", "(condition \"A.Type == 'track' || A.Type == 'zone'\") (constraint clearance (min 0.4mm))", None),
    ];
    for (what, body, floor) in cases {
        let r = NetRules::from_project(None).with_dru(&format!("(version 1)\n(rule \"{what}\" {body})\n"));
        assert_eq!(r.clearance_floor().map(|(mm, _)| mm), *floor, "{what}");
        let report = r.floor_report();
        if floor.is_none() {
            let listed = report["not_applied"].as_array().unwrap();
            assert_eq!(listed.len(), 1, "{what}: {report}");
            assert_eq!(listed[0]["rule"], *what, "{what}: {report}");
            assert!(listed[0]["why"].as_str().is_some_and(|w| !w.is_empty()), "{what}: {report}");
        } else {
            assert_eq!(report["applied"]["rule"], *what, "{what}: {report}");
        }
    }
    // A net's own rule is the net's, not a floor nor "not applied".
    let named = NetRules::from_project(None).with_dru("(version 1)\n(rule \"hv\" (condition \"A.NetClass == 'HV'\") (constraint clearance (min 1.5mm)))\n");
    assert_eq!(named.clearance_floor(), None);
    assert_eq!(named.floor_report()["not_applied"], json!([]));
}

/// Review R3-M2: the caller declines the floor (intent clearance_floor:
/// "class"): planning at class clearance, the report says so.
#[test]
fn a_declined_floor_plans_at_class_clearance_and_says_so() {
    let project = json!({"net_settings": {"classes": [{"name": "Default", "track_width": 0.15, "clearance": 0.15}]}});
    let dru = "(version 1)\n(rule \"fab: jlcpcb track to pad\" (condition \"A.Type == 'pad' && B.Type == 'track' && A.Net != B.Net\") (constraint physical_clearance (min 0.2mm)))\n";
    let r = NetRules::from_project(Some(&project)).with_dru(dru).declining_floor();
    assert_eq!(r.rule("/SIG"), (0.15, 0.15));
    assert_eq!(r.clearance_floor(), None);
    let report = r.floor_report();
    assert_eq!(report["declined"], json!(true));
    assert_eq!(report["found"]["rule"], "fab: jlcpcb track to pad");
    assert!(report["note"].as_str().unwrap().contains("backstop"), "{report}");
    // Through the intent file beside the board.
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("b.kicad_pcb");
    std::fs::write(&board, "(kicad_pcb)").unwrap();
    std::fs::write(board.with_extension("kicad_pro"), project.to_string()).unwrap();
    std::fs::write(board.with_extension("kicad_dru"), dru).unwrap();
    assert_eq!(NetRules::for_board(&board).unwrap().rule("/SIG"), (0.15, 0.2), "default: the floor");
    std::fs::write(dir.path().join("b.intent.json"), r#"{"schema": 1, "clearance_floor": "class"}"#).unwrap();
    assert_eq!(NetRules::for_board(&board).unwrap().rule("/SIG"), (0.15, 0.15), "declined");
}
