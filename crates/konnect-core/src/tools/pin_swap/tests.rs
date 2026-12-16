//! Pass 29 tests: the optimiser's parts, and chained tests through the MCP
//! handler that follow the tools' own advice (suggest -> apply -> check).

use super::groups::protected_net;
use super::optimise::{self, hungarian, Changes};
use super::*;
use crate::tools::design_intent::{PinDataFiles, SwapGroup};
use crate::tools::ServerConfig;

// ─── Fixture: U1 and J1 in two columns, J1's order crossed ──────────────────
//
// U1 pads 1-4 at x = 5 (y = 5, 7, 9, 11) carry /A, /B, /C and a free pad;
// J1 pads 1-4 at x = 20 carry /C, /B, /A and a free pad. Net D's copper
// (no pads) stands at x = 12 from y = 6 to 8.5 on both layers: every
// airwire crosses it on every layer. Reordering J1 to /A /B /C frees /A and
// /C and removes every crossing.

const LAYERS: &str = "(layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))";
const BLOCKER: &str = "(segment (start 12 6) (end 12 8.5) (width 0.2) (layer \"F.Cu\") (net \"D\") (uuid \"d1\")) \
                       (segment (start 12 6) (end 12 8.5) (width 0.2) (layer \"B.Cu\") (net \"D\") (uuid \"d2\"))";

fn column(reference: &str, x: f64, nets: [&str; 4]) -> String {
    let pads: String = nets
        .iter()
        .enumerate()
        .map(|(i, n)| format!("(pad \"{}\" smd rect (at 0 {}) (size 1 0.8) (layers \"F.Cu\") (net \"{n}\") (uuid \"{reference}-p{}\"))", i + 1, -3.0 + 2.0 * i as f64, i + 1))
        .collect();
    format!("(footprint \"Col\" (layer \"F.Cu\") (at {x} 8) (property \"Reference\" \"{reference}\") {pads})")
}

fn board_text(j1: [&str; 4], extra: &str) -> String {
    format!(
        "(kicad_pcb (version 20260206) (generator \"pcbnew\") {LAYERS} (gr_rect (start 0 0) (end 25 16) (layer \"Edge.Cuts\")) {} {} {extra})",
        column("U1", 5.0, ["/A", "/B", "/C", "unconnected-(U1-P4-Pad4)"]),
        column("J1", 20.0, j1)
    )
}

const ROOT: &str = "a0000000-0000-4000-8000-000000000001";

fn lib(name: &str, right: bool) -> String {
    let (x, ang) = if right { (5.08, 180) } else { (-5.08, 0) };
    let pins: String = (0..4)
        .map(|i| format!("(pin passive line (at {x} {} {ang}) (length 2.54) (name \"P{}\" (effects (font (size 1.27 1.27)))) (number \"{}\" (effects (font (size 1.27 1.27)))))", 7.62 - 2.54 * i as f64, i + 1, i + 1))
        .collect();
    format!("(symbol \"test:{name}\" (in_bom yes) (on_board yes) (property \"Reference\" \"X\" (at 0 0 0) (effects (font (size 1.27 1.27)))) (property \"Value\" \"{name}\" (at 0 0 0) (effects (font (size 1.27 1.27)))) (symbol \"{name}_1_1\" (rectangle (start -2.54 10.16) (end 2.54 -2.54) (stroke (width 0) (type default)) (fill (type none))) {pins}))")
}

fn inst(lib_id: &str, reference: &str, x: f64, y: f64, u: char) -> String {
    let pins: String = (0..4).map(|i| format!("(pin \"{}\" (uuid \"{u}{i}000000-0000-4000-8000-000000000000\"))", i + 1)).collect();
    format!("(symbol (lib_id \"{lib_id}\") (at {x} {y} 0) (unit 1) (in_bom yes) (on_board yes) (dnp no) (uuid \"{u}0000000-0000-4000-8000-0000000000aa\") (property \"Reference\" \"{reference}\" (at {x} {} 0) (effects (font (size 1.27 1.27)))) (property \"Value\" \"v\" (at {x} {} 0) (effects (font (size 1.27 1.27)))) (property \"Footprint\" \"\" (at {x} {y} 0) (effects (font (size 1.27 1.27)) hide)) {pins} (instances (project \"t\" (path \"/{ROOT}\" (reference \"{reference}\") (unit 1)))))", y - 12.7, y - 15.24)
}

/// The schematic of the fixture: U1 pins on the right, J1 pins on the left,
/// each net a 2.54 mm stub and a local label; free pins carry a no-connect.
fn schematic_text(j1: [Option<&str>; 4]) -> String {
    let mut items = Vec::new();
    let mut n = 0;
    let mut uuid = || {
        n += 1;
        format!("b0000000-0000-4000-8000-{n:012}")
    };
    let (ux, uy, jx, jy) = (101.6, 101.6, 152.4, 101.6);
    for (i, net) in [Some("A"), Some("B"), Some("C"), None].iter().enumerate() {
        let (x, y) = (ux + 5.08, ((uy - 7.62 + 2.54 * i as f64) * 100.0_f64).round() / 100.0);
        match net {
            Some(t) => {
                items.push(format!("(wire (pts (xy {x} {y}) (xy {} {y})) (stroke (width 0) (type default)) (uuid \"{}\"))", x + 2.54, uuid()));
                items.push(format!("(label \"{t}\" (at {} {y} 0) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid \"{}\"))", x + 2.54, uuid()));
            }
            None => items.push(format!("(no_connect (at {x} {y}) (uuid \"{}\"))", uuid())),
        }
    }
    for (i, net) in j1.iter().enumerate() {
        let (x, y) = (jx - 5.08, ((jy - 7.62 + 2.54 * i as f64) * 100.0_f64).round() / 100.0);
        match net {
            Some(t) => {
                items.push(format!("(wire (pts (xy {x} {y}) (xy {} {y})) (stroke (width 0) (type default)) (uuid \"{}\"))", x - 2.54, uuid()));
                items.push(format!("(label \"{t}\" (at {} {y} 180) (effects (font (size 1.27 1.27)) (justify right bottom)) (uuid \"{}\"))", x - 2.54, uuid()));
            }
            None => items.push(format!("(no_connect (at {x} {y}) (uuid \"{}\"))", uuid())),
        }
    }
    format!(
        "(kicad_sch (version 20250114) (generator \"eeschema\") (generator_version \"10.0\") (uuid \"{ROOT}\") (paper \"A4\")\n\t(lib_symbols {} {})\n\t{}\n\t{}\n\t{}\n\t(sheet_instances (path \"/\" (page \"1\")))\n)\n",
        lib("U4", true),
        lib("J4", false),
        items.join("\n\t"),
        inst("test:U4", "U1", ux, uy, 'c'),
        inst("test:J4", "J1", jx, jy, 'd')
    )
}

fn connector_group() -> SwapGroup {
    SwapGroup { id: "J1_free".into(), kind: "connector".into(), part: "J1".into(), pads: vec!["1".into(), "2".into(), "3".into(), "4".into()], source: "test: the user marked the header order free".into(), ..Default::default() }
}

fn intent_with(groups: Vec<SwapGroup>) -> crate::tools::design_intent::DesignIntent {
    crate::tools::design_intent::DesignIntent { schema: 1, swap_groups: groups, ..Default::default() }
}

/// A project directory with the crossed board, its schematic and an intent.
fn project(groups: Vec<SwapGroup>) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, board_text(["/C", "/B", "/A", "unconnected-(J1-P4-Pad4)"], BLOCKER)).unwrap();
    std::fs::write(dir.path().join("t.kicad_sch"), schematic_text([Some("C"), Some("B"), Some("A"), None])).unwrap();
    std::fs::write(dir.path().join("t.intent.json"), serde_json::to_string_pretty(&intent_with(groups)).unwrap()).unwrap();
    (dir, board)
}

fn model_of(text: &str, intent: &crate::tools::design_intent::DesignIntent) -> BoardModel {
    BoardModel::read_with_intent(&konnect_sexp::parse_sexp(text).unwrap(), intent)
}

fn key(r: &str, p: &str) -> PadKey {
    (r.to_string(), p.to_string())
}

// ─── Parts ──────────────────────────────────────────────────────────────────

#[test]
fn hungarian_finds_the_minimum_cost_assignment() {
    let cost = vec![vec![4.0, 1.0, 3.0], vec![2.0, 0.0, 5.0], vec![3.0, 2.0, 2.0]];
    assert_eq!(hungarian(&cost), vec![1, 0, 2]);
    // Fewer rows than columns.
    assert_eq!(hungarian(&[vec![9.0, 1.0, 9.0], vec![1.0, 9.0, 9.0]]), vec![1, 0]);
    assert!(hungarian(&[]).is_empty());
}

#[test]
fn plane_power_usb_debug_boot_and_crystal_nets_never_move() {
    let intent: crate::tools::design_intent::DesignIntent = serde_json::from_value(json!({"nets": {"VDD_CORE": {"role": "power"}, "/CLK": {"role": "clock"}, "/D_P": {"role": "diff_pair", "pair": "/D_N"}, "/D_N": {"role": "diff_pair", "pair": "/D_P"}}})).unwrap();
    let model = model_of(&board_text(["/C", "/B", "/A", "x"], ""), &intent);
    for net in ["GND", "+3V3", "VDD_CORE", "/CLK", "/D_P", "/USB_DM", "/SWDIO", "/NRF_SWDCLK", "/BOOT0", "/NRST", "/NRF_RESET", "/NRF_RST", "/XTAL_IN", "/OSC32"] {
        assert!(protected_net(net, &intent, &model, false).is_some(), "{net} must be protected");
    }
    for net in ["/NRF_RX", "/PA0", "/STATUS_LED", "/NRF_IRQ", "/FIRST"] {
        assert!(protected_net(net, &intent, &model, false).is_none(), "{net} may move");
    }
    // A whole ESD channel may carry USB and pair nets, never a supply.
    assert!(protected_net("/USB_DM", &intent, &model, true).is_none());
    assert!(protected_net("/D_P", &intent, &model, true).is_none());
    assert!(protected_net("GND", &intent, &model, true).is_some());
}

#[test]
fn groups_resolve_free_pads_movable_nets_and_refusals() {
    let text = board_text(["/C", "/B", "GND", "unconnected-(J1-P4-Pad4)"], "");
    let intent = intent_with(vec![connector_group()]);
    let model = model_of(&text, &intent);
    let d = &prepare(&intent, &model, Path::new("."), None).domains[0];
    assert!(d.error.is_none(), "{:?}", d.error);
    assert_eq!(d.current.get("4"), Some(&None), "an unconnected-(…) pad is free");
    assert!(d.movable.contains("/C") && !d.movable.contains("GND"));
    assert!(!d.current.contains_key("3"), "a GND pad stays out of play");
    assert!(d.refused.iter().any(|r| r["net"] == "GND"), "{:?}", d.refused);
    // ESD channels: 2 channels, reversible: 2! * 2^2 = 8 configurations.
    let esd = SwapGroup { id: "esd".into(), kind: "esd_channels".into(), part: "U1".into(), channels: vec![vec!["1".into(), "2".into()], vec!["3".into(), "4".into()]], reversible: true, source: "s".into(), ..Default::default() };
    let intent = intent_with(vec![esd]);
    let d = &prepare(&intent, &model, Path::new("."), None).domains[0];
    assert_eq!(d.configs.len(), 8, "{:?}", d.error);
}

#[test]
fn a_peripheral_group_moves_its_signals_jointly_on_one_instance() {
    // U1 pads: 1 = PA9 (USART1_TX AF1), 2 = PA10 (USART1_RX AF1), 3 = PB6
    // (USART1_TX AF0), 4 = PB7 (USART1_RX AF0); /A and /B on 3 and 4 today.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mcu.xml"),
        r#"<Mcu RefName="T"><Pin Name="PA9" Position="1" Type="I/O"><Signal Name="USART1_TX"/></Pin><Pin Name="PA10" Position="2" Type="I/O"><Signal Name="USART1_RX"/></Pin><Pin Name="PB6" Position="3" Type="I/O"><Signal Name="USART1_TX"/></Pin><Pin Name="PB7" Position="4" Type="I/O"><Signal Name="USART1_RX"/></Pin></Mcu>"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("gpio.xml"), r#"<IP><GPIO_Pin Name="PA9"><PinSignal Name="USART1_TX"><SpecificParameter Name="GPIO_AF"><PossibleValue>GPIO_AF1_USART1</PossibleValue></SpecificParameter></PinSignal></GPIO_Pin><GPIO_Pin Name="PB6"><PinSignal Name="USART1_TX"><SpecificParameter Name="GPIO_AF"><PossibleValue>GPIO_AF0_USART1</PossibleValue></SpecificParameter></PinSignal></GPIO_Pin></IP>"#).unwrap();
    let text = board_text(["/C", "/B", "/A", "x"], "").replace("(net \"/A\") (uuid \"U1-p1\")", "(net \"unconnected-(U1-PA9-Pad1)\") (uuid \"U1-p1\")").replace("(net \"/B\") (uuid \"U1-p2\")", "(net \"unconnected-(U1-PA10-Pad2)\") (uuid \"U1-p2\")").replace("(net \"/C\") (uuid \"U1-p3\")", "(net \"/TX\") (uuid \"U1-p3\")").replace("(net \"unconnected-(U1-P4-Pad4)\") (uuid \"U1-p4\")", "(net \"/RX\") (uuid \"U1-p4\")");
    let group = SwapGroup {
        id: "uart".into(),
        kind: "peripheral".into(),
        part: "U1".into(),
        signals: [("/TX".to_string(), "USART1_TX".to_string()), ("/RX".to_string(), "USART1_RX".to_string())].into(),
        pin_data: Some(PinDataFiles { mcu: "mcu.xml".into(), gpio: Some("gpio.xml".into()), datasheet: None }),
        pads: vec!["1".into(), "2".into(), "3".into(), "4".into()],
        source: "test".into(),
        ..Default::default()
    };
    let intent = intent_with(vec![group]);
    let model = model_of(&text, &intent);
    let d = &prepare(&intent, &model, dir.path(), None).domains[0];
    assert!(d.error.is_none(), "{:?}", d.error);
    // TX on 1 or 3, RX on 2 or 4: four configurations, the current one included.
    assert_eq!(d.configs.len(), 4);
    assert!(d.configs.iter().all(|c| c.values().flatten().count() == 2));
    // A config with TX on PA9 and RX still on PB7 is allowed (one instance);
    // validation takes exactly these configurations.
    let args = json!({"assignments": [{"pad": "U1.1", "net": "/TX", "group": "uart"}, {"pad": "U1.3", "net": null, "group": "uart"}]});
    assert!(validate(&args, std::slice::from_ref(d)).is_ok());
    let names = pin_names(&model, None, std::slice::from_ref(d));
    let (changes, group_of) = validate(&args, std::slice::from_ref(d)).unwrap();
    let before = model.pads.iter().map(|p| ((p.reference.clone(), p.number.clone()), p.net.clone().filter(|n| !is_free(Some(n))))).collect();
    let notes = firmware_notes(&changes, &group_of, std::slice::from_ref(d), &before, &names);
    assert_eq!(notes[0], "/TX: U1 pin 3 (PB6) as USART1_TX AF0 -> U1 pin 1 (PA9) as USART1_TX AF1");
    assert!(notes.iter().any(|n| n.contains("NOT checked: no pin_data.datasheet")), "{notes:?}");
    // Review fixes 3 (E-M2): the supply domain, unchecked, is in the notes.
    assert!(notes.iter().any(|n| n.contains("NOT checked: ST's open pin data gives no pin's supply domain")), "{notes:?}");
    // Two nets on one pad, or a pad outside the configurations, are refused.
    let bad = json!({"assignments": [{"pad": "U1.2", "net": "/TX", "group": "uart"}, {"pad": "U1.3", "net": null, "group": "uart"}]});
    // Round-1 review Low 3: checked directly against ST's functions, not
    // by membership in the sample of alternatives.
    let why = validate(&bad, std::slice::from_ref(d)).unwrap_err();
    assert!(why.contains("carries its function"), "{why}");
}

#[test]
fn validation_takes_only_permutations_inside_a_declared_group() {
    let text = board_text(["/C", "/B", "/A", "unconnected-(J1-P4-Pad4)"], "");
    let intent = intent_with(vec![connector_group()]);
    let model = model_of(&text, &intent);
    let domains = prepare(&intent, &model, Path::new("."), None).domains;
    let ok = json!({"assignments": [{"pad": "J1.1", "net": "/A", "group": "J1_free"}, {"pad": "J1.3", "net": "/C", "group": "J1_free"}]});
    let (changes, _) = validate(&ok, &domains).unwrap();
    assert_eq!(changes.len(), 2);
    for (args, why) in [
        (json!({"assignments": [{"pad": "J1.1", "net": "/A", "group": "J1_free"}]}), "permuted"),
        (json!({"assignments": [{"pad": "J1.1", "net": "/A", "group": "nope"}]}), "no swap group"),
        (json!({"assignments": [{"pad": "U1.1", "net": "/C", "group": "J1_free"}, {"pad": "U1.3", "net": "/A", "group": "J1_free"}]}), "not a pad in play"),
        (json!({"assignments": [{"pad": "J1.1", "net": "/C", "group": "J1_free"}]}), "change nothing"),
        (json!({"assignments": [{"pad": "J1.1", "net": "/Q", "group": "J1_free"}, {"pad": "J1.3", "net": "/C", "group": "J1_free"}]}), "permuted"),
    ] {
        let e = validate(&args, &domains).unwrap_err();
        assert!(e.contains(why), "{why}: {e}");
    }
}

#[test]
fn the_proxy_and_the_recheck_agree_that_the_reordered_header_is_better() {
    let text = board_text(["/C", "/B", "/A", "unconnected-(J1-P4-Pad4)"], BLOCKER);
    let intent = intent_with(vec![connector_group()]);
    let mut model = model_of(&text, &intent);
    let rules = NetRules::from_project(None);
    let domains = prepare(&intent, &model, Path::new("."), None).domains;
    let pads: BTreeSet<PadKey> = domains[0].current.keys().map(|p| key("J1", p)).collect();
    let mut order = Changes::new();
    order.insert(key("J1", "1"), Some("/A".into()));
    order.insert(key("J1", "3"), Some("/C".into()));
    {
        let proxy = optimise::Proxy::new(&model, &pads, true);
        assert_eq!((proxy.base_score.blocked, proxy.base_score.crossings), (3, 3));
        let s = proxy.score(&order).unwrap();
        assert_eq!((s.blocked, s.crossings, s.reopened), (1, 0, 0));
        let (cands, _) = optimise::candidates(&model, &domains, &proxy, &BTreeSet::new());
        assert!(cands.iter().any(|c| c.changes == order), "{cands:?}");
    }
    let base = optimise::metrics_of(&model, &rules).unwrap();
    let after = optimise::verify(&mut model, &rules, &order, &(BTreeSet::new(), BTreeSet::new()), &|k| format!("unconnected-({}-Pad{})", k.0, k.1)).unwrap();
    assert_eq!((base.blocked, base.crossings), (3, 3));
    assert_eq!((after.blocked, after.crossings), (1, 0));
    assert!(after.better_than(&base) && !base.better_than(&after));
    // The model is put back.
    assert_eq!(optimise::metrics_of(&model, &rules).unwrap(), base);
}

#[test]
fn copper_on_a_swapped_pad_is_walked_to_the_next_pad_and_locked_copper_blocks() {
    // /A routed from U1.1 to a via, then on to J1.3 (another pad: the walk
    // stops there, J1's other copper stays).
    let copper = "(segment (start 5 5) (end 10 5) (width 0.2) (layer \"F.Cu\") (net \"/A\") (uuid \"a1\")) \
                  (via (at 10 5) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"/A\") (uuid \"av\")) \
                  (segment (start 10 5) (end 20 9) (width 0.2) (layer \"B.Cu\") (net \"/A\") (uuid \"a2\")) \
                  (segment (start 20 9) (end 22 9) (width 0.2) (layer \"F.Cu\") (net \"/A\") (uuid \"a3\"))";
    let intent = intent_with(vec![connector_group()]);
    let model = model_of(&board_text(["/C", "/B", "/A", "x"], copper), &intent);
    let u1 = model.pads.iter().position(|p| p.reference == "U1" && p.number == "1").unwrap();
    let c = optimise::attached_copper(&model, u1);
    let ids: BTreeSet<&str> = c.tracks.iter().map(|&t| model.tracks[t].uuid.as_deref().unwrap()).chain(c.vias.iter().map(|&v| model.vias[v].uuid.as_deref().unwrap())).collect();
    assert_eq!(ids, ["a1", "a2", "av"].into(), "a3 hangs off J1.3, another pad");
    assert!(!c.locked);
    let locked = model_of(&board_text(["/C", "/B", "/A", "x"], &copper.replace("(uuid \"a1\")", "(locked yes) (uuid \"a1\")")), &intent);
    assert!(optimise::attached_copper(&locked, u1).locked);
}

#[test]
fn the_schematic_edit_swaps_labels_and_moves_a_net_to_a_free_pin() {
    let text = schematic_text([Some("C"), Some("B"), Some("A"), None]);
    let before: BTreeMap<PadKey, Option<String>> = [(key("J1", "1"), Some("/C".into())), (key("J1", "3"), Some("/A".into())), (key("J1", "4"), None), (key("J1", "2"), Some("/B".into()))].into();
    // A swap: J1.1 <-> J1.3.
    let mut swap = Changes::new();
    swap.insert(key("J1", "1"), Some("/A".into()));
    swap.insert(key("J1", "3"), Some("/C".into()));
    let plan = schematic::plan(&text, &swap, &before).unwrap();
    let back = schematic::read_back(&plan.new_content, &[key("J1", "1"), key("J1", "3"), key("J1", "2")]).unwrap();
    assert_eq!(back[&key("J1", "1")].as_deref(), Some("/A"));
    assert_eq!(back[&key("J1", "3")].as_deref(), Some("/C"));
    assert_eq!(back[&key("J1", "2")].as_deref(), Some("/B"));
    // A move: /B from J1.2 to the free J1.4.
    let mut mv = Changes::new();
    mv.insert(key("J1", "2"), None);
    mv.insert(key("J1", "4"), Some("/B".into()));
    let plan = schematic::plan(&text, &mv, &before).unwrap();
    let back = schematic::read_back(&plan.new_content, &[key("J1", "2"), key("J1", "4")]).unwrap();
    assert_eq!((back[&key("J1", "2")].clone(), back[&key("J1", "4")].as_deref()), (None, Some("/B")));
    assert_eq!(plan.new_content.matches("(no_connect").count(), text.matches("(no_connect").count(), "one flag moved, none lost");
    assert!(!plan.new_content.contains("\n\t\n"), "deletions leave no blank line");
    // Out of sync with the board: refused before any write.
    let mut wrong = before.clone();
    wrong.insert(key("J1", "1"), Some("/Q".into()));
    assert!(schematic::plan(&text, &swap, &wrong).unwrap_err().contains("sync"));
    // A branch (a junction on the stub) is refused, naming the pin.
    let branched = text.replace("(sheet_instances", "(junction (at 144.78 93.98) (diameter 0) (color 0 0 0 0) (uuid \"j1\"))\n\t(sheet_instances");
    let e = schematic::plan(&branched, &swap, &before).unwrap_err();
    assert!(e.contains("J1.1") && e.contains("branches"), "{e}");
}

#[test]
fn a_swap_undone_back_to_its_state_is_tried_from_it_and_the_rewind_says_so() {
    use crate::tools::route_log::{state_since_last_precheck, tried_swaps, Event};
    let pre = Event { kind: "precheck".into(), board_sha256: Some("s0".into()), open_nets: vec!["/A".into()], blocked_nets: vec!["/A".into()], round: 1, ..Default::default() };
    let swap = Event { kind: "pin_swap".into(), before_sha256: Some("s0".into()), board_sha256: Some("s1".into()), swaps: vec!["J1.1=/A;J1.3=/C".into()], undo_entries: Some(1), checkpoint: Some("cp".into()), ..Default::default() };
    // In the swapped state, nothing is tried from s1; from s0 not yet either
    // (the board is not back there).
    let events = vec![pre.clone(), swap.clone()];
    assert!(tried_swaps(&events, "s1").is_empty());
    let forward = state_since_last_precheck(&events, "s1", "board").unwrap();
    assert_eq!(forward["calls_since"][0]["call"], "apply_pin_swaps", "{forward}");
    assert_eq!(forward["calls_since"][0]["checkpoint"], "cp");
    // Restored back to s0 (restore_checkpoint logs the hash it left).
    let restore = Event { kind: "tool".into(), tool: Some("restore_checkpoint".into()), board_sha256: Some("s0".into()), ..Default::default() };
    let events = vec![pre, swap, restore];
    assert_eq!(tried_swaps(&events, "s0"), ["J1.1=/A;J1.3=/C".to_string()].into());
    let back = state_since_last_precheck(&events, "s0", "board").unwrap();
    assert_eq!(back["source"], "route_log_rewound");
    assert_eq!(back["tried_swaps"], json!(["J1.1=/A;J1.3=/C"]));
    assert!(back["rewind_note"].as_str().unwrap().contains("pin swap"), "{back}");
}

// ─── Through the MCP handler ────────────────────────────────────────────────

async fn handler() -> crate::mcp::handler::McpHandler {
    crate::mcp::handler::McpHandler::new(ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap()
}

async fn raw(h: &crate::mcp::handler::McpHandler, id: u64, name: &str, args: Value) -> Value {
    h.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}})).await.expect("a response").result.expect("a tool result")
}

async fn call(h: &crate::mcp::handler::McpHandler, id: u64, name: &str, args: Value) -> Value {
    let result = raw(h, id, name, args).await;
    assert_ne!(result["isError"], true, "{name}: {result}");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn the_schemas_take_what_the_tools_hand_out() {
    // set_design_intent takes every swap_groups field (closed schemas).
    let (dir, board) = project(vec![]);
    let h = handler().await;
    // Every field passes the closed schema: this one is refused only when
    // it is resolved on the board (its pin data files do not exist).
    let every_field = json!([{"id": "uart", "kind": "peripheral", "part": "U1", "pads": ["1", "2"], "signals": {"/A": "USART1_TX"}, "instances": ["USART1"], "pin_data": {"mcu": "m.xml", "gpio": "g.xml", "datasheet": "ds.txt"}, "signal_level_v": 3.3, "device": "nRF52840", "slow_nets": ["/B"], "allow_pads": [{"pad": "2", "source": "no crystal fitted"}], "source": "ST"}]);
    let r = raw(&h, 1, "set_design_intent", json!({"project": board, "swap_groups": every_field})).await;
    assert!(r.to_string().contains("do not resolve on the saved board") && r.to_string().contains("pin_data.mcu"), "{r}");
    let groups = json!([
        {"id": "J1_free", "kind": "connector", "part": "J1", "pads": ["1", "2", "3", "4"], "source": "user"},
        {"id": "esd", "kind": "esd_channels", "part": "U1", "channels": [["1", "2"], ["3", "4"]], "reversible": true, "source": "datasheet"},
    ]);
    let set = call(&h, 1, "set_design_intent", json!({"project": board, "swap_groups": groups})).await;
    assert_eq!(set["path"], json!(dir.path().join("t.intent.json")));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("t.intent.json")).unwrap()).unwrap();
    assert_eq!(saved["swap_groups"].as_array().unwrap().len(), 2);
    // A group naming a pad the board lacks, or without a source, is refused.
    let bad = raw(&h, 2, "set_design_intent", json!({"project": board, "swap_groups": [{"id": "x", "kind": "connector", "part": "J1", "pads": ["1", "9"], "source": "s"}]})).await;
    assert_eq!(bad["isError"], true);
    assert!(bad.to_string().contains("J1 has no pad 9"), "{bad}");
    let bad = raw(&h, 3, "set_design_intent", json!({"project": board, "swap_groups": [{"id": "x", "kind": "connector", "part": "J1", "pads": ["1", "2"], "source": " "}]})).await;
    assert!(bad.to_string().contains("source is required"), "{bad}");
    // Unknown fields are refused by the closed schema.
    let bad = raw(&h, 4, "suggest_pin_swaps", json!({"board": board, "bogus": 1})).await;
    assert_eq!(bad["isError"], true);
    // previous_state echoes tried_swaps.
    let echoed = call(&h, 5, "check_routability", json!({"board": board, "airwires": "mst", "previous_state": {"tried_swaps": ["J1.1=/A"], "open_nets": []}})).await;
    assert_eq!(echoed["rip_up_state"]["source"], "previous_state");
}

#[tokio::test]
async fn suggest_apply_check_follows_the_tools_own_advice_and_remembers_the_undo() {
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let h = handler().await;
    let first = call(&h, 1, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert_eq!(first["crossings"]["crossing_existing_copper_on_every_layer"], 3);
    // 1. Suggest: the decision comes first and names the reorder.
    let s = call(&h, 2, "suggest_pin_swaps", json!({"board": board})).await;
    assert_eq!(s.as_object().unwrap().keys().next().map(String::as_str), Some("decision"));
    let best = &s["best"];
    assert!(s["decision"].as_str().unwrap().starts_with("Apply best"), "{s}");
    let blocked_after = best["metrics"]["blocked_everywhere"][1].as_f64().unwrap();
    assert!(blocked_after <= 1.0, "{}", best["metrics"]);
    assert!(best["metrics"]["crossings"][1].as_f64().unwrap() < 3.0, "{}", best["metrics"]);
    assert!(best["frees"].as_array().unwrap().len() >= 2, "{}", best["frees"]);
    assert!(best["firmware"][0].as_str().unwrap().starts_with("J1 pinout changes"), "{}", best["firmware"]);
    assert!(best["moves"][0].as_str().unwrap().starts_with("J1."), "{}", best["moves"]);
    assert!(s.to_string().len() < 8000, "a few kB: {}", s.to_string().len());
    // 2. Apply exactly what it said.
    let applied = call(&h, 3, "apply_pin_swaps", best["apply_args"].clone()).await;
    assert_eq!(applied["applied"], true, "{applied}");
    // Schematic and board agree on every changed pad.
    let nets = board::pad_nets(&std::fs::read_to_string(&board).unwrap()).unwrap();
    let assignments = best["apply_args"]["assignments"].as_array().unwrap();
    let changed: Vec<PadKey> = assignments.iter().map(|m| parse_pad(m["pad"].as_str().unwrap()).unwrap()).collect();
    let back = schematic::read_back(&std::fs::read_to_string(&sch).unwrap(), &changed).unwrap();
    for (k, m) in changed.iter().zip(assignments) {
        assert_eq!(back[k].as_deref(), m["net"].as_str(), "schematic {k:?}");
        match m["net"].as_str() {
            Some(net) => assert_eq!(nets[k].as_deref(), Some(net), "board {k:?}"),
            None => assert!(nets[k].as_deref().unwrap().starts_with("unconnected-(J1-"), "board {k:?}: {:?}", nets[k]),
        }
    }
    // The pre-check ran in the same response (KiCad's own ratsnest) and
    // agrees with what the suggestion verified.
    assert_eq!(applied["check_routability"]["blocked_everywhere"].as_f64(), Some(blocked_after), "{}", applied["check_routability"]);
    assert_eq!(applied["check_routability"]["crossings"].as_f64(), best["metrics"]["crossings"][1].as_f64());
    let checkpoint = applied["checkpoint_before"].as_str().unwrap().to_string();
    // 3. Following the advice again: no further swap.
    let again = call(&h, 4, "suggest_pin_swaps", json!({"board": board})).await;
    assert!(again["best"].is_null(), "{again}");
    assert!(again["decision"].as_str().unwrap().starts_with("No swap improves"), "{}", again["decision"]);
    // 4. Undo through the named checkpoint: board and schematic go back, and
    // the swap is remembered as tried from that state.
    let restored = call(&h, 5, "restore_checkpoint", json!({"board": board, "checkpoint": checkpoint})).await;
    assert!(restored["files"].to_string().contains("t.kicad_sch"), "{restored}");
    let back = schematic::read_back(&std::fs::read_to_string(&sch).unwrap(), &[key("J1", "1")]).unwrap();
    assert_eq!(back[&key("J1", "1")].as_deref(), Some("/C"));
    let undone = call(&h, 6, "suggest_pin_swaps", json!({"board": board})).await;
    assert_eq!(undone["tried_swaps"], json!([applied["swap_key"]]), "{undone}");
    assert!(undone["best"].is_null() || undone["best"]["apply_args"] != best["apply_args"], "the undone swap is not proposed again");
    // Review M2: nor any part of it holding half or more of its moves.
    let tried: BTreeSet<String> = [applied["swap_key"].as_str().unwrap().to_string()].into();
    for c in std::iter::once(&undone["best"]).chain(undone["alternatives"].as_array().unwrap()).filter(|c| !c.is_null()) {
        let changes: Changes = c["apply_args"]["assignments"].as_array().unwrap().iter().map(|a| (parse_pad(a["pad"].as_str().unwrap()).unwrap(), a["net"].as_str().map(str::to_string))).collect();
        assert!(!optimise::repeats_tried(&changes, &tried), "{c}");
    }
    let check = call(&h, 7, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert_eq!(check["rip_up_state"]["source"], "route_log_rewound", "{}", check["rip_up_state"]);
    assert_eq!(check["rip_up_state"]["tried_swaps"], json!([applied["swap_key"]]));
}

#[tokio::test]
async fn apply_refuses_attached_copper_unless_asked_and_changes_nothing() {
    let (dir, board) = project(vec![connector_group()]);
    let copper = "(segment (start 20 5) (end 22 5) (width 0.2) (layer \"F.Cu\") (net \"/C\") (uuid \"c1\"))";
    std::fs::write(&board, board_text(["/C", "/B", "/A", "unconnected-(J1-P4-Pad4)"], &format!("{BLOCKER} {copper}"))).unwrap();
    let before_board = std::fs::read_to_string(&board).unwrap();
    let before_sch = std::fs::read_to_string(dir.path().join("t.kicad_sch")).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "assignments": [{"pad": "J1.1", "net": "/A", "group": "J1_free"}, {"pad": "J1.3", "net": "/C", "group": "J1_free"}], "dry_run": false});
    let refused = raw(&h, 1, "apply_pin_swaps", args.clone()).await;
    assert_eq!(refused["isError"], true);
    assert!(refused.to_string().contains("attached_copper"), "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before_board);
    assert_eq!(std::fs::read_to_string(dir.path().join("t.kicad_sch")).unwrap(), before_sch);
    // Asked to rip: the stub goes with the swap.
    let mut rip = args;
    rip["attached_copper"] = json!("rip_up");
    let done = call(&h, 2, "apply_pin_swaps", rip).await;
    assert_eq!(done["rips_up"]["items"], 1);
    assert!(!std::fs::read_to_string(&board).unwrap().contains("(uuid \"c1\")"));
    // A stale plan revision is refused.
    let stale = raw(&h, 3, "apply_pin_swaps", json!({"board": board, "assignments": [{"pad": "J1.1", "net": "/C", "group": "J1_free"}, {"pad": "J1.3", "net": "/A", "group": "J1_free"}], "expected_plan_revision": "0000", "dry_run": false})).await;
    assert!(stale.to_string().contains("changed since"), "{stale}");
}

#[tokio::test]
async fn a_refused_board_write_restores_the_schematic_and_an_unsynced_pin_writes_nothing() {
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let before_sch = std::fs::read_to_string(&sch).unwrap();
    let before_board = std::fs::read_to_string(&board).unwrap();
    let h = handler().await;
    let s = call(&h, 1, "suggest_pin_swaps", json!({"board": board})).await;
    let args = s["best"]["apply_args"].clone();
    // KiCad's lock on the board with no KiCad answering: the schematic is
    // written first, the board write is refused, the schematic goes back.
    let lock = dir.path().join("~t.kicad_pcb.lck");
    std::fs::write(&lock, "{}").unwrap();
    let r = raw(&h, 2, "apply_pin_swaps", args.clone()).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("schematic restored: Ok"), "{r}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), before_sch);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before_board);
    std::fs::remove_file(&lock).unwrap();
    // A board edited by hand at J1.3 (/Z where the schematic says /A): the
    // schematic plan refuses before anything is written.
    std::fs::write(&board, before_board.replace("(net \"/A\") (uuid \"J1-p3\")", "(net \"/Z\") (uuid \"J1-p3\")")).unwrap();
    let mut stale = args;
    stale.as_object_mut().unwrap().remove("expected_plan_revision");
    stale["assignments"] = json!([{"pad": "J1.1", "net": "/Z", "group": "J1_free"}, {"pad": "J1.3", "net": "/C", "group": "J1_free"}]);
    let r = raw(&h, 3, "apply_pin_swaps", stale).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("sync"), "{r}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), before_sch, "nothing written");
}

/// Final check N6: a board write refused by the startup-race guard (a
/// pcbnew naming the board is starting) keeps its kind (`editor_not_ready`,
/// with its retry hint); the schematic is put back and the message says so.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_board_write_refused_as_not_ready_keeps_its_kind_and_restores_the_schematic() {
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let before_sch = std::fs::read_to_string(&sch).unwrap();
    let before_board = std::fs::read_to_string(&board).unwrap();
    let h = handler().await;
    let s = call(&h, 1, "suggest_pin_swaps", json!({"board": board})).await;
    let args = s["best"]["apply_args"].clone();
    let fake = dir.path().join("pcbnew");
    std::os::unix::fs::symlink("/usr/bin/tail", &fake).unwrap();
    let child = crate::tools::pass33_tests::StandIn::spawn(&fake, &board);
    crate::tools::pcb_board::set_startup_window_for_test(&board, 1_000_000);
    let r = raw(&h, 2, "apply_pin_swaps", args).await;
    drop(child);
    assert_eq!(r["isError"], true, "{r}");
    let body: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["error"]["kind"], "editor_not_ready", "{body}");
    assert!(body["error"]["retry_after_s"].as_u64().is_some(), "{body}");
    assert!(body["message"].as_str().unwrap().contains("schematic restored: Ok"), "{body}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), before_sch);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before_board);
}

#[tokio::test]
async fn when_rip_up_stalls_the_precheck_names_the_verified_swap_and_following_it_frees_the_airwires() {
    // Pass 29, Fable: the missing alternative for N1. A stalled rip-up round
    // (the open set did not shrink) gives stop_rip_up; with swap groups in
    // the intent it carries the optimiser's verified swap.
    let (_dir, board) = project(vec![connector_group()]);
    let h = handler().await;
    let stalled = json!({"source": "x", "round": 1, "open_nets": ["/A", "/B", "/C"], "blocked_nets": ["/A", "/B", "/C"], "ripped": ["D"], "ripped_since": ["D"], "rerouted": true});
    let check = call(&h, 1, "check_routability", json!({"board": board, "airwires": "mst", "previous_state": stalled})).await;
    let stop = check["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "stop_rip_up").unwrap_or_else(|| panic!("{}", check["needs_action"]));
    let swap = &stop["pin_swap"];
    assert_eq!(swap["available"], true, "{swap}");
    assert_eq!(swap["tool"], "apply_pin_swaps");
    assert!(check["recommendation"].as_str().unwrap().contains("pin swap"), "{}", check["recommendation"]);
    // Follow it.
    let applied = call(&h, 2, "apply_pin_swaps", swap["apply_args"].clone()).await;
    assert_eq!(applied["applied"], true);
    let after = call(&h, 3, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    let blocked: BTreeSet<String> = after["rip_up_state"]["blocked_nets"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert!(blocked.len() < 3 && !blocked.contains("/A") && !blocked.contains("/C"), "{blocked:?}");
    // Without swap groups the action says how to get one.
    let (_d2, plain) = project(vec![]);
    let check = call(&h, 4, "check_routability", json!({"board": plain, "airwires": "mst", "previous_state": stalled})).await;
    let stop = check["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "stop_rip_up").unwrap();
    assert_eq!(stop["pin_swap"]["available"], false);
    assert!(stop["pin_swap"]["why"].as_str().unwrap().contains("swap_groups"));
}

/// A mock KiCad holding the fixture board: footprints with their pads,
/// nets, commits and `UpdateItems` applied to its live text.
fn kicad_holding(board: &Path, live: std::sync::Arc<std::sync::Mutex<String>>, commits: std::sync::Arc<std::sync::Mutex<usize>>) -> crate::test_support::MockIpcServer {
    use konnect_ipc::builders::pack_any as pack;
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    let footprint = |text: &str, reference: &str| -> prost_types::Any {
        let tree = konnect_sexp::parse_sexp(text).unwrap();
        let items = crate::tools::fanout::copper_pads(&tree)
            .into_iter()
            .filter(|p| p.reference == reference)
            .map(|p| {
                pack(
                    &kiapi::board::types::Pad { id: Some(kiapi::common::types::Kiid { value: p.uuid.clone().unwrap() }), number: p.number.clone(), net: Some(kiapi::board::types::Net { code: None, name: p.net.clone().unwrap_or_default() }), ..Default::default() },
                    "kiapi.board.types.Pad",
                )
            })
            .collect();
        let field = kiapi::board::types::Field { text: Some(kiapi::board::types::BoardText { text: Some(kiapi::common::types::Text { text: reference.into(), ..Default::default() }), ..Default::default() }), ..Default::default() };
        pack(
            &kiapi::board::types::FootprintInstance { id: Some(kiapi::common::types::Kiid { value: format!("fp-{reference}") }), reference_field: Some(field), definition: Some(kiapi::board::types::Footprint { items, ..Default::default() }), ..Default::default() },
            "kiapi.board.types.FootprintInstance",
        )
    };
    let file = board.to_path_buf();
    crate::tools::pcb_board::board_mock::spawn_kicad_holding_board(board, move |command| {
        let name = command.type_url.rsplit('.').next().unwrap();
        match name {
            "SaveDocumentToString" => Some(pack(&kiapi::common::commands::SavedDocumentResponse { contents: live.lock().unwrap().clone(), document: None }, "kiapi.common.commands.SavedDocumentResponse")),
            "GetNets" => {
                let text = live.lock().unwrap().clone();
                let nets: BTreeSet<String> = crate::tools::fanout::copper_pads(&konnect_sexp::parse_sexp(&text).unwrap()).into_iter().filter_map(|p| p.net).collect();
                let nets = nets.into_iter().enumerate().map(|(i, n)| kiapi::board::types::Net { code: Some(kiapi::board::types::NetCode { value: i as i32 + 1 }), name: n }).collect();
                Some(pack(&kiapi::board::commands::NetsResponse { nets }, "kiapi.board.commands.NetsResponse"))
            }
            "GetItems" => {
                let text = live.lock().unwrap().clone();
                Some(pack(&kiapi::common::commands::GetItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, items: vec![footprint(&text, "U1"), footprint(&text, "J1")] }, "kiapi.common.commands.GetItemsResponse"))
            }
            "BeginCommit" => Some(pack(&kiapi::common::commands::BeginCommitResponse { id: Some(kiapi::common::types::Kiid { value: "commit-1".into() }) }, "kiapi.common.commands.BeginCommitResponse")),
            "EndCommit" => {
                *commits.lock().unwrap() += 1;
                Some(pack(&kiapi::common::commands::EndCommitResponse {}, "kiapi.common.commands.EndCommitResponse"))
            }
            "UpdateItems" => {
                let request = kiapi::common::commands::UpdateItems::decode(command.value.as_slice()).unwrap();
                let mut text = live.lock().unwrap();
                let n = request.items.len();
                for item in request.items {
                    let fp = kiapi::board::types::FootprintInstance::decode(item.value.as_slice()).unwrap();
                    for child in fp.definition.unwrap().items {
                        let pad = kiapi::board::types::Pad::decode(child.value.as_slice()).unwrap();
                        let tag = format!("(uuid \"{}\")", pad.id.unwrap().value);
                        let at = text.find(&tag).unwrap();
                        let net_start = text[..at].rfind("(net \"").unwrap();
                        let net_end = net_start + text[net_start..].find("\")").unwrap() + 2;
                        text.replace_range(net_start..net_end, &format!("(net \"{}\")", pad.net.unwrap().name));
                    }
                }
                let ok = kiapi::common::commands::ItemUpdateResult { status: Some(kiapi::common::commands::ItemStatus { code: kiapi::common::commands::ItemStatusCode::IscOk as i32, error_message: String::new() }), item: None };
                Some(pack(&kiapi::common::commands::UpdateItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, updated_items: vec![ok; n] }, "kiapi.common.commands.UpdateItemsResponse"))
            }
            "RevertDocument" => {
                // As KiCad 10's loader: the nets are renumbered, so tracks
                // come back in another order (Pass 33, P32 N2 / board run N1).
                *live.lock().unwrap() = reversed_segments(&std::fs::read_to_string(&file).unwrap());
                None
            }
            other => panic!("unexpected IPC command {other}"),
        }
    })
}

/// Review 2b2 L-5 (kills R-M4): KiCad commits the swap, the read-back
/// after it fails once, the checkpoint is restored: the reply says
/// not committed (the board is as before), never committed or unknown.
#[tokio::test]
async fn live_a_failure_after_the_commit_restored_by_the_checkpoint_says_not_committed() {
    use std::sync::{Arc, Mutex};
    let (dir, board) = project(vec![connector_group()]);
    let saved = std::fs::read_to_string(&board).unwrap();
    std::fs::write(dir.path().join("~t.kicad_pcb.lck"), "{}").unwrap();
    let live = Arc::new(Mutex::new(saved.clone()));
    let commits = Arc::new(Mutex::new(0usize));
    let server = crate::test_support::FaultAfterCommit::wrap_first(kicad_holding(&board, live.clone(), commits.clone()), &["SaveDocumentToString"], konnect_ipc::gen::kiapi::common::ApiStatusCode::AsBadRequest, 1);
    let h = crate::mcp::handler::McpHandler::new(ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: server.address().into(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap();
    let s = call(&h, 1, "suggest_pin_swaps", json!({"board": board})).await;
    let result = raw(&h, 2, "apply_pin_swaps", s["best"]["apply_args"].clone()).await;
    assert_eq!(result["isError"], true, "{result}");
    let applied: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(server.committed(), "{applied}");
    assert_eq!(*commits.lock().unwrap(), 1, "{applied}");
    assert_eq!(applied["commit_outcome"], "not_committed", "{applied}");
    assert_eq!(applied["committed"], json!(false), "{applied}");
    assert!(applied["message"].as_str().unwrap_or_default().contains("restore_checkpoint"), "{applied}");
    assert_eq!(board::pad_nets(&live.lock().unwrap()).unwrap(), board::pad_nets(&saved).unwrap(), "KiCad's board is as before");
}

/// The board text with its top-level segments listed in reverse order.
fn reversed_segments(text: &str) -> String {
    let blocks: Vec<(usize, usize)> = konnect_sexp::writer::find_block_starts(text, "segment").into_iter().filter_map(|s| konnect_sexp::writer::find_balanced_block(text, s)).collect();
    if blocks.len() < 2 {
        return text.to_string();
    }
    let mut out = text[..blocks[0].0].to_string();
    let mut copied = blocks[0].0;
    for (a, b) in &blocks {
        out.push_str(&text[copied..*a]);
        copied = *b;
    }
    let rest = &text[copied..];
    let close = rest.rfind(')').unwrap();
    out.push_str(&rest[..close]);
    for (a, b) in blocks.iter().rev() {
        out.push(' ');
        out.push_str(&text[*a..*b]);
    }
    out.push_str(&rest[close..]);
    out
}

#[tokio::test]
async fn live_the_board_side_is_one_kicad_commit_read_back_from_kicad() {
    use std::sync::{Arc, Mutex};
    let (dir, board) = project(vec![connector_group()]);
    let saved = std::fs::read_to_string(&board).unwrap();
    std::fs::write(dir.path().join("~t.kicad_pcb.lck"), "{}").unwrap();
    let live = Arc::new(Mutex::new(saved.clone()));
    let commits = Arc::new(Mutex::new(0usize));
    let server = kicad_holding(&board, live.clone(), commits.clone());
    let h = crate::mcp::handler::McpHandler::new(ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: server.address().into(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap();
    let s = call(&h, 1, "suggest_pin_swaps", json!({"board": board})).await;
    assert_eq!(s["board_source"], "ipc");
    let applied = call(&h, 2, "apply_pin_swaps", s["best"]["apply_args"].clone()).await;
    assert!(applied["method"].as_str().unwrap().starts_with("ipc"), "{applied}");
    assert_eq!(*commits.lock().unwrap(), 1, "one undo step");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), saved, "the saved board is KiCad's to save");
    let nets = board::pad_nets(&live.lock().unwrap()).unwrap();
    for m in s["best"]["apply_args"]["assignments"].as_array().unwrap() {
        let k = parse_pad(m["pad"].as_str().unwrap()).unwrap();
        match m["net"].as_str() {
            Some(net) => assert_eq!(nets[&k].as_deref(), Some(net)),
            None => assert!(nets[&k].as_deref().unwrap().starts_with("unconnected-")),
        }
    }
    // The route log knows the swap, with one undo entry and the checkpoint.
    let events = crate::tools::route_log::read(&board);
    let swap = events.iter().find(|e| e.kind == "pin_swap").unwrap();
    assert_eq!((swap.undo_entries, swap.checkpoint.is_some()), (Some(1), true));
    assert_eq!(swap.board_sha256.as_deref(), Some(crate::tools::route_log::sha256_hex(&live.lock().unwrap()).as_str()));
    // Undo through the named checkpoint while KiCad holds the board: KiCad
    // reloads the board, and the schematic is put back beside it.
    let sch = dir.path().join("t.kicad_sch");
    assert_ne!(std::fs::read_to_string(&sch).unwrap(), schematic_text([Some("C"), Some("B"), Some("A"), None]));
    let restored = call(&h, 3, "restore_checkpoint", json!({"board": board, "checkpoint": applied["checkpoint_before"]})).await;
    assert!(restored["method"].as_str().unwrap().contains("RevertDocument"), "{restored}");
    let reloaded = live.lock().unwrap().clone();
    assert_ne!(reloaded, saved, "the mock's reload lists the tracks in another order");
    assert_eq!(crate::tools::board_history::same_board_difference(&reloaded, &saved), None, "KiCad holds the board as before the swap");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), saved, "the file holds the checkpoint");
    // Review L5: with kicad-cli present the sync check runs and must say in
    // sync; without it the field is null (and says why), never false.
    if std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("kicad-cli").is_file())) {
        let ctx = crate::tools::ToolContext::new(
            ServerConfig { kicad_cli: "kicad-cli".into(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: false, eager_toolsets: false },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        );
        let checked = crate::tools::schematic_sync::check(&ctx, &reloaded, &dir.path().join("t.kicad_sch")).await;
        assert_eq!(checked.in_sync, Some(true), "the undone swap leaves schematic and board in sync: {:?}", checked.json());
    }
    assert_ne!(restored["schematic_sync"]["in_sync"], false, "{restored}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), schematic_text([Some("C"), Some("B"), Some("A"), None]), "the schematic is back too");
    assert!(restored["files"].to_string().contains("t.kicad_sch") && restored["not_restored"] == json!([]), "{restored}");
}

#[test]
fn the_no_swap_decision_says_why() {
    let metrics = |open: &[&str]| optimise::Metrics { verdict: "tight".into(), doomed: 0, blocked: 1, blocked_nets: BTreeSet::new(), escape_reasons: 0, crossings: 0, vias: 0, length_mm: 0.0, open_nets: open.iter().map(|s| s.to_string()).collect(), airwires: open.len() };
    let intent = intent_with(vec![connector_group()]);
    let model = model_of(&board_text(["/C", "/B", "/A", "x"], ""), &intent);
    let domains = prepare(&intent, &model, Path::new("."), None).domains;
    let done = Suggestion { baseline: metrics(&[]), ranked: vec![], domains: domains.clone(), considered: 0, verified: 0, overlap_dropped: 0 };
    let r = render(&done, &model, Path::new("b.kicad_pcb"), None, "sha", &BTreeMap::new(), 3);
    assert!(r.best.is_none() && r.decision.starts_with("No swap needed"), "{}", r.decision);
    let stuck = Suggestion { baseline: metrics(&["/A", "/SWDIO"]), ranked: vec![], domains, considered: 4, verified: 4, overlap_dropped: 0 };
    let r = render(&stuck, &model, Path::new("b.kicad_pcb"), None, "sha", &BTreeMap::new(), 3);
    assert!(r.decision.starts_with("No swap improves") && r.decision.contains("cannot move): /SWDIO") && r.decision.contains("Move a part"), "{}", r.decision);
}

// ─── Pass 29 review ─────────────────────────────────────────────────────────

async fn handler_with_cli(cli: &str) -> crate::mcp::handler::McpHandler {
    crate::mcp::handler::McpHandler::new(ServerConfig { kicad_cli: cli.into(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap()
}

fn kicad_cli_present() -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("kicad-cli").is_file()))
}

fn actions(out: &Value) -> Vec<String> {
    out["needs_action"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn h1_a_board_only_undo_is_reported_with_the_step_that_resyncs_and_following_it_brings_both_back() {
    // swap -> a Ctrl-Z-like revert of the board only -> the pre-check says
    // the schematic disagrees, names restore_checkpoint only 'schematic' ->
    // follow it -> in sync, and the next suggestion works again.
    if !kicad_cli_present() {
        return;
    }
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let original_sch = std::fs::read_to_string(&sch).unwrap();
    let original_board = std::fs::read_to_string(&board).unwrap();
    let h = handler().await;
    call(&h, 1, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    let s = call(&h, 2, "suggest_pin_swaps", json!({"board": board})).await;
    let applied = call(&h, 3, "apply_pin_swaps", s["best"]["apply_args"].clone()).await;
    assert_eq!(applied["applied"], true);
    // Ctrl-Z in KiCad: the board goes back, the schematic does not, and no
    // Konnect call is logged for it.
    std::fs::write(&board, &original_board).unwrap();
    let check = call(&h, 4, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert_eq!(actions(&check)[0], "resync_schematic", "{:?}", actions(&check));
    let resync = &check["needs_action"][0];
    assert!(resync["count"].as_u64().unwrap() >= 2, "{resync}");
    assert_eq!(resync["tool"], "restore_checkpoint");
    assert_eq!(resync["args"]["only"], "schematic");
    assert!(!actions(&check).contains(&"ask_user_schematic_or_board".to_string()), "the undone swap explains every pad");
    assert!(resync["why"].as_str().unwrap().contains("Do not use update_pcb_from_schematic"), "{resync}");
    assert!(check["recommendation"].as_str().unwrap().starts_with("FIRST RESYNC THE SCHEMATIC"));
    assert!(!check.to_string().contains("\"available\":true"), "no swap is named while out of sync");
    // suggest and apply refuse too, naming the same step.
    let s2 = call(&h, 5, "suggest_pin_swaps", json!({"board": board})).await;
    assert!(s2["decision"].as_str().unwrap().contains("FIRST RESYNC THE SCHEMATIC"), "{s2}");
    let refused = raw(&h, 6, "apply_pin_swaps", applied_args_again(&s)).await;
    assert!(refused.to_string().contains("disagree") && !refused.to_string().contains("update_pcb_from_schematic first"), "{refused}");
    // Follow the step.
    let swapped_sch = std::fs::read_to_string(&sch).unwrap();
    let fixed = call(&h, 7, "restore_checkpoint", resync["args"].clone()).await;
    assert_eq!(fixed["schematic_sync"]["in_sync"], true, "{fixed}");
    let keys: Vec<PadKey> = (1..=4).map(|n| key("J1", &n.to_string())).collect();
    assert_eq!(schematic::read_back(&std::fs::read_to_string(&sch).unwrap(), &keys).unwrap(), schematic::read_back(&original_sch, &keys).unwrap());
    // The safety copy holds the schematic as it was before the restore.
    let safety = fixed["previous_state_checkpoint"].as_str().unwrap();
    assert_eq!(std::fs::read_to_string(dir.path().join(format!(".konnect/checkpoints/t/{safety}.kicad_sch"))).unwrap(), swapped_sch);
    let after = call(&h, 8, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert!(!actions(&after).contains(&"resync_schematic".to_string()));
    assert_eq!(after["schematic_sync"]["in_sync"], true);
}

fn applied_args_again(s: &Value) -> Value {
    let mut a = s["best"]["apply_args"].clone();
    a.as_object_mut().unwrap().remove("expected_plan_revision");
    a
}

#[tokio::test]
async fn h1_restoring_an_older_checkpoint_after_a_swap_puts_both_back_in_sync() {
    if !kicad_cli_present() {
        return;
    }
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let original_sch = std::fs::read_to_string(&sch).unwrap();
    let h = handler().await;
    let older = call(&h, 1, "checkpoint_board", json!({"board": board, "label": "older"})).await;
    let s = call(&h, 2, "suggest_pin_swaps", json!({"board": board})).await;
    call(&h, 3, "apply_pin_swaps", s["best"]["apply_args"].clone()).await;
    let restored = call(&h, 4, "restore_checkpoint", json!({"board": board, "checkpoint": older["checkpoint"]})).await;
    assert_eq!(restored["schematic_sync"]["in_sync"], true, "{restored}");
    assert!(restored.get("warning").is_none(), "{restored}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), original_sch);
    // A checkpoint holding only the board (written before this fix) is
    // still restorable, with a warning and the sync check saying it is off.
    let applied = call(&h, 5, "apply_pin_swaps", s["best"]["apply_args"].clone()).await;
    let id = applied["checkpoint_before"].as_str().unwrap().to_string();
    let cp = dir.path().join(".konnect/checkpoints/t");
    std::fs::remove_file(cp.join(format!("{id}.kicad_sch"))).unwrap();
    let meta_path = cp.join(format!("{id}.json"));
    let mut meta: Value = serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    meta["sidecars"].as_object_mut().unwrap().remove("kicad_sch");
    std::fs::write(&meta_path, meta.to_string()).unwrap();
    let legacy = call(&h, 6, "restore_checkpoint", json!({"board": board, "checkpoint": id})).await;
    assert!(legacy["warning"].as_str().unwrap().contains("DISAGREE"), "{legacy}");
    assert_eq!(legacy["schematic_sync"]["in_sync"], false);
    assert_eq!(legacy["schematic_sync"]["actions"][0]["args"]["only"], "schematic", "{}", legacy["schematic_sync"]);
}

#[tokio::test]
async fn m1_a_label_on_the_new_stub_that_merges_a_net_is_refused_and_nothing_changes() {
    if !kicad_cli_present() {
        return;
    }
    // Move /B from J1.2 to the free J1.4: its stub runs left from (147.32,
    // 101.6). A stray label of /A sits on that stub's path.
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let text = std::fs::read_to_string(&sch).unwrap().replace("(sheet_instances", "(label \"A\" (at 146.05 101.6 0) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid \"stray\"))\n\t(sheet_instances");
    std::fs::write(&sch, &text).unwrap();
    let before_board = std::fs::read_to_string(&board).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "assignments": [{"pad": "J1.2", "net": null, "group": "J1_free"}, {"pad": "J1.4", "net": "/B", "group": "J1_free"}], "dry_run": false});
    let r = raw(&h, 1, "apply_pin_swaps", args.clone()).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("is taken by a label"), "{r}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), text);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before_board);
    let left = std::fs::read_dir(dir.path().join(".konnect/checkpoints/t")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "a refused apply leaves no checkpoint (Low 10)");
    // A kicad-cli that exists but fails refuses instead of skipping the check.
    std::fs::write(&sch, schematic_text([Some("C"), Some("B"), Some("A"), None])).unwrap();
    let failing = handler_with_cli("/bin/false").await;
    let r = raw(&failing, 2, "apply_pin_swaps", args.clone()).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("netlist export failed"), "{r}");
    // A kicad-cli that is not there: applied, and the response says what
    // was not checked.
    let missing = handler_with_cli("/nonexistent/kicad-cli").await;
    let done = {
        let result = raw(&missing, 3, "apply_pin_swaps", args).await;
        assert_ne!(result["isError"], true, "{result}");
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert!(done["verified"]["schematic"].as_str().unwrap().starts_with("NOT CHECKED BY KICAD"), "{}", done["verified"]);
}

#[test]
fn m2_a_candidate_repeating_half_or_more_of_a_tried_swap_is_dropped() {
    let tried: BTreeSet<String> = ["J5.3=/PA1;J5.4=/PA0;J6.3=/PB5;J6.5=/PB9".to_string()].into();
    let ch = |pairs: &[(&str, &str, Option<&str>)]| -> Changes { pairs.iter().map(|(r, p, n)| (key(r, p), n.map(str::to_string))).collect() };
    // The J5 half: 2 of the undone swap's 4 moves.
    assert!(optimise::repeats_tried(&ch(&[("J5", "3", Some("/PA1")), ("J5", "4", Some("/PA0"))]), &tried));
    // One of its 4 moves in a 2-move candidate: a new experiment
    // (re-review Low: counted against the undone swap, not the candidate).
    assert!(!optimise::repeats_tried(&ch(&[("J5", "3", Some("/PA1")), ("J5", "9", Some("/PA9"))]), &tried));
    // A whole small undone swap inside a larger candidate is a repeat.
    let small: BTreeSet<String> = ["J1.1=/A;J1.3=/C".to_string()].into();
    assert!(optimise::repeats_tried(&ch(&[("J1", "1", Some("/A")), ("J1", "3", Some("/C")), ("J1", "5", Some("/E")), ("J1", "6", Some("/F")), ("J1", "7", Some("/G"))]), &small));
    // A different swap of the same pads.
    assert!(!optimise::repeats_tried(&ch(&[("J5", "3", Some("/PA2")), ("J5", "5", Some("/PA1")), ("J5", "6", Some("/PA3"))]), &tried));
}

#[test]
fn m3_only_a_swap_that_frees_an_airwire_or_cuts_crossings_without_vias_is_recommended() {
    let m = |blocked: usize, blocked_nets: &[&str], crossings: usize, vias: usize, length: f64| optimise::Metrics {
        verdict: "tight".into(), doomed: 0, blocked, blocked_nets: blocked_nets.iter().map(|s| s.to_string()).collect(), escape_reasons: 0, crossings, vias, length_mm: length, open_nets: ["/A".to_string()].into(), airwires: 1,
    };
    let base = m(2, &["/A", "/B"], 10, 8, 100.0);
    assert!(not_recommended(&m(2, &["/A", "/B"], 10, 8, 90.0), &base).unwrap().contains("airwire length only"));
    assert!(not_recommended(&m(2, &["/A", "/B"], 7, 9, 99.0), &base).unwrap().contains("trades crossings"));
    assert!(not_recommended(&m(1, &["/A"], 10, 8, 100.0), &base).is_none(), "frees /B");
    assert!(not_recommended(&m(2, &["/A", "/B"], 7, 8, 100.0), &base).is_none(), "fewer crossings, no more vias");
}

#[test]
fn d3_both_channels_of_a_differential_pair_flip_and_move_together() {
    // Channel 0 = pads 1/2 carries /X_P and /Y_P, channel 1 = pads 3/4 the
    // _N halves: the channels are linked.
    let text = board_text(["/C", "/B", "/A", "x"], "")
        .replace("(net \"/A\") (uuid \"U1-p1\")", "(net \"/X_P\") (uuid \"U1-p1\")")
        .replace("(net \"/B\") (uuid \"U1-p2\")", "(net \"/Y_P\") (uuid \"U1-p2\")")
        .replace("(net \"/C\") (uuid \"U1-p3\")", "(net \"/X_N\") (uuid \"U1-p3\")")
        .replace("(net \"unconnected-(U1-P4-Pad4)\") (uuid \"U1-p4\")", "(net \"/Y_N\") (uuid \"U1-p4\")");
    let esd = SwapGroup { id: "esd".into(), kind: "esd_channels".into(), part: "U1".into(), channels: vec![vec!["1".into(), "2".into()], vec!["3".into(), "4".into()]], reversible: true, source: "s".into(), ..Default::default() };
    let intent = intent_with(vec![esd]);
    let model = model_of(&text, &intent);
    let d = &prepare(&intent, &model, Path::new("."), None).domains[0];
    assert_eq!(d.linked_channels, vec![(0, 1)]);
    // 2 permutations x (no flip, both flipped) = 4, not 8.
    assert_eq!(d.configs.len(), 4, "{:?}", d.configs);
    assert!(d.refused.iter().any(|r| r["reason"].as_str().unwrap().contains("D3")));
    let half = json!({"assignments": [{"pad": "U1.1", "net": "/Y_P", "group": "esd"}, {"pad": "U1.2", "net": "/X_P", "group": "esd"}]});
    let e = validate(&half, std::slice::from_ref(d)).unwrap_err();
    assert!(e.contains("differential pair") && e.contains("D3"), "{e}");
    let both = json!({"assignments": [{"pad": "U1.1", "net": "/Y_P", "group": "esd"}, {"pad": "U1.2", "net": "/X_P", "group": "esd"}, {"pad": "U1.3", "net": "/Y_N", "group": "esd"}, {"pad": "U1.4", "net": "/X_N", "group": "esd"}]});
    assert!(validate(&both, std::slice::from_ref(d)).is_ok());
}

#[test]
fn m4_a_net_leaves_a_5v_tolerant_pin_only_at_3v3_and_fast_nets_stay_off_low_frequency_nrf_pins() {
    // ST: TX on PB6 (FTf) may go to PA9 only if PA9 is FT too; here PA9 is TTa.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mcu.xml"), r#"<Mcu RefName="T"><Pin Name="PA9" Position="1" Type="I/O"><Signal Name="USART1_TX"/></Pin><Pin Name="PA10" Position="2" Type="I/O"><Signal Name="USART1_RX"/></Pin><Pin Name="PB6" Position="3" Type="I/O"><Signal Name="USART1_TX"/></Pin><Pin Name="PB7" Position="4" Type="I/O"><Signal Name="USART1_RX"/></Pin></Mcu>"#).unwrap();
    std::fs::write(dir.path().join("ds.txt"), " PA9 I/O TTa - x\n PA10 I/O FT - x\n PB6 I/O FTf - x\n PB7 I/O FTf - x\n").unwrap();
    let text = board_text(["/C", "/B", "/A", "x"], "").replace("(net \"/A\") (uuid \"U1-p1\")", "(net \"unconnected-(U1-PA9-Pad1)\") (uuid \"U1-p1\")").replace("(net \"/B\") (uuid \"U1-p2\")", "(net \"unconnected-(U1-PA10-Pad2)\") (uuid \"U1-p2\")").replace("(net \"/C\") (uuid \"U1-p3\")", "(net \"/TX\") (uuid \"U1-p3\")").replace("(net \"unconnected-(U1-P4-Pad4)\") (uuid \"U1-p4\")", "(net \"/RX\") (uuid \"U1-p4\")");
    let mut group = SwapGroup {
        id: "uart".into(),
        kind: "peripheral".into(),
        part: "U1".into(),
        signals: [("/TX".to_string(), "USART1_TX".to_string()), ("/RX".to_string(), "USART1_RX".to_string())].into(),
        pin_data: Some(PinDataFiles { mcu: "mcu.xml".into(), gpio: None, datasheet: Some("ds.txt".into()) }),
        pads: vec!["1".into(), "2".into(), "3".into(), "4".into()],
        source: "test".into(),
        ..Default::default()
    };
    let resolve = |g: &SwapGroup| {
        let intent = intent_with(vec![g.clone()]);
        let model = model_of(&text, &intent);
        prepare(&intent, &model, dir.path(), None).domains.remove(0)
    };
    let d = resolve(&group);
    assert!(d.configs.iter().all(|c| c.get("1") != Some(&Some("/TX".to_string()))), "TX never on the TTa pin: {:?}", d.configs);
    assert!(d.limits["io_structure"].as_str().unwrap().starts_with("checked"));
    assert_eq!(d.configs.len(), 2, "RX may go to FT PA10");
    group.signal_level_v = Some(3.3);
    assert_eq!(resolve(&group).configs.len(), 4, "a 3.3 V signal may use TTa pins");
    // The signal must be on its declared pin (review Low 3).
    let mut wrong = group.clone();
    wrong.signals = [("/TX".to_string(), "USART1_RX".to_string())].into();
    assert!(resolve(&wrong).error.unwrap().contains("does not carry USART1_RX"));
    // nRF52840: J1 stands in for the module; its pads are named by the
    // board's unconnected nets. P0.02 is low-frequency only.
    let nrf = board_text(["/FAST", "/LED", "unconnected-(J1-P0.02-Pad3)", "unconnected-(J1-P0.08-Pad4)"], "");
    let g = SwapGroup { id: "nrf".into(), kind: "gpio".into(), part: "J1".into(), pads: vec!["1".into(), "2".into(), "3".into(), "4".into()], device: Some("nRF52840".into()), slow_nets: vec!["/LED".into()], source: "PS".into(), ..Default::default() };
    let intent = intent_with(vec![g]);
    let model = model_of(&nrf, &intent);
    let d = prepare(&intent, &model, Path::new("."), None).domains.remove(0);
    assert!(!d.admits("/FAST", "3"), "a fast net stays off P0.02");
    assert!(d.admits("/FAST", "4") && d.admits("/LED", "3"));
    assert!(d.limits["pin_speed"].as_str().unwrap().starts_with("checked"));
    let e = validate(&json!({"assignments": [{"pad": "J1.1", "net": null, "group": "nrf"}, {"pad": "J1.3", "net": "/FAST", "group": "nrf"}]}), std::slice::from_ref(&d)).unwrap_err();
    assert!(e.contains("low-frequency"), "{e}");
}

#[tokio::test]
async fn review_lows_holes_unknown_groups_and_a_checkpoint_that_cannot_be_written() {
    // A pad with no number (a non-plated hole) is never a target.
    let text = board_text(["/C", "/B", "/A", "x"], "").replace("(pad \"4\" smd rect (at 0 3) (size 1 0.8) (layers \"F.Cu\") (net \"x\") (uuid \"J1-p4\"))", "(pad \"\" np_thru_hole circle (at 0 3) (size 1 1) (drill 1) (layers \"*.Cu\") (uuid \"J1-h\"))");
    let g = SwapGroup { id: "h".into(), kind: "connector".into(), part: "J1".into(), pads: vec!["1".into(), "2".into(), "3".into(), "".into()], source: "s".into(), ..Default::default() };
    let intent = intent_with(vec![g]);
    let d = prepare(&intent, &model_of(&text, &intent), Path::new("."), None).domains.remove(0);
    assert!(!d.current.contains_key(""), "{:?}", d.current);
    assert!(d.refused.iter().any(|r| r["reason"].as_str().unwrap().contains("non-plated hole")));
    // An unknown group id is an error.
    let (dir, board) = project(vec![connector_group()]);
    let h = handler().await;
    let r = raw(&h, 1, "suggest_pin_swaps", json!({"board": board, "groups": ["nope"]})).await;
    assert_eq!(r["isError"], true);
    assert!(r.to_string().contains("no swap group 'nope'"), "{r}");
    // A checkpoint that cannot be written stops the apply (review Low 9).
    std::fs::create_dir_all(dir.path().join(".konnect")).unwrap();
    std::fs::write(dir.path().join(".konnect/checkpoints"), "not a directory").unwrap();
    let before = std::fs::read_to_string(&board).unwrap();
    let r = raw(&h, 2, "apply_pin_swaps", json!({"board": board, "assignments": [{"pad": "J1.1", "net": "/A", "group": "J1_free"}, {"pad": "J1.3", "net": "/C", "group": "J1_free"}], "dry_run": false})).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("checkpoint"), "{r}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before);
}

#[test]
fn m1_every_pin_of_the_netlist_is_held_to_the_plan() {
    let n = |pairs: &[(&str, &str, &str)]| -> BTreeMap<PadKey, String> { pairs.iter().map(|(r, p, net)| (key(r, p), net.to_string())).collect() };
    let n0 = n(&[("U1", "12", "unconnected-(U1-PA2-Pad12)"), ("U1", "20", "/STATUS_LED"), ("D1", "2", "/VBUS_F"), ("F1", "2", "/VBUS_F")]);
    let mut changes = Changes::new();
    changes.insert(key("U1", "12"), Some("/STATUS_LED".into()));
    changes.insert(key("U1", "20"), None);
    // As planned.
    let good = n(&[("U1", "12", "/STATUS_LED"), ("U1", "20", "unconnected-(U1-PB2-Pad20)"), ("D1", "2", "/VBUS_F"), ("F1", "2", "/VBUS_F")]);
    assert!(unplanned_netlist_changes(&n0, &good, &changes).is_empty());
    // The review's merge: VBUS_F swallowed by STATUS_LED on pins the plan
    // never touched.
    let merged = n(&[("U1", "12", "/STATUS_LED"), ("U1", "20", "unconnected-(U1-PB2-Pad20)"), ("D1", "2", "/STATUS_LED"), ("F1", "2", "/STATUS_LED")]);
    assert_eq!(unplanned_netlist_changes(&n0, &merged, &changes), vec!["D1.2: /VBUS_F -> /STATUS_LED".to_string(), "F1.2: /VBUS_F -> /STATUS_LED".to_string()]);
}

// ─── Pass 29 re-review ──────────────────────────────────────────────────────

/// Rename net B to B_USER on every label of the fixture schematic (the
/// user's edit in eeschema, not yet pushed to the board).
fn user_renames_b(sch: &Path) {
    let text = std::fs::read_to_string(sch).unwrap().replace("(label \"B\"", "(label \"B_USER\"");
    std::fs::write(sch, text).unwrap();
}

#[tokio::test]
async fn r_h1_a_users_schematic_edit_after_a_swap_is_reported_and_asked_about_never_restored() {
    if !kicad_cli_present() {
        return;
    }
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let h = handler().await;
    let applied = call(&h, 1, "apply_pin_swaps", json!({"board": board, "assignments": [{"pad": "J1.1", "net": "/A", "group": "J1_free"}, {"pad": "J1.3", "net": "/C", "group": "J1_free"}], "dry_run": false})).await;
    assert_eq!(applied["applied"], true);
    call(&h, 2, "checkpoint_board", json!({"board": board, "label": "after-swap-routing"})).await;
    user_renames_b(&sch);
    let edited = std::fs::read_to_string(&sch).unwrap();
    let check = call(&h, 3, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert_eq!(actions(&check)[0], "ask_user_schematic_or_board", "{:?}", actions(&check));
    assert!(!actions(&check).contains(&"resync_schematic".to_string()), "nothing explains the edit, so no restore");
    let ask = &check["needs_action"][0];
    assert!(ask["tool"].is_null() && ask.get("args").is_none(), "{ask}");
    let pads: Vec<&str> = ask["pads"].as_array().unwrap().iter().map(|p| p["pad"].as_str().unwrap()).collect();
    assert!(pads.contains(&"U1.2") && pads.contains(&"J1.2"), "{pads:?}");
    assert_eq!(ask["pads"][0]["schematic"], "/B_USER");
    assert_eq!(ask["pads"][0]["board"], "/B");
    assert!(ask["why"].as_str().unwrap().contains("ask the user"), "{ask}");
    assert!(check["recommendation"].as_str().unwrap().starts_with("THE SCHEMATIC AND THE BOARD DISAGREE"));
    // suggest and apply say the same and change nothing.
    let s = call(&h, 4, "suggest_pin_swaps", json!({"board": board})).await;
    assert!(s["best"].is_null() && s["decision"].as_str().unwrap().contains("ask the user"), "{s}");
    let r = raw(&h, 5, "apply_pin_swaps", json!({"board": board, "assignments": [{"pad": "J1.1", "net": "/C", "group": "J1_free"}, {"pad": "J1.3", "net": "/A", "group": "J1_free"}], "dry_run": false})).await;
    assert_eq!(r["isError"], true);
    assert!(r.to_string().contains("ask the user"), "{r}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), edited, "the user's edit survives");
}

#[tokio::test]
async fn r_h1_an_undone_swap_plus_a_user_edit_splits_into_a_pad_restore_and_a_question() {
    if !kicad_cli_present() {
        return;
    }
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let original_board = std::fs::read_to_string(&board).unwrap();
    let h = handler().await;
    call(&h, 1, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    call(&h, 2, "apply_pin_swaps", json!({"board": board, "assignments": [{"pad": "J1.1", "net": "/A", "group": "J1_free"}, {"pad": "J1.3", "net": "/C", "group": "J1_free"}], "dry_run": false})).await;
    // Ctrl-Z on the board, and the user's rename in the schematic.
    std::fs::write(&board, &original_board).unwrap();
    user_renames_b(&sch);
    let check = call(&h, 3, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert_eq!(&actions(&check)[..2], &["resync_schematic".to_string(), "ask_user_schematic_or_board".to_string()], "{:?}", actions(&check));
    let resync = check["needs_action"][0].clone();
    assert_eq!(resync["args"]["pads"], json!(["J1.1", "J1.3"]), "only the swap's pads: {resync}");
    let fixed = call(&h, 4, "restore_checkpoint", resync["args"].clone()).await;
    assert!(fixed["previous_state_checkpoint"].is_string(), "{fixed}");
    let back = schematic::read_back(&std::fs::read_to_string(&sch).unwrap(), &[key("J1", "1"), key("J1", "3"), key("J1", "2")]).unwrap();
    assert_eq!(back[&key("J1", "1")].as_deref(), Some("/C"), "the swap's pads are back");
    assert_eq!(back[&key("J1", "2")].as_deref(), Some("/B_USER"), "the user's edit survives");
    let after = call(&h, 5, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert_eq!(actions(&after)[0], "ask_user_schematic_or_board", "{:?}", actions(&after));
    assert!(!actions(&after).contains(&"resync_schematic".to_string()));
}

#[tokio::test]
async fn r_h1_the_precheck_checks_sync_on_every_call_and_says_when_it_was_skipped() {
    let (_dir, board) = project(vec![connector_group()]);
    let h = handler().await;
    let check = call(&h, 1, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    if kicad_cli_present() {
        assert_eq!(check["schematic_sync"]["in_sync"], true, "{}", check["schematic_sync"]);
    }
    let missing = handler_with_cli("/nonexistent/kicad-cli").await;
    let check = call(&missing, 2, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert!(check["schematic_sync"]["in_sync"].is_null());
    assert!(check["schematic_sync"]["note"].as_str().unwrap().contains("skipped"), "{}", check["schematic_sync"]);
    assert!(check["verdict"].is_string(), "the analysis still ran");
}

#[tokio::test]
async fn r_m1_an_older_intent_loads_with_its_stale_group_disabled_and_every_edit_works() {
    let (dir, board) = project(vec![connector_group()]);
    // An intent written before peripheral groups needed pads.
    let intent = json!({"schema": 1, "swap_groups": [
        {"id": "J1_free", "kind": "connector", "part": "J1", "pads": ["1", "2", "3", "4"], "source": "user"},
        {"id": "uart", "kind": "peripheral", "part": "U1", "signals": {"/A": "USART1_TX"}, "pin_data": {"mcu": "m.xml"}, "source": "ST"}
    ]});
    std::fs::write(dir.path().join("t.intent.json"), serde_json::to_string_pretty(&intent).unwrap()).unwrap();
    let h = handler().await;
    let check = call(&h, 1, "check_routability", json!({"board": board, "airwires": "mst"})).await;
    assert!(check.get("intent_note").is_none(), "the intent loads: {}", check["intent_note"]);
    let s = call(&h, 2, "suggest_pin_swaps", json!({"board": board})).await;
    let warnings = s["swap_group_warnings"].to_string();
    assert!(warnings.contains("'uart' is disabled") && warnings.contains("add pads"), "{warnings}");
    assert!(!s["best"].is_null(), "the valid group still works: {}", s["decision"]);
    // An unrelated edit works and names the disabled group.
    let set = call(&h, 3, "set_design_intent", json!({"project": board, "notes": ["routing note"]})).await;
    assert!(set["swap_group_warnings"].to_string().contains("'uart'"), "{set}");
    // A rewrite works too, including to no groups.
    let set = call(&h, 4, "set_design_intent", json!({"project": board, "swap_groups": []})).await;
    assert_eq!(set["swap_group_warnings"], json!([]));
    // A new group that cannot resolve is still refused.
    let bad = raw(&h, 5, "set_design_intent", json!({"project": board, "swap_groups": [{"id": "g", "kind": "gpio", "part": "U1", "pads": ["4", "9"], "source": "s"}]})).await;
    assert_eq!(bad["isError"], true, "{bad}");
}

#[tokio::test]
async fn r_m1_a_group_a_swap_made_stale_does_not_block_unrelated_edits() {
    // Group on U1.3 (/C) and U1.4 (free): resolves. Then /C leaves U1.3
    // (as a swap elsewhere would leave it): no movable net, stale.
    let g = SwapGroup { id: "u1".into(), kind: "gpio".into(), part: "U1".into(), pads: vec!["3".into(), "4".into()], source: "s".into(), ..Default::default() };
    let (_dir, board) = project(vec![g]);
    let text = std::fs::read_to_string(&board).unwrap().replace("(net \"/C\") (uuid \"U1-p3\")", "(net \"unconnected-(U1-P3-Pad3)\") (uuid \"U1-p3\")");
    std::fs::write(&board, text).unwrap();
    let h = handler().await;
    let set = call(&h, 1, "set_design_intent", json!({"project": board, "notes": ["n"]})).await;
    assert!(set["swap_group_warnings"].to_string().contains("'u1' is disabled"), "{set}");
}

#[test]
fn r_m2_st_debug_names_and_pin_functions_are_protected() {
    let intent = intent_with(vec![]);
    let model = model_of(&board_text(["/C", "/B", "/A", "x"], ""), &intent);
    for net in ["/JTDI", "/JTDO", "/JTMS", "/JTCK", "/NJTRST", "/TRACESWO", "/TRACECLK", "/TRACED2", "/SWO"] {
        assert!(protected_net(net, &intent, &model, false).unwrap().contains("debug"), "{net}");
    }
    // A net named for the debug function of the pin it sits on stays put.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mcu.xml"), r#"<Mcu RefName="H"><Pin Name="PB3(JTDO/TRACESWO)" Position="1" Type="I/O"><Signal Name="DEBUG_JTDO-SWO"/><Signal Name="GPIO"/></Pin><Pin Name="PB4" Position="2" Type="I/O"><Signal Name="GPIO"/></Pin><Pin Name="PB5" Position="3" Type="I/O"><Signal Name="GPIO"/></Pin><Pin Name="PB6" Position="4" Type="I/O"><Signal Name="GPIO"/></Pin></Mcu>"#).unwrap();
    let text = board_text(["/C", "/B", "/A", "x"], "").replace("(net \"/A\") (uuid \"U1-p1\")", "(net \"/DBG_OUT\") (uuid \"U1-p1\")");
    let g = SwapGroup { id: "g".into(), kind: "gpio".into(), part: "U1".into(), pads: vec!["1".into(), "2".into(), "3".into(), "4".into()], pin_data: Some(PinDataFiles { mcu: "mcu.xml".into(), gpio: None, datasheet: None }), source: "s".into(), ..Default::default() };
    let intent = intent_with(vec![g.clone()]);
    let d = prepare(&intent, &model_of(&text, &intent), dir.path(), None).domains.remove(0);
    assert!(d.movable.contains("/DBG_OUT"), "a net not named for the function may move");
    let text = text.replace("/DBG_OUT", "/MCU_SWO_OUT");
    let d = prepare(&intent, &model_of(&text, &intent), dir.path(), None).domains.remove(0);
    assert!(!d.movable.contains("/MCU_SWO_OUT"));
    assert!(d.refused.iter().any(|r| r["reason"].as_str().unwrap().contains("DEBUG_JTDO-SWO")), "{:?}", d.refused);
}

#[test]
fn r_low_a_pair_keeps_adjacent_channels_on_a_four_channel_part() {
    // Four channels of one pad each: pads 1..4 carry /X_P, /X_N, /A, /B.
    let text = board_text(["/C", "/B", "/A", "x"], "")
        .replace("(net \"/A\") (uuid \"U1-p1\")", "(net \"/X_P\") (uuid \"U1-p1\")")
        .replace("(net \"/B\") (uuid \"U1-p2\")", "(net \"/X_N\") (uuid \"U1-p2\")")
        .replace("(net \"/C\") (uuid \"U1-p3\")", "(net \"/Q\") (uuid \"U1-p3\")")
        .replace("(net \"unconnected-(U1-P4-Pad4)\") (uuid \"U1-p4\")", "(net \"/R\") (uuid \"U1-p4\")");
    let esd = SwapGroup { id: "esd".into(), kind: "esd_channels".into(), part: "U1".into(), channels: vec![vec!["1".into()], vec!["2".into()], vec!["3".into()], vec!["4".into()]], source: "s".into(), ..Default::default() };
    let intent = intent_with(vec![esd]);
    let d = prepare(&intent, &model_of(&text, &intent), Path::new("."), None).domains.remove(0);
    assert!(!d.configs.is_empty());
    let slot = |c: &groups::Config, net: &str| c.iter().find(|(_, n)| n.as_deref() == Some(net)).map(|(p, _)| p.parse::<i32>().unwrap()).unwrap();
    assert!(d.configs.iter().all(|c| (slot(c, "/X_P") - slot(c, "/X_N")).abs() == 1), "{:?}", d.configs);
}

#[test]
fn r_low_an_unparsed_current_pin_counts_as_five_volt_tolerant() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mcu.xml"), r#"<Mcu RefName="T"><Pin Name="PA9" Position="1" Type="I/O"><Signal Name="GPIO"/></Pin><Pin Name="PA10" Position="2" Type="I/O"><Signal Name="GPIO"/></Pin><Pin Name="PB6" Position="3" Type="I/O"><Signal Name="GPIO"/></Pin><Pin Name="PB7" Position="4" Type="I/O"><Signal Name="GPIO"/></Pin></Mcu>"#).unwrap();
    // The datasheet text gives PA9 (TTa), PA10 (FT) and PB7, not PB6.
    std::fs::write(dir.path().join("ds.txt"), " PA9 I/O TTa - x\n PA10 I/O FT - x\n PB7 I/O FT - x\n").unwrap();
    let text = board_text(["/C", "/B", "/A", "x"], "").replace("(net \"/A\") (uuid \"U1-p1\")", "(net \"unconnected-(U1-PA9-Pad1)\") (uuid \"U1-p1\")").replace("(net \"/B\") (uuid \"U1-p2\")", "(net \"unconnected-(U1-PA10-Pad2)\") (uuid \"U1-p2\")");
    let g = SwapGroup { id: "g".into(), kind: "gpio".into(), part: "U1".into(), pads: vec!["1".into(), "2".into(), "3".into(), "4".into()], pin_data: Some(PinDataFiles { mcu: "mcu.xml".into(), gpio: None, datasheet: Some("ds.txt".into()) }), source: "s".into(), ..Default::default() };
    let intent = intent_with(vec![g]);
    let d = prepare(&intent, &model_of(&text, &intent), dir.path(), None).domains.remove(0);
    // /C sits on PB6 (no parsed structure): not onto TTa PA9, onto FT PA10.
    assert!(!d.admits("/C", "1") && d.admits("/C", "2"), "{:?}", d.allowed);
}

#[tokio::test]
async fn r_dispatch_restore_takes_pads_only_with_only_schematic() {
    let (_dir, board) = project(vec![connector_group()]);
    let h = handler().await;
    let cp = call(&h, 1, "checkpoint_board", json!({"board": board, "label": "x"})).await;
    let r = raw(&h, 2, "restore_checkpoint", json!({"board": board, "checkpoint": cp["checkpoint"], "pads": ["J1.1"]})).await;
    assert!(r.to_string().contains("pads needs only"), "{r}");
    let r = raw(&h, 3, "restore_checkpoint", json!({"board": board, "checkpoint": cp["checkpoint"], "only": "schematic", "pads": ["J1.1"], "bogus": 1})).await;
    assert_eq!(r["isError"], true, "the closed schema refuses unknown fields");
    if kicad_cli_present() {
        let ok = call(&h, 4, "restore_checkpoint", json!({"board": board, "checkpoint": cp["checkpoint"], "only": "schematic", "pads": ["J1.1"]})).await;
        assert!(ok["note"].as_str().unwrap().contains("already matched"), "{ok}");
    }
}

// ─── Pass 32 (#8): advice that converges ────────────────────────────────────

#[test]
fn pass32_small_cuts_are_marginal_and_reversals_of_applied_swaps_are_tabu() {
    use crate::tools::route_log::SwapHistory;
    let m = |crossings: usize, vias: usize| optimise::Metrics {
        verdict: "tight".into(), doomed: 0, blocked: 0, blocked_nets: BTreeSet::new(), escape_reasons: 0, crossings, vias, length_mm: 100.0, open_nets: ["/A".to_string()].into(), airwires: 1,
    };
    // The board run's pre-route advice: crossings 26 -> 24, vias 44 -> 43.
    let base = m(26, 44);
    let why = not_recommended(&m(24, 43), &base).unwrap();
    assert!(why.contains("under the margin") && why.contains("at least 3 crossings"), "{why}");
    assert!(not_recommended(&m(23, 44), &base).is_none(), "3 crossings (10 % of 26, rounded up) clears it");
    assert!(not_recommended(&m(26, 42), &base).is_none(), "2 vias clear it");
    assert!(not_recommended(&m(26, 43), &base).unwrap().contains("under the margin"));
    // Tabu: /NRF_IRQ was moved off U4.29; moving it back is not advice
    // until an import with the current pin left it open.
    let mut h = SwapHistory::default();
    h.left.insert("/NRF_IRQ".into(), ["U4.29".to_string()].into());
    let back: Changes = [(key("U4", "29"), Some("/NRF_IRQ".to_string())), (key("U4", "37"), None)].into();
    let other: Changes = [(key("U4", "30"), Some("/NRF_IRQ".to_string()))].into();
    assert!(reversal(&back, &h).unwrap().contains("/NRF_IRQ back to U4.29"));
    assert!(reversal(&other, &h).is_none(), "a pad it never held is a new move");
    h.failed.insert("/NRF_IRQ".into());
    assert!(reversal(&back, &h).is_none(), "aspiration: the current assignment was routed and failed");
    // User decision D4: the margin's 10 % term is capped at 5 crossings.
    let big = m(200, 50);
    assert!(not_recommended(&m(195, 50), &big).is_none(), "5 of 200 clears the capped margin");
    assert!(not_recommended(&m(196, 50), &big).unwrap().contains("at least 5 crossings"));
    assert!(frees_blocked(&optimise::Metrics { blocked: 0, ..m(26, 44) }, &optimise::Metrics { blocked: 1, ..m(26, 44) }));
}

#[test]
fn pass32_applied_swaps_stay_in_the_route_log_beyond_its_window() {
    use crate::tools::route_log::{append, read, swap_history, Event, MAX_EVENTS};
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("b.kicad_pcb");
    std::fs::write(&board, "(kicad_pcb)").unwrap();
    let left: BTreeMap<String, Vec<String>> = [("/X".to_string(), vec!["J1.1".to_string()])].into();
    append(&board, Event { kind: "pin_swap".into(), board_sha256: Some("s1".into()), before_sha256: Some("s0".into()), swaps: vec!["J1.2=/X".into()], left, ..Default::default() }).unwrap();
    for i in 0..MAX_EVENTS + 5 {
        append(&board, Event { kind: "tool".into(), tool: Some("route_path".into()), board_sha256: Some(format!("t{i}")), ..Default::default() }).unwrap();
    }
    let events = read(&board);
    assert_eq!(events.len(), MAX_EVENTS + 1, "the window plus the swap's history");
    assert_eq!((events[0].kind.as_str(), events[0].board_sha256.as_deref()), ("pin_swap_history", None), "no hash: never a place in the log");
    let h = swap_history(&events);
    assert_eq!(h.left["/X"], ["J1.1".to_string()].into());
    assert!(h.failed.is_empty());
    append(&board, Event { kind: "import".into(), nets: vec!["/Y".into()], open_nets: vec!["/X".into()], board_sha256: Some("u".into()), ..Default::default() }).unwrap();
    assert!(swap_history(&read(&board)).failed.contains("/X"), "an import after the swap left /X open");
}

/// The best swap logged as the reversal of an applied one (each of its nets
/// "left" the pad the swap gives it back).
fn log_as_reversal(board: &std::path::Path, best: &Value) -> Vec<String> {
    use crate::tools::route_log::{append, Event};
    let mut left: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for a in best["apply_args"]["assignments"].as_array().unwrap() {
        if let Some(net) = a["net"].as_str() {
            left.entry(net.to_string()).or_default().push(a["pad"].as_str().unwrap().to_string());
        }
    }
    let nets: Vec<String> = left.keys().cloned().collect();
    append(board, Event { kind: "pin_swap".into(), swaps: vec!["earlier".into()], left, ..Default::default() }).unwrap();
    nets
}

/// Through the served tools (user decision D4 / review M3):
/// - with the blocker copper, the best swap frees blocked airwires, so even
///   logged as a reversal it is advice at once;
/// - without it (crossings only), the logged reversal is marginal ("Tabu")
///   until an import leaves its nets open (aspiration).
/// Every suggestion states its stage.
#[tokio::test]
async fn pass32_a_suggestion_that_reverses_an_applied_swap_waits_for_a_failed_route() {
    use crate::tools::route_log::{append, Event};
    let h = handler().await;
    let (_dir, board) = project(vec![connector_group()]);
    let s = call(&h, 1, "suggest_pin_swaps", json!({"board": board})).await;
    assert!(s["stage"]["stage"].is_string() && s["stage"]["valid_for"].as_str().unwrap().contains(&s["plan_revision"].as_str().unwrap()[..12]), "{}", s["stage"]);
    let best = s["best"].clone();
    assert!(!best.is_null() && !best["frees"].as_array().unwrap().is_empty(), "{s}");
    log_as_reversal(&board, &best);
    let freeing = call(&h, 2, "suggest_pin_swaps", json!({"board": board})).await;
    assert_eq!(freeing["best"]["apply_args"], best["apply_args"], "a reversal that frees a blocked airwire is advice: {}", freeing["decision"]);
    // No blocker: the swap only cuts crossings.
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, board_text(["/C", "/B", "/A", "unconnected-(J1-P4-Pad4)"], "")).unwrap();
    std::fs::write(dir.path().join("t.kicad_sch"), schematic_text([Some("C"), Some("B"), Some("A"), None])).unwrap();
    std::fs::write(dir.path().join("t.intent.json"), serde_json::to_string_pretty(&intent_with(vec![connector_group()])).unwrap()).unwrap();
    let s = call(&h, 3, "suggest_pin_swaps", json!({"board": board})).await;
    let best = s["best"].clone();
    assert!(!best.is_null() && best["frees"].as_array().is_none_or(|f| f.is_empty()), "{s}");
    let nets = log_as_reversal(&board, &best);
    let tabu = call(&h, 4, "suggest_pin_swaps", json!({"board": board, "verbosity": "full"})).await;
    assert!(tabu["best"].is_null() || tabu["best"]["apply_args"] != best["apply_args"], "the reversal is not advice: {}", tabu["best"]);
    let listed = tabu["marginal"].as_array().unwrap().iter().find(|m| m["moves"] == best["moves"]).unwrap_or_else(|| panic!("{}", tabu["marginal"]));
    assert!(listed["not_recommended"].as_str().unwrap().contains("Tabu"), "{listed}");
    append(&board, Event { kind: "import".into(), open_nets: nets, ..Default::default() }).unwrap();
    let again = call(&h, 5, "suggest_pin_swaps", json!({"board": board})).await;
    assert_eq!(again["best"]["apply_args"], best["apply_args"], "aspiration: {}", again["decision"]);
}

/// Review L1: after an import whose copper `lock_routing` then locked, the
/// stage is `partly_routed`, not `pre_autoroute` (the lock state cannot tell
/// autorouted from hand-routed copper; the route log can).
#[tokio::test]
async fn pass32_review_l1_the_stage_after_an_import_is_partly_routed_even_when_locked() {
    use crate::tools::route_log::{append, sha256_hex, Event};
    let (_dir, board) = project(vec![connector_group()]);
    let text = std::fs::read_to_string(&board).unwrap().replace("(uuid \"d1\")", "(locked yes) (uuid \"d1\")").replace("(uuid \"d2\")", "(locked yes) (uuid \"d2\")");
    std::fs::write(&board, &text).unwrap();
    let h = handler().await;
    let before = call(&h, 1, "suggest_pin_swaps", json!({"board": board})).await;
    assert_ne!(before["stage"]["stage"], "partly_routed", "{}", before["stage"]);
    append(&board, Event { kind: "import".into(), nets: vec!["D".into()], board_sha256: Some(sha256_hex(&text)), ..Default::default() }).unwrap();
    let after = call(&h, 2, "suggest_pin_swaps", json!({"board": board})).await;
    assert_eq!(after["stage"]["stage"], "partly_routed", "{}", after["stage"]);
}

// ─── Review E-H1: ESD group resolution is bounded ───────────────────────────

/// One part U9 with `n` pads in a row; pad i carries net /S<i>.
fn row_board(n: usize) -> String {
    let pads: String = (1..=n).map(|i| format!("(pad \"{i}\" smd rect (at {} 0) (size 0.4 1) (layers \"F.Cu\") (net \"/S{i}\") (uuid \"p{i}\"))", i as f64 * 0.8)).collect();
    format!("(kicad_pcb (version 20260206) (generator \"pcbnew\") {LAYERS} (gr_rect (start -5 -5) (end 30 5) (layer \"Edge.Cuts\")) (footprint \"Row\" (layer \"F.Cu\") (at 0 0) (property \"Reference\" \"U9\") {pads}))")
}

/// k two-pad channels on U9: channel c = pads 2c+1, 2c+2.
fn esd_group(k: usize, reversible: bool) -> SwapGroup {
    SwapGroup {
        id: "esd".into(),
        kind: "esd_channels".into(),
        part: "U9".into(),
        channels: (0..k).map(|c| vec![(2 * c + 1).to_string(), (2 * c + 2).to_string()]).collect(),
        reversible,
        source: "review".into(),
        ..Default::default()
    }
}

/// Resolves a k-channel group on its own thread; fails after `secs`.
fn resolve_within(k: usize, secs: u64) -> (super::groups::Domain, std::time::Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let intent = intent_with(vec![esd_group(k, true)]);
        let model = model_of(&row_board(2 * k), &intent);
        let t = std::time::Instant::now();
        let p = prepare(&intent, &model, Path::new("."), None);
        let _ = tx.send((p.domains.into_iter().next().unwrap(), t.elapsed()));
    });
    rx.recv_timeout(std::time::Duration::from_secs(secs)).unwrap_or_else(|_| panic!("a {k}-channel ESD group did not resolve within {secs} s"))
}

/// Review E-H1 (`review_e_esd_group_resolution_grows_factorially`): every
/// order of every channel was listed up front (k!) and every flip visited
/// (2^k): 8 channels hung the server. Now each group up to the limit
/// resolves at once, with the configuration cap reached.
#[test]
fn esd_groups_up_to_the_limit_resolve_in_bounded_time() {
    for k in 4..=crate::tools::design_intent::MAX_ESD_CHANNELS {
        let (d, took) = resolve_within(k, 20);
        assert!(d.error.is_none(), "k={k}: {:?}", d.error);
        assert!(took < std::time::Duration::from_secs(5), "k={k} took {took:?}");
        assert_eq!(d.configs.len(), 256, "k={k}: the configuration cap");
        assert!(d.refused.iter().any(|r| r.get("search_stopped").is_some()), "k={k}: the stop is reported: {:?}", d.refused);
    }
}

/// Over the limit: `set_design_intent` refuses the group with a reason, and
/// a group already saved in an intent is disabled when it is resolved,
/// without searching.
#[tokio::test]
async fn an_esd_group_over_the_channel_limit_is_refused_and_a_saved_one_is_disabled() {
    let k = crate::tools::design_intent::MAX_ESD_CHANNELS + 1;
    let e = esd_group(k, true).validate().unwrap_err();
    assert!(e.contains("at most 8 channels") && e.contains("9 given"), "{e}");
    let (d, took) = resolve_within(k, 20);
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    assert!(d.error.as_deref().is_some_and(|m| m.contains("at most 8 channels")), "{:?}", d.error);
    assert!(d.configs.is_empty());
    // Through the tool: refused, nothing written.
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("b.kicad_pcb");
    std::fs::write(&board, row_board(2 * k)).unwrap();
    let h = handler().await;
    let r = raw(&h, 1, "set_design_intent", json!({"project": board, "swap_groups": [serde_json::to_value(esd_group(k, true)).unwrap()]})).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("at most 8"), "{r}");
    assert!(!dir.path().join("b.intent.json").exists());
    // A saved intent with such a group (an older file): the swap tool
    // answers at once, the group disabled with the reason.
    let mut saved = intent_with(vec![esd_group(k, true)]);
    saved.swap_groups[0].id = "big".into();
    std::fs::write(dir.path().join("b.intent.json"), serde_json::to_string(&saved).unwrap()).unwrap();
    let t = std::time::Instant::now();
    let r = tokio::time::timeout(std::time::Duration::from_secs(20), raw(&h, 2, "suggest_pin_swaps", json!({"board": board}))).await.expect("suggest_pin_swaps answers");
    assert!(t.elapsed() < std::time::Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(r.to_string().contains("at most 8"), "{r}");
}

/// The walk visits orders in the order the old up-front list had
/// (lexicographic, flips inner), so the alternatives kept are the same:
/// all 48 for 3 reversible channels, the first 256 for 5.
#[test]
fn esd_orders_are_walked_in_the_old_order() {
    fn old_configs(k: usize, reversible: bool) -> Vec<super::groups::Config> {
        let mut perms: Vec<Vec<usize>> = vec![Vec::new()];
        for _ in 0..k {
            let mut next = Vec::new();
            for p in &perms {
                for i in 0..k {
                    if !p.contains(&i) {
                        let mut q = p.clone();
                        q.push(i);
                        next.push(q);
                    }
                }
            }
            perms = next;
        }
        let nets: Vec<Vec<Option<String>>> = (0..k).map(|c| vec![Some(format!("/S{}", 2 * c + 1)), Some(format!("/S{}", 2 * c + 2))]).collect();
        let channels = esd_group(k, reversible).channels;
        let mut out: Vec<super::groups::Config> = Vec::new();
        for perm in perms {
            for mask in 0..(if reversible { 1usize << k } else { 1 }) {
                let mut c = super::groups::Config::new();
                for (slot, &source) in perm.iter().enumerate() {
                    let mut row = nets[source].clone();
                    if mask & (1 << source) != 0 {
                        row.reverse();
                    }
                    for (pad, net) in channels[slot].iter().zip(row) {
                        c.insert(pad.clone(), net);
                    }
                }
                if out.len() < 256 && !out.contains(&c) {
                    out.push(c);
                }
            }
        }
        out
    }
    for (k, reversible) in [(3, true), (3, false), (5, true), (5, false)] {
        let intent = intent_with(vec![esd_group(k, reversible)]);
        let model = model_of(&row_board(2 * k), &intent);
        let d = prepare(&intent, &model, Path::new("."), None).domains.into_iter().next().unwrap();
        assert_eq!(d.configs, old_configs(k, reversible), "k={k} reversible={reversible}");
    }
}

// ─── Review fixes 2c: overlapping groups, analog/EXTI/supply, ESD validity ──

/// U9 with pads 1..=n carrying the given nets (None: free).
fn named_row_board(nets: &[Option<&str>]) -> String {
    let pads: String = nets
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let net = n.map(str::to_string).unwrap_or_else(|| format!("unconnected-(U9-P{}-Pad{})", i + 1, i + 1));
            format!("(pad \"{}\" smd rect (at {} 0) (size 0.4 1) (layers \"F.Cu\") (net \"{net}\") (uuid \"p{}\"))", i + 1, (i + 1) as f64 * 0.8, i + 1)
        })
        .collect();
    format!("(kicad_pcb (version 20260206) (generator \"pcbnew\") {LAYERS} (gr_rect (start -5 -5) (end 30 5) (layer \"Edge.Cuts\")) (footprint \"Row\" (layer \"F.Cu\") (at 0 0) (property \"Reference\" \"U9\") {pads}))")
}

/// An MCU XML: (position, port pin, extra signals), plus optional power pins.
fn mcu_xml(pins: &[(&str, &str, &[&str])], power: &[(&str, &str)]) -> String {
    let mut out = String::from("<Mcu RefName=\"T\">");
    for (pos, name, signals) in pins {
        out.push_str(&format!("<Pin Name=\"{name}\" Position=\"{pos}\" Type=\"I/O\">"));
        for s in signals.iter().chain(std::iter::once(&"GPIO")) {
            out.push_str(&format!("<Signal Name=\"{s}\"/>"));
        }
        out.push_str("</Pin>");
    }
    for (pos, name) in power {
        out.push_str(&format!("<Pin Name=\"{name}\" Position=\"{pos}\" Type=\"Power\"/>"));
    }
    out.push_str("</Mcu>");
    out
}

fn gpio_group(pads: &[&str]) -> SwapGroup {
    SwapGroup {
        id: "gpio".into(),
        kind: "gpio".into(),
        part: "U9".into(),
        pads: pads.iter().map(|p| p.to_string()).collect(),
        pin_data: Some(PinDataFiles { mcu: "mcu.xml".into(), gpio: None, datasheet: None }),
        source: "test".into(),
        ..Default::default()
    }
}

fn assign(pairs: &[(&str, Option<&str>)], group: &str) -> Value {
    json!({"assignments": pairs.iter().map(|(pad, net)| json!({"pad": format!("U9.{pad}"), "net": net, "group": group})).collect::<Vec<_>>()})
}

/// Review E-M1 (the stm32_nrf_module shape: stm_gpio and stm_uart share
/// pads): a net the uart group binds to USART1_TX moves in the gpio group
/// only to pads that carry USART1_TX and that the uart group lists; the
/// gpio group's other nets still move freely, and the limit names the net.
#[test]
fn a_gpio_group_keeps_a_peripheral_net_on_pins_with_its_function() {
    let dir = tempfile::tempdir().unwrap();
    // 1 PA9 (USART1_TX), 2 PC13, 3 PB6 (USART1_TX), 4 PB7, 5 PA2 (USART1_TX, not listed by uart).
    std::fs::write(
        dir.path().join("mcu.xml"),
        mcu_xml(&[("1", "PA9", &["USART1_TX"]), ("2", "PC13", &[]), ("3", "PB6", &["USART1_TX"]), ("4", "PB7", &[]), ("5", "PA2", &["USART1_TX"])], &[]),
    )
    .unwrap();
    let text = named_row_board(&[Some("/TX"), Some("/LED"), None, Some("/BTN"), None]);
    let uart = SwapGroup {
        id: "uart".into(),
        kind: "peripheral".into(),
        part: "U9".into(),
        signals: [("/TX".to_string(), "USART1_TX".to_string())].into(),
        pin_data: Some(PinDataFiles { mcu: "mcu.xml".into(), gpio: None, datasheet: None }),
        pads: vec!["1".into(), "3".into()],
        source: "test".into(),
        ..Default::default()
    };
    // The gpio group has no pin data of its own: the uart group's is used.
    let mut gpio = gpio_group(&["1", "2", "3", "4", "5"]);
    gpio.pin_data = None;
    let intent = intent_with(vec![uart, gpio]);
    let model = model_of(&text, &intent);
    let p = prepare(&intent, &model, dir.path(), None);
    let g = p.domains.iter().find(|d| d.group.id == "gpio").unwrap();
    assert!(g.error.is_none(), "{:?}", g.error);
    assert_eq!(g.allowed.get("/TX").map(|s| s.iter().cloned().collect::<Vec<_>>()), Some(vec!["1".to_string(), "3".to_string()]));
    assert_eq!(g.limits["bound_by_other_groups"]["nets"]["/TX"]["signal"], "USART1_TX", "{}", g.limits);
    assert!(g.refused.iter().any(|r| r["bound_by"] == "uart" && r["reason"].as_str().unwrap().contains("U9.3")), "{:?}", g.refused);
    // Off its function: refused, naming the group and the signal.
    let why = validate(&assign(&[("1", Some("/LED")), ("2", Some("/TX"))], "gpio"), &p.domains).unwrap_err();
    assert!(why.contains("USART1_TX") && why.contains("uart"), "{why}");
    // A pin with USART1_TX that the uart group does not list: refused too.
    assert!(validate(&assign(&[("1", None), ("5", Some("/TX"))], "gpio"), &p.domains).is_err());
    // Onto the other USART1_TX pin the uart group lists: allowed.
    validate(&assign(&[("1", None), ("3", Some("/TX"))], "gpio"), &p.domains).unwrap();
    // Plain GPIO nets still move anywhere in the group.
    validate(&assign(&[("2", Some("/BTN")), ("4", Some("/LED"))], "gpio"), &p.domains).unwrap();
    // A group that names no peripheral net says it checked.
    let lone = intent_with(vec![gpio_group(&["2", "4"])]);
    let lone_p = prepare(&lone, &model_of(&text, &lone), dir.path(), None);
    assert!(lone_p.domains[0].limits["bound_by_other_groups"].as_str().unwrap().starts_with("checked"));
}

/// Review E-M1: the real module intent's overlap. Only runs when the
/// module's ST pin data is on this machine (it reads the docs copies the
/// intent names, as the board's own tools do); prints the skip otherwise.
#[test]
fn the_module_intents_overlapping_uart_and_gpio_groups_agree() {
    let docs = std::path::Path::new("/home/ubuntu/Projects/kicad/docs");
    let mcu = docs.join("raw/st-open-pin-data-stm32f072c8tx.xml");
    if !mcu.exists() {
        eprintln!("SKIPPED: {} is not on this machine", mcu.display());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(&mcu, dir.path().join("mcu.xml")).unwrap();
    // The module's groups (stm32_nrf_module.intent.json), without the
    // datasheet (5 V tolerance is not the subject here).
    let files = PinDataFiles { mcu: "mcu.xml".into(), gpio: None, datasheet: None };
    let gpio = SwapGroup { pads: ["2", "20", "10", "11", "12", "13", "14", "15", "16", "17", "18", "19", "21", "22", "26", "27", "28", "29", "30", "31", "38", "39", "40", "41", "45", "46"].iter().map(|s| s.to_string()).collect(), pin_data: Some(files.clone()), signal_level_v: Some(3.3), ..gpio_group(&[]) };
    let uart = SwapGroup {
        id: "stm_uart".into(),
        kind: "peripheral".into(),
        part: "U9".into(),
        pads: ["42", "43", "30", "31", "12", "13", "21", "22", "10", "11", "38"].iter().map(|s| s.to_string()).collect(),
        signals: [("/NRF_RX".to_string(), "USART1_TX".to_string()), ("/NRF_TX".to_string(), "USART1_RX".to_string())].into(),
        instances: vec!["USART1".into(), "USART2".into(), "USART3".into(), "USART4".into()],
        pin_data: Some(files),
        source: "test".into(),
        ..Default::default()
    };
    // 48 pads; the uart nets on PA9 (30) and PA10 (31) as on the module
    // after a remap, two plain GPIO nets elsewhere.
    let mut nets: Vec<Option<&str>> = vec![None; 48];
    nets[29] = Some("/NRF_RX");
    nets[30] = Some("/NRF_TX");
    nets[1] = Some("/STATUS_LED");
    nets[19] = Some("/NRF_IRQ");
    let intent = intent_with(vec![gpio, uart]);
    let model = model_of(&named_row_board(&nets), &intent);
    let p = prepare(&intent, &model, dir.path(), None);
    let g = p.domains.iter().find(|d| d.group.id == "gpio").unwrap();
    let u = p.domains.iter().find(|d| d.group.id == "stm_uart").unwrap();
    assert!(g.error.is_none() && u.error.is_none(), "{:?} {:?}", g.error, u.error);
    // The reviewer's case: /NRF_RX (USART1_TX on PA9) to PC13 (pad 2).
    let why = validate(&assign(&[("30", Some("/STATUS_LED")), ("2", Some("/NRF_RX"))], "gpio"), &p.domains).unwrap_err();
    assert!(why.contains("USART1_TX"), "{why}");
    // Every pad the gpio group still lets /NRF_RX take carries USART1_TX
    // and is listed by stm_uart.
    let st = g.st.as_ref().unwrap();
    for pad in &g.allowed["/NRF_RX"] {
        assert!(st.by_position(pad).unwrap().has_signal("USART1_TX") && u.group.pads.contains(pad), "pad {pad}");
    }
    // The F072 has VDDIO2: the supply domain is said to be not checked.
    assert!(g.limits["supply_domain"].as_str().unwrap().starts_with("NOT checked") && g.limits["supply_domain"].as_str().unwrap().contains("VDDIO2"), "{}", g.limits);
    // Proposals never break the uart's function either.
    let mut model = model;
    let rules = crate::tools::routability::NetRules::from_project(None);
    let tried = BTreeSet::new();
    let history = Default::default();
    let placeholder = |k: &PadKey| format!("unconnected-({}-Pad{})", k.0, k.1);
    let s = suggest(&mut model, &rules, p.domains.clone(), &SuggestOptions { tried: &tried, allow_rip_up: true, budget: 12, only: None, placeholder: &placeholder, history: &history }).unwrap();
    for v in &s.ranked {
        let args = json!({"assignments": v.candidate.changes.iter().map(|(k, n)| json!({"pad": format!("{}.{}", k.0, k.1), "net": n, "group": v.candidate.group_of[k]})).collect::<Vec<_>>()});
        validate(&args, &p.domains).unwrap_or_else(|e| panic!("a proposal the validator refuses: {e}"));
    }
}

/// Review E-M2: an analog net keeps its ADC function; a digital net on an
/// ADC pin does not have to; the limits say what was checked.
#[test]
fn an_analog_net_keeps_an_adc_pin_and_the_limits_say_what_was_checked() {
    let dir = tempfile::tempdir().unwrap();
    // 1 PA0 (ADC_IN0), 2 PA1 (ADC_IN1), 3 PB8, 4 PB9.
    std::fs::write(dir.path().join("mcu.xml"), mcu_xml(&[("1", "PA0", &["ADC_IN0"]), ("2", "PA1", &["ADC_IN1"]), ("3", "PB8", &[]), ("4", "PB9", &[])], &[])).unwrap();
    let text = named_row_board(&[Some("/LEVEL_ADC"), Some("/LED"), None, None]);
    let intent = intent_with(vec![gpio_group(&["1", "2", "3", "4"])]);
    let p = prepare(&intent, &model_of(&text, &intent), dir.path(), None);
    let d = &p.domains[0];
    assert!(d.error.is_none(), "{:?}", d.error);
    let why = validate(&assign(&[("1", None), ("3", Some("/LEVEL_ADC"))], "gpio"), &p.domains).unwrap_err();
    assert!(why.contains("ADC input") && why.contains("PB8"), "{why}");
    // Onto the other ADC pin: allowed (swapped with the LED).
    validate(&assign(&[("1", Some("/LED")), ("2", Some("/LEVEL_ADC"))], "gpio"), &p.domains).unwrap();
    // The LED on PA1 (an ADC pin) may go to a pin without ADC.
    validate(&assign(&[("2", None), ("4", Some("/LED"))], "gpio"), &p.domains).unwrap();
    for key in ["analog", "exti", "supply_domain"] {
        assert!(d.limits[key].is_string(), "limits.{key} missing: {}", d.limits);
    }
    assert!(d.limits["analog"].as_str().unwrap().starts_with("checked for nets named as analog"));
    assert!(d.limits["exti"].as_str().unwrap().starts_with("checked"));
    // Review fixes 3 (E-M2): ST's pin data gives no supply domain, so it
    // never reads as checked.
    assert!(d.limits["supply_domain"].as_str().unwrap().starts_with("NOT checked: ST's open pin data gives no pin's supply domain"), "{}", d.limits);
    // Without pin data nothing of this is known, and the limits say so.
    let mut bare = gpio_group(&["1", "2", "3", "4"]);
    bare.pin_data = None;
    let intent = intent_with(vec![bare]);
    let p = prepare(&intent, &model_of(&text, &intent), dir.path(), None);
    for key in ["analog", "exti", "supply_domain"] {
        assert!(p.domains[0].limits[key].as_str().unwrap().starts_with("NOT checked"), "{key}: {}", p.domains[0].limits);
    }
    // A part with VDDIO2.
    std::fs::write(dir.path().join("mcu.xml"), mcu_xml(&[("1", "PA0", &["ADC_IN0"]), ("2", "PA1", &[]), ("3", "PB8", &[]), ("4", "PB9", &[])], &[("36", "VDDIO2")])).unwrap();
    let intent = intent_with(vec![gpio_group(&["1", "2", "3", "4"])]);
    let p = prepare(&intent, &model_of(&text, &intent), dir.path(), None);
    let s = p.domains[0].limits["supply_domain"].as_str().unwrap().to_string();
    assert!(s.starts_with("NOT checked") && s.contains("VDDIO2 on pin 36"), "{s}");
    // A part with VBAT and PC13 in the group: the backup-domain pad is named.
    std::fs::write(dir.path().join("mcu.xml"), mcu_xml(&[("1", "PA0", &["ADC_IN0"]), ("2", "PC13", &[]), ("3", "PB8", &[]), ("4", "PB9", &[])], &[("6", "VBAT")])).unwrap();
    let intent = intent_with(vec![gpio_group(&["1", "2", "3", "4"])]);
    let p = prepare(&intent, &model_of(&text, &intent), dir.path(), None);
    let s = p.domains[0].limits["supply_domain"].as_str().unwrap().to_string();
    assert!(s.starts_with("NOT checked") && s.contains("PC13 (pad 2)") && s.contains("backup (VBAT) domain"), "{s}");
}

/// Review E-M2: two interrupt nets never newly share an STM32 EXTI line,
/// also with an interrupt net outside the group.
#[test]
fn two_interrupt_nets_never_newly_share_an_exti_line() {
    let dir = tempfile::tempdir().unwrap();
    // 1 PA3, 2 PB3, 3 PA4, 4 PB5, 5 PC5 (outside the group).
    std::fs::write(dir.path().join("mcu.xml"), mcu_xml(&[("1", "PA3", &[]), ("2", "PB3", &[]), ("3", "PA4", &[]), ("4", "PB5", &[]), ("5", "PC5", &[])], &[])).unwrap();
    let text = named_row_board(&[Some("/IMU_INT1"), None, Some("/NRF_IRQ"), Some("/LED"), Some("/ALERT")]);
    let intent = intent_with(vec![gpio_group(&["1", "2", "3", "4"])]);
    let p = prepare(&intent, &model_of(&text, &intent), dir.path(), None);
    assert!(p.domains[0].error.is_none(), "{:?}", p.domains[0].error);
    // /NRF_IRQ from PA4 to PB3: shares EXTI3 with /IMU_INT1 on PA3.
    let why = validate(&assign(&[("3", None), ("2", Some("/NRF_IRQ"))], "gpio"), &p.domains).unwrap_err();
    assert!(why.contains("EXTI line 3") && why.contains("/IMU_INT1") && why.contains("/NRF_IRQ"), "{why}");
    // To PB5: shares EXTI5 with /ALERT on PC5, a pad outside the group.
    let why = validate(&assign(&[("3", Some("/LED")), ("4", Some("/NRF_IRQ"))], "gpio"), &p.domains).unwrap_err();
    assert!(why.contains("EXTI line 5") && why.contains("/ALERT"), "{why}");
    // A plain net may share a line with an interrupt net.
    validate(&assign(&[("4", None), ("2", Some("/LED"))], "gpio"), &p.domains).unwrap();
    // Names: interrupts and not.
    for n in ["/NRF_IRQ", "/IMU_INT1", "INT", "/nINT", "/ACC_DRDY", "/WAKEUP", "/EXTI4", "/TEMP_ALERT"] {
        assert!(super::groups::interrupt_net(n), "{n}");
    }
    for n in ["/INTERNAL", "/LED", "/PRINT", "/MINT", "/SDA"] {
        assert!(!super::groups::interrupt_net(n), "{n}");
    }
    assert_eq!(super::groups::exti_line("PC13"), Some(13));
    assert_eq!(super::groups::exti_line("P0.13"), None);
    assert_eq!(super::groups::exti_line("PA"), None);
}

/// Round-1 review Low 3: a legal ESD swap outside the sample of 256 kept
/// alternatives is accepted (8 reversible channels: the sample holds only
/// flips of the listed order, so trading channels 1 and 2 was refused with
/// "this is not one of the 256 configurations"). Illegal ones are refused
/// with a true reason.
#[test]
fn a_legal_esd_swap_outside_the_sample_is_accepted() {
    let k = 8;
    let intent = intent_with(vec![esd_group(k, true)]);
    let model = model_of(&row_board(2 * k), &intent);
    let p = prepare(&intent, &model, Path::new("."), None);
    let d = &p.domains[0];
    let moved = |c: &super::groups::Config| c.get("1") != Some(&Some("/S1".to_string())) && c.get("1") != Some(&Some("/S2".to_string()));
    assert!(!d.configs.iter().any(moved), "the sample never moves channel 1 (the reason for this test)");
    let swap = json!({"assignments": [
        {"pad": "U9.1", "net": "/S3", "group": "esd"}, {"pad": "U9.2", "net": "/S4", "group": "esd"},
        {"pad": "U9.3", "net": "/S1", "group": "esd"}, {"pad": "U9.4", "net": "/S2", "group": "esd"}]});
    validate(&swap, &p.domains).unwrap();
    // Traded and one of them reversed: allowed (reversible).
    let swap = json!({"assignments": [
        {"pad": "U9.1", "net": "/S4", "group": "esd"}, {"pad": "U9.2", "net": "/S3", "group": "esd"},
        {"pad": "U9.3", "net": "/S1", "group": "esd"}, {"pad": "U9.4", "net": "/S2", "group": "esd"}]});
    validate(&swap, &p.domains).unwrap();
    // Half a channel moved: refused, saying why.
    let bad = json!({"assignments": [{"pad": "U9.1", "net": "/S3", "group": "esd"}, {"pad": "U9.3", "net": "/S1", "group": "esd"}]});
    let why = validate(&bad, &p.domains).unwrap_err();
    assert!(why.contains("does not carry any current channel's nets") && !why.contains("256"), "{why}");
    // Not reversible: a reversed channel is refused.
    let intent = intent_with(vec![esd_group(3, false)]);
    let p = prepare(&intent, &model_of(&row_board(6), &intent), Path::new("."), None);
    let flip = json!({"assignments": [{"pad": "U9.1", "net": "/S2", "group": "esd"}, {"pad": "U9.2", "net": "/S1", "group": "esd"}]});
    assert!(validate(&flip, &p.domains).unwrap_err().contains("not reversible"));
}

/// Round-1 review Low 3: the direct check agrees with the full walk (no
/// cap) on every channel order and flip, differential pairs included.
#[test]
fn the_direct_esd_check_agrees_with_the_full_walk() {
    // Channel 0 = /S1,/S2 -> /X_P,/S2; channel 1 = /X_N,/S4: a name pair.
    for (k, reversible, pair) in [(3, true, false), (4, true, true), (4, false, true), (5, false, true), (4, true, false)] {
        let mut text = row_board(2 * k);
        if pair {
            text = text.replace("(net \"/S1\")", "(net \"/X_P\")").replace("(net \"/S3\")", "(net \"/X_N\")");
        }
        let intent = intent_with(vec![esd_group(k, reversible)]);
        let model = model_of(&text, &intent);
        let p = prepare(&intent, &model, Path::new("."), None);
        let d = &p.domains[0];
        assert_eq!(d.linked_channels.is_empty(), !pair, "k={k}");
        let channels = &d.group.channels;
        let rows: Vec<Vec<Option<String>>> = channels.iter().map(|ch| ch.iter().map(|p| d.current[p].clone()).collect()).collect();
        let mut perm: Vec<usize> = (0..k).collect();
        let mut seen = 0;
        loop {
            for mask in 0..(1usize << k) {
                let mut c = super::groups::Config::new();
                for (slot, &src) in perm.iter().enumerate() {
                    let mut row = rows[src].clone();
                    if mask & (1 << src) != 0 {
                        row.reverse();
                    }
                    for (pad, net) in channels[slot].iter().zip(row) {
                        c.insert(pad.clone(), net);
                    }
                }
                let slot_of = |x: usize| perm.iter().position(|&s| s == x).unwrap();
                let flipped = |x: usize| mask & (1 << x) != 0;
                let legal = (reversible || mask == 0)
                    && d.linked_channels.iter().all(|&(i, j)| flipped(i) == flipped(j) && (slot_of(i) != i) == (slot_of(j) != j) && !(k >= 4 && slot_of(i).abs_diff(slot_of(j)) != 1));
                assert_eq!(d.check_config(&c).is_ok(), legal, "k={k} reversible={reversible} perm={perm:?} mask={mask:b}: {:?}", d.check_config(&c));
                seen += 1;
            }
            let Some(i) = perm.windows(2).rposition(|w| w[0] < w[1]) else { break };
            let j = perm.iter().rposition(|&x| x > perm[i]).unwrap();
            perm.swap(i, j);
            perm[i + 1..].reverse();
        }
        assert!(seen > 0);
    }
}

/// Review E-L1: a schematic write refused after the checkpoint (Eeschema's
/// lock, the usual case with the project open) leaves no checkpoint.
#[tokio::test]
async fn a_refused_schematic_write_leaves_no_checkpoint() {
    let (dir, board) = project(vec![connector_group()]);
    let sch = dir.path().join("t.kicad_sch");
    let before_sch = std::fs::read_to_string(&sch).unwrap();
    let h = handler().await;
    let s = call(&h, 1, "suggest_pin_swaps", json!({"board": board})).await;
    let args = s["best"]["apply_args"].clone();
    assert!(args.is_object(), "{s}");
    std::fs::write(dir.path().join("~t.kicad_sch.lck"), "{}").unwrap();
    let r = raw(&h, 2, "apply_pin_swaps", args).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("the schematic could not be written"), "{r}");
    assert_eq!(std::fs::read_to_string(&sch).unwrap(), before_sch);
    let left = std::fs::read_dir(dir.path().join(".konnect/checkpoints/t")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "a refused schematic write leaves no checkpoint");
}
