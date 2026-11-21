//! The Tier 2 tools chained on one real board (Pass 26, Tier 2 review H1).
//!
//! Every Tier 2 pass was reviewed on its own and the tools still did not
//! compose: after a normal fan-out that left `no_site` pads, the pre-check
//! said `fine` while the export handed the whole of GND and +3V3 to
//! Freerouting. This test runs the review's scenario B on `stm32_demo` —
//! ripped board → `fanout_to_plane` (leaving `no_site` pads) →
//! `check_routability` → `export_specctra_dsn` (`lower_grouped`) → the
//! `per_net` plane judge — and asserts that every step sees the same plane
//! nets, the same open plane pads and a consistent demand set.
//!
//! Fixture: `tests/fixtures/stm32_demo_ripped.README.md`.

use crate::tools::fanout::{board_with_plan, plan_with_judge, LowInductance};
use crate::tools::plane_status::{PlaneNets, PlaneStatus};
use crate::tools::routability::{analyse, mst_airwires, BoardModel, Group, NetRules, Options, DEFAULT_LAYOUT_EFFICIENCY};
use serde_json::Value;
use std::collections::BTreeSet;

const BOARD: &str = include_str!("../../tests/fixtures/stm32_demo_ripped.kicad_pcb");
const DSN: &str = include_str!("../../tests/fixtures/stm32_demo_ripped.dsn");
const PRO: &str = include_str!("../../tests/fixtures/stm32_demo_ripped.kicad_pro");
const INTENT: &str = include_str!("../../tests/fixtures/stm32_demo_ripped.intent.json");
const DRU: &str = include_str!("../../tests/fixtures/stm32_demo_ripped.kicad_dru");

fn set<'a>(items: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    items.into_iter().map(str::to_string).collect()
}

/// `(REF.PAD, net)` of JSON pad rows.
fn pad_set(rows: &[Value]) -> BTreeSet<(String, String)> {
    rows.iter().map(|r| (r["pad"].as_str().unwrap().to_string(), r["net"].as_str().unwrap().to_string())).collect()
}

#[test]
fn ripped_board_fanout_precheck_and_export_agree_on_planes_open_pads_and_demand() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stm32_demo_ripped.kicad_pcb");
    std::fs::write(&path, BOARD).unwrap();
    std::fs::write(path.with_extension("kicad_pro"), PRO).unwrap();
    std::fs::write(path.with_extension("kicad_dru"), DRU).unwrap();
    std::fs::write(dir.path().join("stm32_demo_ripped.intent.json"), INTENT).unwrap();
    let (intent, file) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    assert!(file.is_some(), "the board's intent is read");
    let planes = set(["+3V3", "GND"]);

    // 0. The ripped board: GND and +3V3 are plane nets left to their
    //    planes, and every one of their SMD pads is open.
    let ripped = konnect_sexp::parse_sexp(BOARD).unwrap();
    let s0 = PlaneStatus::read(&ripped, &intent);
    assert_eq!(s0.nets.nets.keys().cloned().collect::<BTreeSet<_>>(), planes);
    assert_eq!(s0.nets.left_to_planes().into_iter().collect::<BTreeSet<_>>(), planes);
    assert!(s0.unconnected_left_to_planes().len() >= 40, "{}", s0.unconnected_left_to_planes().len());

    // 1. fanout_to_plane, as its handler plans it (default nets from the
    //    shared rule, net-class sizes, the intent's limits).
    let nets = PlaneNets::read(&ripped, &intent).fanout_nets();
    assert_eq!(nets.iter().cloned().collect::<BTreeSet<_>>(), planes, "the fan-out's nets are the plane nets");
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let settings = LowInductance::default();
    let (plan, before) = plan_with_judge(&ripped, &nets, &classes, false, &settings, &intent);
    let no_site: BTreeSet<(String, String)> = plan.pads.iter().filter(|d| d.action == "no_site").map(|d| (d.pad.clone(), d.net.clone())).collect();
    assert!(!no_site.is_empty(), "scenario B leaves no_site pads");
    let fanned_text = board_with_plan(BOARD, &plan);
    let fanned = konnect_sexp::parse_sexp(&fanned_text).unwrap();
    let s1 = PlaneStatus::read(&fanned, &intent);
    let open: BTreeSet<(String, String)> = s1.unconnected_left_to_planes().iter().map(|p| (p.pad.clone(), p.net.clone())).collect();
    assert!(!open.is_empty() && open.is_subset(&no_site), "open {open:?} ⊆ no_site {no_site:?}");
    assert_eq!(s1.nets.left_to_planes().into_iter().collect::<BTreeSet<_>>(), planes, "fanning out does not change the plane set");
    // The tool's own response leads with the same pads (H2).
    let echo = crate::tools::pcb_routing::FanoutRequestEcho {
        dry_run: true,
        drc_gate: true,
        lock: true,
        legacy: false,
        board_source: "saved_file",
        settings: &settings,
        intent: &intent,
        intent_file: None,
        verbose: false,
    };
    let response = crate::tools::pcb_routing::fanout_response((plan.clone(), before, 0, None, Some(fanned_text.clone())), &echo);
    assert_eq!(response["unconnected_pads"].as_u64(), Some(open.len() as u64), "{}", response["pads"]);
    let reported: Vec<Value> = response["pads"].as_array().unwrap().iter().filter(|p| p["state"] == "unconnected").cloned().collect();
    assert_eq!(pad_set(&reported), open);
    let next = response["next_step"].as_str().unwrap();
    assert!(next.contains("export_specctra_dsn leaves") && next.contains("will not connect these pads"), "{next}");
    assert!(response.get("fanouts").is_none() && response["self_check"].get("pads").is_none(), "compact by default (M4)");

    // 2. check_routability on the fanned-out board: the same plane nets are
    //    not demand, the same pads are reported open, and the verdict is not
    //    `fine` (it was `fine … autoroute` in the review).
    // The one rule resolver (M3): class widths with the .kicad_dru minimums.
    let rules = NetRules::for_board(&path).unwrap();
    assert_eq!(rules.rule("VBUS").0, 0.15);
    let model = BoardModel::read_with_intent(&fanned, &intent);
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: false };
    let airwires = mst_airwires(&model);
    let pre = analyse(&model, &rules, &airwires, None, &options).unwrap();
    let pre_planes: BTreeSet<String> = pre["airwires"]["plane_nets"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(pre_planes, planes);
    assert!(pre["airwires"]["plane_nets_in_job"].as_object().unwrap().is_empty());
    assert_eq!(pre["planes"]["unconnected_pads"].as_u64(), Some(open.len() as u64));
    let action = pre["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "fan_out_plane_pads").expect("fan-out action");
    assert_eq!(pad_set(action["pads"].as_array().unwrap()), open);
    assert_eq!(pre["verdict"], "tight", "{}", pre["recommendation"]);
    let advice = pre["recommendation"].as_str().unwrap();
    assert!(advice.starts_with(&format!("First connect the {} plane pad(s)", open.len())) && advice.contains("Routing itself is near no limit"), "{advice}");
    let demand: BTreeSet<String> = pre["airwires"]["demand_net_names"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    assert!(demand.is_disjoint(&planes), "plane nets are never demand: {demand:?}");

    // 3. export_specctra_dsn of the Default class (the review's call): the
    //    plane nets leave the job whatever their pads' state, and the export
    //    names the same open pads.
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, &fanned_text, DSN, Some(&group)).unwrap();
    assert_eq!(export.left_to_planes.iter().cloned().collect::<BTreeSet<_>>(), planes, "review B: left_to_planes was []");
    assert!(export.kept_for_partial_planes.is_empty() && export.kept_for_mixed_planes.is_empty());
    let job: BTreeSet<String> = export.group.as_ref().unwrap().nets.iter().cloned().collect();
    assert!(job.is_disjoint(&planes), "GND and +3V3 are not in the Freerouting job: {job:?}");
    let manifest: Value = serde_json::from_str(&export.bundle.manifest).unwrap();
    assert!(manifest["nets"].as_array().unwrap().iter().all(|n| !planes.contains(n["name"].as_str().unwrap())));
    let exported_open: BTreeSet<(String, String)> = export.plane_pads_unconnected.iter().map(|p| (p.pad.clone(), p.net.clone())).collect();
    assert_eq!(exported_open, open);
    // The pre-check of the same group: its demand is routed by the job.
    let g = Group::resolve(vec![], vec!["Default".into()], &model, &rules).unwrap();
    let pre_group = analyse(&model, &rules, &airwires, Some(&g), &options).unwrap();
    let group_demand: BTreeSet<String> = pre_group["airwires"]["demand_net_names"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    assert!(group_demand.is_subset(&job), "pre-check demand {group_demand:?} ⊆ export job {job:?}");

    // 4. apply_specctra_ses per_net: plane-net copper that daisy-chains an
    //    open pad to a connected one is not accepted as a plane connection.
    let (pad, net) = open.iter().next().unwrap().clone();
    let pads = crate::tools::fanout::copper_pads(&fanned);
    let from = pads.iter().find(|p| format!("{}.{}", p.reference, p.number) == pad && p.net.as_deref() == Some(net.as_str())).unwrap();
    let connected = s1.pads.iter().filter(|p| p.net == net && p.state == "connected").map(|p| p.pad.clone()).collect::<BTreeSet<_>>();
    let to = pads
        .iter()
        .filter(|p| p.reference != from.reference && p.smd && p.layer == from.layer && connected.contains(&format!("{}.{}", p.reference, p.number)))
        .min_by(|a, b| {
            let d = |p: &crate::tools::fanout::CopperPad| (p.center.0 - from.center.0).hypot(p.center.1 - from.center.1);
            d(a).total_cmp(&d(b))
        })
        .expect("a connected pad of the same net on the same side");
    let track = format!(
        "\t(segment\n\t\t(start {} {})\n\t\t(end {} {})\n\t\t(width 0.2)\n\t\t(layer \"{}\")\n\t\t(net \"{net}\")\n\t\t(uuid \"00000000-0000-0000-0000-00000000c0de\")\n\t)\n",
        from.center.0, from.center.1, to.center.0, to.center.1, from.layer
    );
    let at = fanned_text.rfind("\n)").unwrap() + 1;
    let chained = konnect_sexp::parse_sexp(&format!("{}{track}{}", &fanned_text[..at], &fanned_text[at..])).unwrap();
    let before_states = crate::tools::design_intent::plane_verdicts(&fanned, &intent)
        .into_iter()
        .map(|v| (v.pad.clone(), v.status))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_ne!(before_states.get(&pad).map(String::as_str), Some("fail"), "premise: open, not failing");
    let judged = crate::tools::pcb_routing::plane_judgement_for_tests(&fanned, &chained, &intent, &set([net.as_str()]), &BTreeSet::new());
    let fails = &judged.fails;
    assert!(fails.get(&net).is_some_and(|p| p.iter().any(|x| x.starts_with(&format!("{pad} ")))), "{pad} daisy-chained to {}.{}: {fails:?}", to.reference, to.number);
}

/// The review's scenario B end to end, offline, for Freerouting (Pass 26
/// report). `PASS26_SCENARIO_DIR=<empty dir> cargo test -p konnect-core --lib
/// scenario_b -- --ignored --nocapture` writes the fanned-out board (with
/// its project, rules and intent), `precheck.json` (KiCad's DRC airwires,
/// zones refilled), `fanout.json` (the tool's response), `export.json` and
/// `default.dsn` (the grouped job of the Default class) into that directory;
/// route the DSN with Freerouting. `PASS26_BOARD` / `PASS26_DSN` name another
/// ripped board copy (its .kicad_pro, .kicad_dru and intent beside it) and
/// KiCad's DSN of it instead of the fixture.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn scenario_b() {
    let Ok(dir) = std::env::var("PASS26_SCENARIO_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    let (board_text, dsn_text, stem, source) = match (std::env::var("PASS26_BOARD"), std::env::var("PASS26_DSN")) {
        (Ok(b), Ok(d)) => {
            let b = std::path::PathBuf::from(b);
            (std::fs::read_to_string(&b).unwrap(), std::fs::read_to_string(d).unwrap(), "board_fanout".to_string(), Some(b))
        }
        _ => (BOARD.to_string(), DSN.to_string(), "stm32_demo_fanout".to_string(), None),
    };
    let path = dir.join(format!("{stem}.kicad_pcb"));
    let side = |ext: &str, fallback: &str| match &source {
        Some(b) => std::fs::read_to_string(b.with_extension(ext)).unwrap_or_default(),
        None => fallback.to_string(),
    };
    std::fs::write(path.with_extension("kicad_pro"), side("kicad_pro", PRO)).unwrap();
    std::fs::write(path.with_extension("kicad_dru"), side("kicad_dru", DRU)).unwrap();
    let intent_text = match &source {
        Some(b) => std::fs::read_to_string(b.with_file_name(format!("{}.intent.json", b.file_stem().unwrap().to_string_lossy()))).unwrap_or_else(|_| "{\"schema\": 1}".into()),
        None => INTENT.to_string(),
    };
    std::fs::write(dir.join(format!("{stem}.intent.json")), intent_text).unwrap();
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let ripped = konnect_sexp::parse_sexp(&board_text).unwrap();
    let nets = PlaneNets::read(&ripped, &intent).fanout_nets();
    std::fs::write(&path, &board_text).unwrap();
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let settings = LowInductance::default();
    let (plan, before) = plan_with_judge(&ripped, &nets, &classes, false, &settings, &intent);
    let fanned_text = board_with_plan(&board_text, &plan);
    std::fs::write(&path, &fanned_text).unwrap();
    let fanned = konnect_sexp::parse_sexp(&fanned_text).unwrap();
    let echo = |verbose| crate::tools::pcb_routing::FanoutRequestEcho {
        dry_run: true, drc_gate: true, lock: true, legacy: false, board_source: "saved_file", settings: &settings, intent: &intent, intent_file: None, verbose,
    };
    let response = crate::tools::pcb_routing::fanout_response((plan.clone(), before.clone(), 0, None, Some(fanned_text.clone())), &echo(false));
    let full = crate::tools::pcb_routing::fanout_response((plan.clone(), before, 0, None, Some(fanned_text.clone())), &echo(true));
    std::fs::write(dir.join("fanout.json"), serde_json::to_string_pretty(&response).unwrap()).unwrap();
    std::fs::write(dir.join("fanout_full.json"), serde_json::to_string_pretty(&full).unwrap()).unwrap();
    let rules = NetRules::for_board(&path).unwrap();
    let model = BoardModel::read_with_intent(&fanned, &intent);
    let (report, _) = crate::tools::pcb_routing::drc_with_project_rules("kicad-cli", &path, &fanned_text, true).await.unwrap();
    let airwires = crate::tools::routability::airwires_from_drc(report.unconnected_items.as_deref().unwrap_or(&[]), &model);
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: true, verbose: false };
    let pre = analyse(&model, &rules, &airwires, None, &options).unwrap();
    std::fs::write(dir.join("precheck.json"), serde_json::to_string_pretty(&pre).unwrap()).unwrap();
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, &fanned_text, &dsn_text, Some(&group)).unwrap();
    std::fs::write(dir.join("default.dsn"), &export.bundle.dsn).unwrap();
    let summary = serde_json::json!({
        "left_to_planes": export.left_to_planes,
        "kept_for_mixed_planes": export.kept_for_mixed_planes,
        "kept_for_partial_planes": export.kept_for_partial_planes,
        "plane_pads_unconnected": export.plane_pads_unconnected,
        "group": export.group,
        "widened_classes": export.widened_classes,
        "plane_fill_issues": export.plane_fill_issues,
        "kept_plane_pads_unconnected": export.kept_plane_pads_unconnected,
        "retyped_signal_layers": export.retyped_signal_layers,
    });
    std::fs::write(dir.join("export.json"), serde_json::to_string_pretty(&summary).unwrap()).unwrap();
    let no_site = plan.pads.iter().filter(|d| d.action == "no_site").count();
    println!(
        "fan-out: {} vias, {no_site} no_site, unconnected_pads {}, needs_action {}, response {} B (full {} B)\nnext_step: {}",
        plan.fanouts.iter().filter(|f| f.via).count(),
        response["unconnected_pads"],
        response["needs_action"],
        serde_json::to_string(&response).unwrap().len(),
        serde_json::to_string(&full).unwrap().len(),
        response["next_step"].as_str().unwrap_or("").chars().take(400).collect::<String>(),
    );
    println!(
        "pre-check: {} | demand {} airwires on {} nets | plane airwires {} | open plane pads {} | plane nets {:?} in job {:?}\n{}",
        pre["verdict"],
        pre["airwires"]["demand"],
        pre["airwires"]["demand_nets"],
        pre["airwires"]["plane_net_airwires"],
        pre["planes"]["unconnected_pads"],
        pre["airwires"]["plane_nets"].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()),
        pre["airwires"]["plane_nets_in_job"],
        pre["recommendation"].as_str().unwrap_or("").chars().take(300).collect::<String>()
    );
    println!(
        "export: left_to_planes {:?}, kept {:?}/{:?}, job nets {}, open pads {}",
        export.left_to_planes,
        export.kept_for_mixed_planes,
        export.kept_for_partial_planes,
        export.group.as_ref().map_or(0, |g| g.nets.len()),
        export.plane_pads_unconnected.len()
    );
}

/// The fixture fanned out as `fanout_to_plane` plans it, in a temp project.
fn fanned_fixture() -> (tempfile::TempDir, std::path::PathBuf, crate::tools::design_intent::DesignIntent, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stm32_demo_ripped.kicad_pcb");
    std::fs::write(&path, BOARD).unwrap();
    std::fs::write(path.with_extension("kicad_pro"), PRO).unwrap();
    std::fs::write(path.with_extension("kicad_dru"), DRU).unwrap();
    std::fs::write(dir.path().join("stm32_demo_ripped.intent.json"), INTENT).unwrap();
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let ripped = konnect_sexp::parse_sexp(BOARD).unwrap();
    let nets = PlaneNets::read(&ripped, &intent).fanout_nets();
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let (plan, _) = plan_with_judge(&ripped, &nets, &classes, false, &LowInductance::default(), &intent);
    let fanned = board_with_plan(BOARD, &plan);
    (dir, path, intent, fanned)
}

fn precheck(path: &std::path::Path, tree: &konnect_sexp::SexpNode, intent: &crate::tools::design_intent::DesignIntent) -> Value {
    let rules = NetRules::for_board(path).unwrap();
    let model = BoardModel::read_with_intent(tree, intent);
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: false };
    analyse(&model, &rules, &mst_airwires(&model), None, &options).unwrap()
}

fn actions(pre: &Value) -> Vec<String> {
    pre["needs_action"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap().to_string()).collect()
}

/// Pass 26 review H-A: a GND plane split in two (a keep-out across In1.Cu,
/// here the fill replaced by two halves 2 mm apart) is an action in every
/// tool: the fan-out's next_step, the pre-check (`join_plane_pieces`, a
/// `tight` reason) and the export (`plane_fill_issues`, `next_step`).
#[test]
fn a_split_plane_is_an_action_in_fanout_precheck_and_export() {
    let (_dir, path, intent, fanned) = fanned_fixture();
    // The GND zone's fill, replaced by two halves at x 100.5–129.5 and 131.5–153.
    let zone_at = fanned.find("\t(zone\n\t\t(net \"GND\")").expect("the GND zone");
    let fill_at = zone_at + fanned[zone_at..].find("\t\t(filled_polygon").unwrap();
    let fill_end = fill_at + fanned[fill_at..].find("\n\t\t)\n").unwrap() + "\n\t\t)\n".len();
    let half = |x0: f64, x1: f64| format!("\t\t(filled_polygon\n\t\t\t(layer \"In1.Cu\")\n\t\t\t(pts\n\t\t\t\t(xy {x0} 100.5) (xy {x1} 100.5) (xy {x1} 157.5) (xy {x0} 157.5)\n\t\t\t)\n\t\t)\n");
    let split_text = format!("{}{}{}{}", &fanned[..fill_at], half(100.5, 129.5), half(131.5, 153.0), &fanned[fill_end..]);
    let split = konnect_sexp::parse_sexp(&split_text).unwrap();
    let status = PlaneStatus::read(&split, &intent);
    let gnd = &status.nets.nets["GND"];
    let issue = gnd.fill_issue.as_ref().expect("a fill issue");
    assert_eq!((issue.action, issue.pieces.len()), ("join_plane_pieces", 2), "{issue:?}");
    // Pre-check: an action and a tight reason.
    let pre = precheck(&path, &split, &intent);
    assert!(actions(&pre).contains(&"join_plane_pieces".to_string()), "{:?}", actions(&pre));
    assert!(pre["reasons"].as_array().unwrap().iter().any(|r| r["threshold"]["id"] == "planes.split_or_unfilled"));
    assert!(pre["recommendation"].as_str().unwrap().contains("2 pieces"), "{}", pre["recommendation"]);
    assert_eq!(pre["planes"]["split_or_unfilled"], serde_json::json!(["GND"]));
    // Export: the same issue, in next_step's source.
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, &split_text, DSN, Some(&group)).unwrap();
    assert!(export.left_to_planes.contains(&"GND".to_string()));
    assert_eq!(export.plane_fill_issues.len(), 1);
    assert_eq!(export.plane_fill_issues[0]["net"], "GND");
    // Fan-out (planning again on the split board): its next_step names it.
    let settings = LowInductance::default();
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let (plan, before) = plan_with_judge(&split, &["GND".to_string(), "+3V3".to_string()], &classes, false, &settings, &intent);
    let after = board_with_plan(&split_text, &plan);
    let echo = crate::tools::pcb_routing::FanoutRequestEcho {
        dry_run: true, drc_gate: true, lock: true, legacy: false, board_source: "saved_file", settings: &settings, intent: &intent, intent_file: None, verbose: false,
    };
    let response = crate::tools::pcb_routing::fanout_response((plan, before, 0, None, Some(after)), &echo);
    assert!(response["next_step"].as_str().unwrap().contains("2 pieces"), "{}", response["next_step"]);
}

/// Pass 26 review M-A: a plane net the export keeps in the job (here GND
/// with In1.Cu typed mixed) is demand, its open pads are listed by the
/// pre-check and the export as joined by traces, and `per_net` accepts a
/// route that joins such a pad with a warning, not a rejection.
#[test]
fn a_plane_net_kept_in_the_job_lists_its_open_pads_and_its_routed_joins_are_warnings() {
    let (_dir, path, intent, fanned) = fanned_fixture();
    let mixed_text = fanned.replacen("(4 \"In1.Cu\" power)", "(4 \"In1.Cu\" mixed)", 1);
    assert_ne!(mixed_text, fanned);
    let mixed = konnect_sexp::parse_sexp(&mixed_text).unwrap();
    let status = PlaneStatus::read(&mixed, &intent);
    assert_eq!(status.nets.nets["GND"].disposition, crate::tools::plane_status::Disposition::KeptForMixedPlane);
    assert_eq!(status.kept_in_job(), set(["GND"]));
    let gnd_open: BTreeSet<(String, String)> =
        status.pads.iter().filter(|p| p.net == "GND" && p.state == "unconnected").map(|p| (p.pad.clone(), p.net.clone())).collect();
    assert!(!gnd_open.is_empty(), "C8.2 has no way down");
    // Pre-check: GND is demand, and its open pads are a kept-net action.
    let pre = precheck(&path, &mixed, &intent);
    assert!(pre["airwires"]["plane_nets_in_job"]["GND"].is_string(), "{}", pre["airwires"]);
    let action = pre["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "fan_out_kept_plane_net_pads").expect("kept-net action");
    assert_eq!(pad_set(action["pads"].as_array().unwrap()), gnd_open);
    let fan = pre["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "fan_out_plane_pads");
    assert!(fan.is_none_or(|a| a["pads"].as_array().unwrap().iter().all(|p| p["net"] != "GND")), "GND is not left to a plane");
    // Export: GND is in the job, and the same pads are reported.
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, &mixed_text, DSN, Some(&group)).unwrap();
    assert!(export.kept_for_mixed_planes.contains(&"GND".to_string()));
    assert!(export.group.as_ref().unwrap().nets.contains(&"GND".to_string()));
    let kept: BTreeSet<(String, String)> = export.kept_plane_pads_unconnected.iter().map(|p| (p.pad.clone(), p.net.clone())).collect();
    assert_eq!(kept, gnd_open);
    // per_net: a route joining the open pad to a neighbour is a warning on
    // a kept net, a rejection on a net left to its plane.
    let (pad, _) = gnd_open.iter().next().unwrap().clone();
    let pads = crate::tools::fanout::copper_pads(&mixed);
    let from = pads.iter().find(|p| format!("{}.{}", p.reference, p.number) == pad && p.net.as_deref() == Some("GND")).unwrap();
    let connected: BTreeSet<String> = status.pads.iter().filter(|p| p.net == "GND" && p.state == "connected").map(|p| p.pad.clone()).collect();
    let to = pads
        .iter()
        .filter(|p| p.reference != from.reference && p.smd && p.layer == from.layer && connected.contains(&format!("{}.{}", p.reference, p.number)))
        .min_by(|a, b| {
            let d = |p: &crate::tools::fanout::CopperPad| (p.center.0 - from.center.0).hypot(p.center.1 - from.center.1);
            d(a).total_cmp(&d(b))
        })
        .unwrap();
    let track = format!(
        "\t(segment\n\t\t(start {} {})\n\t\t(end {} {})\n\t\t(width 0.2)\n\t\t(layer \"{}\")\n\t\t(net \"GND\")\n\t\t(uuid \"00000000-0000-0000-0000-00000000c0df\")\n\t)\n",
        from.center.0, from.center.1, to.center.0, to.center.1, from.layer
    );
    let at = mixed_text.rfind("\n)").unwrap() + 1;
    let routed = konnect_sexp::parse_sexp(&format!("{}{track}{}", &mixed_text[..at], &mixed_text[at..])).unwrap();
    let kept_nets = status.kept_in_job();
    let judged = crate::tools::pcb_routing::plane_judgement_for_tests(&mixed, &routed, &intent, &set(["GND"]), &kept_nets);
    assert!(judged.fails.is_empty(), "{:?}", judged.fails);
    assert!(judged.warnings.get("GND").is_some_and(|w| w.iter().any(|x| x.starts_with(&format!("{pad} ")))), "{:?}", judged.warnings);
    let strict = crate::tools::pcb_routing::plane_judgement_for_tests(&mixed, &routed, &intent, &set(["GND"]), &BTreeSet::new());
    assert!(strict.fails.contains_key("GND"));
}
