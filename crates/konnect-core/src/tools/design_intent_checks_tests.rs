//! check_design_intent's length, skew and impedance checks against boards
//! that only look done (whole-fork review B-F4, B-F5, B-F6).
use super::*;

const LAYERS4: &str = "(general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (6 \"In2.Cu\" power) (2 \"B.Cu\" signal))";

fn seg(net: &str, layer: &str, w: f64, (x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
    format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width {w}) (layer \"{layer}\") (net \"{net}\"))")
}

fn part(reference: &str, (x, y): (f64, f64), pads: &[(&str, &str, f64, f64)]) -> String {
    let pads: String = pads
        .iter()
        .map(|(n, net, dx, dy)| format!("(pad \"{n}\" smd rect (at {dx} {dy}) (size 0.5 0.5) (layers \"F.Cu\") (net \"{net}\"))"))
        .collect();
    format!("(footprint \"X\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{reference}\") {pads})")
}

fn board(body: &str) -> SexpNode {
    konnect_sexp::parse_sexp(&format!("(kicad_pcb {LAYERS4} {body})")).unwrap()
}

fn clk_intent(max: f64) -> DesignIntent {
    let mut i = DesignIntent { schema: 1, ..Default::default() };
    i.nets.insert("CLK".into(), NetIntent { role: "signal".into(), max_length_mm: Some(max), ..Default::default() });
    i
}

/// Reviewer's counterexample: a length limit "passed" on a net that is only a
/// 2 mm stub of a 30 mm connection.
#[test]
fn length_is_not_passed_on_a_partly_routed_net() {
    let i = clk_intent(10.0);
    let pads = [part("U1", (0.0, 0.0), &[("1", "CLK", 0.0, 0.0)]), part("U2", (30.0, 0.0), &[("1", "CLK", 0.0, 0.0)])].join(" ");
    let tree = board(&format!("{pads} {}", seg("CLK", "F.Cu", 0.2, (0.0, 0.0), (2.0, 0.0))));
    let c = check_board(&tree, &i).into_iter().find(|c| c.kind == "length").unwrap();
    assert_eq!(c.status, "unverified", "{:?}", c.measured);
    assert_eq!(c.measured["pads_joined"], false);
    assert_eq!(c.measured["unjoined_pads"], json!(["U2.1"]), "{:?}", c.measured);
    // The same stub already longer than the limit fails: the length can only
    // be a lower bound.
    let c = check_board(&tree, &clk_intent(1.5)).into_iter().find(|c| c.kind == "length").unwrap();
    assert_eq!(c.status, "fail", "{:?}", c.measured);
    // Routed through (two segments meeting at a via-less corner): pass.
    let whole = board(&format!("{pads} {} {}", seg("CLK", "F.Cu", 0.2, (0.0, 0.0), (15.0, 0.0)), seg("CLK", "F.Cu", 0.2, (15.0, 0.0), (30.0, 0.0))));
    let c = check_board(&whole, &clk_intent(40.0)).into_iter().find(|c| c.kind == "length").unwrap();
    assert_eq!(c.status, "pass", "{:?}", c.measured);
    assert_eq!(c.measured["pads_joined"], true);
    // A gap of 1 mm in the middle: not joined.
    let gapped = board(&format!("{pads} {} {}", seg("CLK", "F.Cu", 0.2, (0.0, 0.0), (14.0, 0.0)), seg("CLK", "F.Cu", 0.2, (15.0, 0.0), (30.0, 0.0))));
    let c = check_board(&gapped, &clk_intent(40.0)).into_iter().find(|c| c.kind == "length").unwrap();
    assert_eq!(c.status, "unverified", "{:?}", c.measured);
    // Across layers through a via: joined.
    let via = "(via (at 15 0) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"CLK\"))";
    let layered = board(&format!("{pads} {via} {} {}", seg("CLK", "F.Cu", 0.2, (0.0, 0.0), (15.0, 0.0)), seg("CLK", "B.Cu", 0.2, (15.0, 0.0), (30.0, 0.0))));
    let pads_tht = pads.replace("smd rect", "thru_hole circle (drill 0.4)").replace("(layers \"F.Cu\")", "(layers \"*.Cu\")");
    let layered_tht = board(&format!("{pads_tht} {via} {} {}", seg("CLK", "F.Cu", 0.2, (0.0, 0.0), (15.0, 0.0)), seg("CLK", "B.Cu", 0.2, (15.0, 0.0), (30.0, 0.0))));
    let c = check_board(&layered, &clk_intent(40.0)).into_iter().find(|c| c.kind == "length").unwrap();
    // U2's SMD pad is on F.Cu and the B.Cu track ends on it from below: not joined.
    assert_eq!(c.status, "unverified", "{:?}", c.measured);
    let c = check_board(&layered_tht, &clk_intent(40.0)).into_iter().find(|c| c.kind == "length").unwrap();
    assert_eq!(c.status, "pass", "{:?}", c.measured);
}

/// Skew compares two whole routes only.
#[test]
fn skew_is_not_passed_while_one_half_of_the_pair_is_partly_routed() {
    let mut i = DesignIntent { schema: 1, ..Default::default() };
    for (net, other) in [("D_P", "D_N"), ("D_N", "D_P")] {
        i.nets.insert(net.into(), NetIntent { role: "diff_pair".into(), pair: Some(other.into()), max_skew_mm: Some(5.0), ..Default::default() });
    }
    let pads = [
        part("U1", (0.0, 0.0), &[("1", "D_P", 0.0, 0.0), ("2", "D_N", 0.0, 1.0)]),
        part("J1", (20.0, 0.0), &[("1", "D_P", 0.0, 0.0), ("2", "D_N", 0.0, 1.0)]),
    ]
    .join(" ");
    let p = seg("D_P", "F.Cu", 0.2, (0.0, 0.0), (20.0, 0.0));
    let n_full = seg("D_N", "F.Cu", 0.2, (0.0, 1.0), (20.0, 1.0));
    let n_part = seg("D_N", "F.Cu", 0.2, (0.0, 1.0), (17.0, 1.0));
    let skew = |body: String| check_board(&board(&body), &i).into_iter().find(|c| c.kind == "skew").unwrap();
    let c = skew(format!("{pads} {p} {n_full}"));
    assert_eq!(c.status, "pass", "{:?}", c.measured);
    let c = skew(format!("{pads} {p} {n_part}"));
    assert_eq!(c.status, "unverified", "3 mm short of J1.2, skew 3 mm < 5 mm: {:?}", c.measured);
    assert_eq!(c.measured["unjoined_pads"], json!(["J1.2"]));
}

fn usb_pair_intent() -> DesignIntent {
    let mut i = DesignIntent { schema: 1, ..Default::default() };
    for (net, pair) in [("USB_D_P", "USB_D_N"), ("USB_D_N", "USB_D_P")] {
        i.nets.insert(net.into(), NetIntent { role: "diff_pair".into(), pair: Some(pair.into()), impedance_ohm: Some(90.0), ..Default::default() });
    }
    i.nets.insert("GND".into(), NetIntent { role: "plane".into(), ..Default::default() });
    i.nets.insert("+3V3".into(), NetIntent { role: "plane".into(), ..Default::default() });
    i
}

fn zone(net: &str, layer: &str, outline: &[(f64, f64)], fill: Option<&[(f64, f64)]>) -> String {
    let pts = |p: &[(f64, f64)]| p.iter().map(|(x, y)| format!("(xy {x} {y})")).collect::<Vec<_>>().join(" ");
    let fill = fill.map(|f| format!("(filled_polygon (layer \"{layer}\") (pts {}))", pts(f))).unwrap_or_default();
    format!("(zone (net \"{net}\") (layers \"{layer}\") (connect_pads (clearance 0.3)) (polygon (pts {})) {fill})", pts(outline))
}

fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<(f64, f64)> {
    vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
}

fn pair_width(planes: &str) -> f64 {
    requirements_on(&usb_pair_intent(), Some(&board(planes))).iter().find(|r| r.net == "USB_D_P").unwrap().impedance_widths[0].opt_mm
}

fn impedance(body: &str, net: &str) -> Check {
    check_board(&board(body), &usb_pair_intent()).into_iter().find(|c| c.kind == "impedance" && c.subject == net).unwrap()
}

/// Reviewer's counterexample (B-F5): GND exists under the pair only for
/// x 18..22 of a 39 mm run. The midpoint test called all of it "over the
/// plane"; sampled along the segment it is 35 mm without a reference.
#[test]
fn the_reference_plane_is_sampled_along_the_segment_not_at_its_midpoint() {
    let gnd = rect(18.0, 0.0, 22.0, 50.0);
    let full = rect(0.0, 0.0, 50.0, 50.0);
    let planes = format!("{} {}", zone("GND", "In1.Cu", &gnd, Some(&gnd)), zone("+3V3", "In2.Cu", &full, Some(&full)));
    let w = pair_width(&planes);
    let pitch = w + 0.15;
    let body = format!("{planes} {} {}", seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (40.0, 10.0)), seg("USB_D_N", "F.Cu", w, (1.0, 10.0 + pitch), (40.0, 10.0 + pitch)));
    let z = impedance(&body, "USB_D_P");
    assert_eq!(z.status, "fail", "35 of 39 mm have no GND under F.Cu: {:?}", z.measured);
    let no_plane = z.measured["no_plane_mm"].as_f64().unwrap();
    assert!((no_plane - 35.0).abs() < 0.2, "{:?}", z.measured);
    assert!((z.measured["in_tolerance_mm"].as_f64().unwrap() - 4.0).abs() < 0.2, "{:?}", z.measured);
}

/// B-F5: only the fill counts. A zone outline over the whole board whose fill
/// has a 10 mm void under the pair (a split) is not a reference there, and a
/// zone of a non-plane net does not stand in for the plane.
#[test]
fn only_a_plane_nets_filled_copper_is_a_reference() {
    let full = rect(0.0, 0.0, 50.0, 50.0);
    // GND fill in two pieces with a split at x 15..25.
    let left = rect(0.0, 0.0, 15.0, 50.0);
    let right = rect(25.0, 0.0, 50.0, 50.0);
    let gnd_split = format!(
        "(zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))) (filled_polygon (layer \"In1.Cu\") (pts {})) (filled_polygon (layer \"In1.Cu\") (pts {})))",
        left.iter().map(|(x, y)| format!("(xy {x} {y})")).collect::<Vec<_>>().join(" "),
        right.iter().map(|(x, y)| format!("(xy {x} {y})")).collect::<Vec<_>>().join(" ")
    );
    let v33 = zone("+3V3", "In2.Cu", &full, Some(&full));
    let planes = format!("{gnd_split} {v33}");
    let w = pair_width(&planes);
    let pitch = w + 0.15;
    let pair = format!("{} {}", seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (40.0, 10.0)), seg("USB_D_N", "F.Cu", w, (1.0, 10.0 + pitch), (40.0, 10.0 + pitch)));
    let z = impedance(&format!("{planes} {pair}"), "USB_D_P");
    assert_eq!(z.status, "fail", "{:?}", z.measured);
    assert!((z.measured["no_plane_mm"].as_f64().unwrap() - 10.0).abs() < 0.2, "{:?}", z.measured);
    // The split filled by a signal net's pour on In1: still no plane there.
    let mid = rect(15.0, 0.0, 25.0, 50.0);
    let signal_pour = zone("SIG", "In1.Cu", &mid, Some(&mid));
    let z = impedance(&format!("{planes} {signal_pour} {pair}"), "USB_D_P");
    assert!((z.measured["no_plane_mm"].as_f64().unwrap() - 10.0).abs() < 0.2, "{:?}", z.measured);
    // Solid GND: pass.
    let solid = format!("{} {v33}", zone("GND", "In1.Cu", &full, Some(&full)));
    let z = impedance(&format!("{solid} {pair}"), "USB_D_P");
    assert_eq!(z.status, "pass", "{:?}", z.measured);
    assert_eq!(z.measured["no_plane_mm"].as_f64().unwrap(), 0.0);
    // An unfilled plane zone proves nothing: unverified, with the reason.
    let unfilled = format!("{} {v33}", zone("GND", "In1.Cu", &full, None));
    let z = impedance(&format!("{unfilled} {pair}"), "USB_D_P");
    assert_eq!(z.status, "unverified", "{:?}", z.measured);
    assert!(z.measured["reasons"].to_string().contains("no fill"), "{:?}", z.measured);
}

/// B-F6: uncoupled length beyond the escape is no longer dropped from the
/// judged length without limit. Within 0.25 in (TI SPRAAR7J §3.3) it is
/// reported; beyond it the impedance is unverified, with the fraction.
#[test]
fn a_pair_split_apart_for_most_of_its_length_is_not_passed() {
    let full = rect(0.0, 0.0, 50.0, 50.0);
    let planes = format!("{} {}", zone("GND", "In1.Cu", &full, Some(&full)), zone("+3V3", "In2.Cu", &full, Some(&full)));
    let w = pair_width(&planes);
    let pitch = w + 0.15;
    // Coupled for 20 mm, then N runs 3 mm away for 19 mm (49 % uncoupled).
    let body = format!(
        "{planes} {} {} {} {}",
        seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (40.0, 10.0)),
        seg("USB_D_N", "F.Cu", w, (1.0, 10.0 + pitch), (21.0, 10.0 + pitch)),
        seg("USB_D_N", "F.Cu", w, (21.0, 10.0 + pitch), (21.0, 13.0)),
        seg("USB_D_N", "F.Cu", w, (21.0, 13.0), (40.0, 13.0)),
    );
    let z = impedance(&body, "USB_D_P");
    assert_eq!(z.status, "unverified", "{:?}", z.measured);
    let fraction = z.measured["uncoupled_fraction"].as_f64().unwrap();
    assert!((fraction - 19.0 / 39.0).abs() < 0.01, "{:?}", z.measured);
    assert!(z.detail.contains("SPRAAR7J"), "{}", z.detail);
    // A 5 mm split stays within the allowance: pass, reported.
    let body = format!(
        "{planes} {} {} {} {} {} {}",
        seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (40.0, 10.0)),
        seg("USB_D_N", "F.Cu", w, (1.0, 10.0 + pitch), (30.0, 10.0 + pitch)),
        seg("USB_D_N", "F.Cu", w, (30.0, 10.0 + pitch), (30.0, 13.0)),
        seg("USB_D_N", "F.Cu", w, (30.0, 13.0), (35.0, 13.0)),
        seg("USB_D_N", "F.Cu", w, (35.0, 13.0), (35.0, 10.0 + pitch)),
        seg("USB_D_N", "F.Cu", w, (35.0, 10.0 + pitch), (40.0, 10.0 + pitch)),
    );
    let z = impedance(&body, "USB_D_P");
    assert_eq!(z.status, "pass", "{:?}", z.measured);
    assert!((z.measured["uncoupled_mm"].as_f64().unwrap() - 5.0).abs() < 0.1, "{:?}", z.measured);
    // A short pair, 10 mm, apart for 6 mm: within the 6.35 mm allowance but
    // under half modelled, so unverified as before review B-F6.
    let body = format!(
        "{planes} {} {} {} {}",
        seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (11.0, 10.0)),
        seg("USB_D_N", "F.Cu", w, (1.0, 10.0 + pitch), (5.0, 10.0 + pitch)),
        seg("USB_D_N", "F.Cu", w, (5.0, 10.0 + pitch), (5.0, 13.0)),
        seg("USB_D_N", "F.Cu", w, (5.0, 13.0), (11.0, 13.0)),
    );
    let z = impedance(&body, "USB_D_P");
    assert_eq!(z.status, "unverified", "{:?}", z.measured);
    assert!(z.measured["uncoupled_mm"].as_f64().unwrap() < UNCOUPLED_ALLOWANCE_MM, "{:?}", z.measured);
}

/// B-F5: the void a via of the net itself needs in the plane is the
/// transition, reported apart, not a missing plane.
#[test]
fn the_planes_clearance_around_the_nets_own_via_is_the_transition() {
    let full = rect(0.0, 0.0, 50.0, 50.0);
    // GND fill with a square void of 1.2 mm around each of the via sites at x 20.
    let fill = |cy: f64| -> String {
        // An outline with a slit-connected hole, as KiCad fractures fills.
        format!(
            "(xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50) (xy 0 {s}) (xy 19.4 {s}) (xy 19.4 {b}) (xy 20.6 {b}) (xy 20.6 {a}) (xy 19.4 {a}) (xy 19.4 {s}) (xy 0 {s})",
            a = cy - 0.6,
            b = cy + 0.6,
            s = cy + 0.3
        )
    };
    let planes = format!(
        "(zone (net \"GND\") (layers \"In1.Cu\") (connect_pads (clearance 0.3)) (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))) (filled_polygon (layer \"In1.Cu\") (pts {})))  {}",
        fill(10.0),
        zone("+3V3", "In2.Cu", &full, Some(&full))
    );
    let w = pair_width(&planes);
    let body = format!(
        "{planes} (via (at 20 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"USB_D_P\")) {}",
        seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (20.0, 10.0))
    );
    let mut i = usb_pair_intent();
    for n in ["USB_D_P", "USB_D_N"] {
        i.nets.get_mut(n).unwrap().pair = None;
        i.nets.get_mut(n).unwrap().impedance_ohm = Some(50.0);
    }
    let z = check_board(&board(&body), &i).into_iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_P").unwrap();
    assert_eq!(z.measured["no_plane_mm"].as_f64().unwrap(), 0.0, "{:?}", z.measured);
    assert!(z.measured["transition_mm"].as_f64().unwrap() > 0.5, "{:?}", z.measured);
}

/// Review B-F7: apply_design_intent writes the project file and the rules
/// file together or not at all. A rules file another writer changed after
/// it was read refuses both, and the message says neither was written.
#[tokio::test]
async fn apply_design_intent_writes_both_files_or_neither() {
    let dir = tempfile::tempdir().unwrap();
    let pro = dir.path().join("p.kicad_pro");
    let pro_before = r#"{"meta": {"filename": "p.kicad_pro", "version": 3}, "board": {"design_settings": {}}}"#;
    std::fs::write(&pro, pro_before).unwrap();
    let dru = dir.path().join("p.kicad_dru");
    std::fs::write(&dru, "(version 1)\n").unwrap();
    let mut intent = DesignIntent { schema: 1, ..Default::default() };
    intent.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(1.0), ..Default::default() });
    std::fs::write(dir.path().join("p.intent.json"), serde_json::to_string(&intent).unwrap()).unwrap();
    let h = crate::mcp::handler::McpHandler::new(crate::tools::ServerConfig {
        kicad_cli: String::new(),
        kicad_binary: String::new(),
        ipc_address: String::new(),
        project_dir: None,
        jlcpcb_db_path: None,
        auto_load_toolsets: true,
        eager_toolsets: true,
    })
    .await
    .unwrap();
    let call = |id: u64| {
        let h = &h;
        let pro = pro.clone();
        async move {
            serde_json::to_value(
                h.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "apply_design_intent", "arguments": {"project": pro, "dry_run": false}}}))
                    .await
                    .unwrap(),
            )
            .unwrap()
        }
    };
    // Another writer saves the rules file between the read and the write.
    let theirs = "(version 1)\n(rule \"theirs\" (constraint track_width (min 0.2mm)))\n";
    crate::tools::pcb_board::board_write_hook::set(move |path| std::fs::write(path, theirs).unwrap());
    let r = call(1).await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
    assert!(text.contains("\"conflict\""), "{text}");
    assert!(text.contains("neither the project file nor the rules file"), "{text}");
    assert_eq!(std::fs::read_to_string(&pro).unwrap(), pro_before, "net classes written without their rules");
    assert_eq!(std::fs::read_to_string(&dru).unwrap(), theirs);
    // A retry applies both.
    let r = call(2).await;
    assert_ne!(r["result"]["isError"], true, "{r}");
    assert!(std::fs::read_to_string(&pro).unwrap().contains("intent_"), "net class written");
    let rules = std::fs::read_to_string(&dru).unwrap();
    assert!(rules.contains("intent: width +5V") && rules.contains("theirs"), "{rules}");
    // No journal left behind.
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".konnect-transaction-")));
}

/// Round-1 leftover: no `intent: clearance` rule is written (it replaced
/// the other net's class clearance, kicad-cli C1 in
/// review-fixes-2a-artefacts/intent-clearance); the class carries the value,
/// and a stale rule from an older Konnect is removed on the next apply.
#[test]
fn the_intent_clearance_lives_in_the_net_class_only() {
    let mut i = DesignIntent { schema: 1, ..Default::default() };
    i.nets.insert("HV_IN".into(), NetIntent { role: "signal".into(), clearance_mm: Some(0.5), ..Default::default() });
    let reqs = requirements_on(&i, None);
    let rules = dru_rules(&i, &reqs);
    assert!(rules.keys().all(|k| !k.starts_with("intent: clearance")), "{rules:?}");
    let stale = "(version 1)\n(rule \"intent: clearance HV_IN\"\n  (condition \"A.NetName == 'HV_IN' && B.NetName != 'HV_IN'\")\n  (constraint clearance (min 0.5mm)))\n";
    let merged = merge_dru(Some(stale), &rules);
    assert!(!merged.contains("intent: clearance"), "{merged}");
    let mut project = json!({"net_settings": {"classes": [{"name": "Default", "clearance": 0.2, "track_width": 0.2}], "netclass_patterns": []}});
    merge_netclasses(&mut project, &i, &reqs).unwrap();
    let class = project["net_settings"]["classes"].as_array().unwrap().iter().find(|c| c["name"] == "intent_HV_IN").unwrap().clone();
    assert_eq!(class["clearance"], json!(0.5));
}

/// KiCad matches netclass patterns as wildcards or regular expressions
/// (kicad-cli: `A.B` took AxB, `P+` took PP): each intent pattern is the net
/// name with every metacharacter escaped, and an older unescaped pattern is
/// replaced, not kept beside it. Two nets that map to one class name are
/// refused.
#[test]
fn netclass_patterns_name_exactly_their_net() {
    assert_eq!(netclass_pattern("A.B"), "A\\.B");
    assert_eq!(netclass_pattern("P+(1)[x]{y}|^$"), "P\\+\\(1\\)\\[x\\]\\{y\\}\\|\\^\\$");
    assert_eq!(netclass_pattern("B\\S"), "B\\\\S");
    assert_eq!(netclass_pattern("/USB_D_P"), "/USB_D_P");
    let mut i = DesignIntent { schema: 1, ..Default::default() };
    i.nets.insert("V.BUS".into(), NetIntent { role: "power".into(), current_a: Some(1.0), ..Default::default() });
    let reqs = requirements_on(&i, None);
    let mut project = json!({"net_settings": {"classes": [], "netclass_patterns": [{"netclass": "user", "pattern": "V.BUS"}, {"netclass": "keep", "pattern": "OTHER"}]}});
    merge_netclasses(&mut project, &i, &reqs).unwrap();
    let patterns = project["net_settings"]["netclass_patterns"].as_array().unwrap().clone();
    assert_eq!(patterns[0], json!({"netclass": "intent_V.BUS", "pattern": "V\\.BUS"}), "{patterns:?}");
    assert_eq!(patterns.len(), 2, "the old exact-name pattern is replaced: {patterns:?}");
    // `/A/B` and `_A_B` would share intent__A_B.
    let mut i = DesignIntent { schema: 1, ..Default::default() };
    for n in ["/A/B", "_A_B"] {
        i.nets.insert(n.into(), NetIntent { role: "power".into(), current_a: Some(1.0), ..Default::default() });
    }
    let reqs = requirements_on(&i, None);
    let e = merge_netclasses(&mut json!({}), &i, &reqs).unwrap_err().to_string();
    assert!(e.contains("intent__A_B"), "{e}");
}

/// KiCad compares net names in rule conditions ignoring case (kicad-cli: a
/// rule for `W` fired on `w`): apply_design_intent refuses while the board
/// has a net that differs from an intent net only by case, dry run too.
#[tokio::test]
async fn apply_design_intent_refuses_nets_that_differ_only_by_case() {
    let dir = tempfile::tempdir().unwrap();
    let pro = dir.path().join("p.kicad_pro");
    let pro_before = r#"{"meta": {"filename": "p.kicad_pro", "version": 3}, "board": {"design_settings": {}}}"#;
    std::fs::write(&pro, pro_before).unwrap();
    std::fs::write(dir.path().join("p.kicad_pcb"), "(kicad_pcb (version 20241229) (net 0 \"\") (net 1 \"VBUS\") (net 2 \"vbus\"))").unwrap();
    let mut intent = DesignIntent { schema: 1, ..Default::default() };
    intent.nets.insert("VBUS".into(), NetIntent { role: "power".into(), current_a: Some(1.0), ..Default::default() });
    std::fs::write(dir.path().join("p.intent.json"), serde_json::to_string(&intent).unwrap()).unwrap();
    let h = crate::mcp::handler::McpHandler::new(crate::tools::ServerConfig {
        kicad_cli: String::new(),
        kicad_binary: String::new(),
        ipc_address: String::new(),
        project_dir: None,
        jlcpcb_db_path: None,
        auto_load_toolsets: true,
        eager_toolsets: true,
    })
    .await
    .unwrap();
    for (id, dry) in [(1, true), (2, false)] {
        let r = serde_json::to_value(
            h.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "apply_design_intent", "arguments": {"project": pro, "dry_run": dry}}}))
                .await
                .unwrap(),
        )
        .unwrap();
        let text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
        assert!(text.contains("'VBUS' would also hit 'vbus'"), "dry {dry}: {text}");
    }
    assert_eq!(std::fs::read_to_string(&pro).unwrap(), pro_before);
    assert!(!dir.path().join("p.kicad_dru").exists());
}

/// B-F6 follow-up (board re-check): a pair segment with no partner beside it
/// is uncoupled along its whole length, near the IC pins too. Only coupled
/// copper near the pins is the escape (as before B-F6).
#[test]
fn an_unpartnered_segment_at_the_pins_is_uncoupled_not_escape() {
    let full = rect(0.0, 0.0, 50.0, 50.0);
    let planes = format!("{} {}", zone("GND", "In1.Cu", &full, Some(&full)), zone("+3V3", "In2.Cu", &full, Some(&full)));
    let w = pair_width(&planes);
    let u3 = part("U3", (5.0, 10.0), &[("4", "USB_D_P", 0.0, 0.0), ("5", "USB_D_N", 0.0, 0.635), ("6", "X", 0.0, 1.27)]);
    // P leaves along y 10; N leaves the other way and never runs beside P.
    let body = format!(
        "{planes} {u3} {} {} {}",
        seg("USB_D_P", "F.Cu", w, (5.0, 10.0), (30.0, 10.0)),
        seg("USB_D_N", "F.Cu", w, (5.0, 10.635), (2.0, 10.635)),
        seg("USB_D_N", "F.Cu", w, (2.0, 10.635), (2.0, 30.0)),
    );
    let z = impedance(&body, "USB_D_N");
    let total = z.measured["total_mm"].as_f64().unwrap();
    let uncoupled = z.measured["uncoupled_mm"].as_f64().unwrap();
    assert!((uncoupled - total).abs() < 0.05, "all of N is uncoupled: {:?}", z.measured);
    assert!(z.measured["escape_mm"].as_f64().unwrap_or(0.0) < 1e-9, "{:?}", z.measured);
    assert_ne!(z.status, "pass", "{:?}", z.measured);
}
