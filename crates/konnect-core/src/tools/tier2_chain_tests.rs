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
    // Summary `skipped` holds what is left: not J1.B12, which passes through
    // its stacked twin's via (re-review Low).
    let skipped: BTreeSet<String> = response["skipped"].as_array().unwrap().iter().map(|k| format!("{}.{}", k["reference"].as_str().unwrap(), k["pad"].as_str().unwrap())).collect();
    assert!(!skipped.contains("J1.B12") && open.iter().all(|(p, _)| skipped.contains(p)), "{skipped:?}");

    // 2. check_routability on the fanned-out board: the same plane nets are
    //    not demand, the same pads are reported open, and the verdict is not
    //    `fine` (it was `fine … autoroute` in the review).
    // The one rule resolver (M3): class widths with the .kicad_dru minimums.
    let rules = NetRules::for_board(&path).unwrap();
    assert_eq!(rules.rule("VBUS").0, 0.15);
    let model = BoardModel::read_with_intent(&fanned, &intent);
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: false, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() };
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
    assert!(advice.starts_with(&format!("First connect the {} plane pad(s)", open.len())) && advice.contains("No routing demand is left"), "{advice}");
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
    // The export's demand is the pre-check's (here none: its next_step then
    // leads with the plane actions, not the router).
    assert_eq!(export.nets_to_route.iter().cloned().collect::<BTreeSet<_>>(), demand, "the export's demand is the pre-check's");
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
    let fails = crate::tools::pcb_routing::plane_judgement_for_tests(&fanned, &chained, &intent, &set([net.as_str()]));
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
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: true, verbose: false, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() };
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
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: false, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() };
    analyse(&model, &rules, &mst_airwires(&model), None, &options).unwrap()
}

/// Pass 26 review H-A, on the reviewer's real split copy (a keep-out across
/// In1.Cu, refilled by KiCad) with KiCad's own DRC airwires: the split is
/// an action in every tool. The pre-check names `join_plane_pieces` with
/// the KiCad airwire between the pieces, counted once (not again as an
/// unexplained airwire), and a `tight` reason; the export reports
/// `plane_fill_issues`; the fan-out's next_step names it.
#[test]
fn a_split_plane_is_an_action_in_fanout_precheck_and_export() {
    const SPLIT: &str = include_str!("../../tests/fixtures/stm32_demo_split.kicad_pcb");
    const SPLIT_DRC: &str = include_str!("../../tests/fixtures/stm32_demo_split.drc.json");
    let (_dir, path, intent, _) = fanned_fixture();
    std::fs::write(&path, SPLIT).unwrap();
    let split = konnect_sexp::parse_sexp(SPLIT).unwrap();
    let status = PlaneStatus::read(&split, &intent);
    let issue = status.nets.nets["GND"].fill_issue.as_ref().expect("a fill issue");
    assert_eq!((issue.action, issue.pieces.len()), ("join_plane_pieces", 2), "{issue:?}");
    // Pre-check with KiCad's airwires (6: the 5 open pads and one between the pieces).
    let report = crate::tools::cli::parse_drc_report(&serde_json::from_str(SPLIT_DRC).unwrap()).unwrap();
    let model = BoardModel::read_with_intent(&split, &intent);
    let airwires = crate::tools::routability::airwires_from_drc(report.unconnected_items.as_deref().unwrap(), &model);
    assert_eq!(airwires.len(), 6);
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: true, verbose: false, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() };
    let pre = analyse(&model, &NetRules::for_board(&path).unwrap(), &airwires, None, &options).unwrap();
    let join = pre["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "join_plane_pieces").expect("join_plane_pieces");
    assert_eq!(join["net"], "GND");
    assert_eq!(join["airwires_between"].as_array().unwrap().len(), 1, "{join}");
    assert!(pre["reasons"].as_array().unwrap().iter().any(|r| r["threshold"]["id"] == "planes.split_or_unfilled"));
    assert!(!pre["reasons"].as_array().unwrap().iter().any(|r| r["threshold"]["id"] == "planes.unexplained_airwires"), "counted once");
    assert_eq!((pre["planes"]["unexplained_airwires"].as_u64(), pre["planes"]["airwires_between_plane_pieces"].as_u64()), (Some(0), Some(1)));
    assert_eq!(pre["planes"]["unconnected_pads"], 5);
    assert!(pre["recommendation"].as_str().unwrap().contains("2 pieces"), "{}", pre["recommendation"]);
    // Export: the same issue.
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, SPLIT, DSN, Some(&group)).unwrap();
    assert!(export.left_to_planes.contains(&"GND".to_string()));
    assert_eq!(export.plane_fill_issues.len(), 1);
    assert_eq!(export.plane_fill_issues[0]["net"], "GND");
    // Fan-out on the split board: its next_step names the split.
    let settings = LowInductance::default();
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let (plan, before) = plan_with_judge(&split, &["GND".to_string(), "+3V3".to_string()], &classes, false, &settings, &intent);
    let after = board_with_plan(SPLIT, &plan);
    let echo = crate::tools::pcb_routing::FanoutRequestEcho {
        dry_run: true, drc_gate: true, lock: true, legacy: false, board_source: "saved_file", settings: &settings, intent: &intent, intent_file: None, verbose: false,
    };
    let response = crate::tools::pcb_routing::fanout_response((plan, before, 0, None, Some(after)), &echo);
    assert!(response["next_step"].as_str().unwrap().contains("2 pieces"), "{}", response["next_step"]);
}

/// Pass 26 review M-A and re-review Q1: a plane net the export keeps in the
/// job (here GND with In1.Cu typed mixed) is routed, but its open pads are
/// listed up front by the pre-check and the export, the net leaves the job
/// when its pour already joins every other pad (N3), and `per_net` rejects a
/// route that joins an open pad by traces (the own-via rule).
#[test]
fn a_plane_net_kept_in_the_job_leaves_its_open_pads_out_and_rejects_routed_joins() {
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
    // Export: the same pads are reported, and their pins are left out of the
    // DSN net. Here every other GND pad is already joined by the pour, so
    // GND has nothing to route and leaves the job (re-review N3: the router
    // laid 160 mm of GND over the pour, which the import threw away).
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, &mixed_text, DSN, Some(&group)).unwrap();
    assert!(export.kept_for_mixed_planes.contains(&"GND".to_string()));
    assert_eq!(export.kept_nets_already_joined, vec!["GND"]);
    assert!(!export.group.as_ref().unwrap().nets.contains(&"GND".to_string()), "nothing to route");
    assert!(!export.nets_to_route.contains(&"GND".to_string()), "{:?} of {:?}", export.nets_to_route, export.group.as_ref().unwrap().nets);
    // A group of nets the copper already joins: no demand (review Low: the
    // export's next_step then leads with the actions, not the router).
    let copper = crate::tools::plane_status::BoardCopper::read(&mixed);
    let joined: Vec<String> = crate::tools::fanout::copper_pads(&mixed)
        .iter()
        .filter_map(|p| p.net.clone())
        .filter(|n| n.starts_with('/'))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|n| {
            let i = copper.islands(n);
            i.pads.len() >= 2 && i.pad_root.iter().all(|r| *r == i.pad_root[0])
        })
        .take(2)
        .collect();
    assert!(!joined.is_empty(), "the ripped board keeps some routed signal nets");
    let routed_group = crate::specctra::native::RoutingGroup { nets: joined.iter().cloned().collect(), classes: BTreeSet::new() };
    let none = crate::specctra::native::lower_grouped(&path, &mixed_text, DSN, Some(&routed_group)).unwrap();
    assert_eq!(none.group.as_ref().unwrap().nets, joined);
    assert!(none.nets_to_route.is_empty(), "{:?}", none.nets_to_route);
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
    let fails = crate::tools::pcb_routing::plane_judgement_for_tests(&mixed, &routed, &intent, &set(["GND"]));
    assert!(fails.get("GND").is_some_and(|w| w.iter().any(|x| x.starts_with(&format!("{pad} ")))), "{fails:?}");
}

/// Pass 27 review (N3 coverage and the through-hole Low): the same kept GND,
/// but with one through-hole GND pad off its pour (J3.3 moved onto GND: the
/// fill keeps its clearance around it). The pour no longer joins every pad,
/// so GND *stays* in the job: the pre-check counts J3.3's airwire as demand,
/// the export keeps GND in the group, routes J3.3, and leaves the open SMD
/// pads' pins out of the DSN net.
#[test]
fn a_kept_plane_net_with_a_pad_off_its_pour_stays_in_the_job_without_its_open_pins() {
    let (_dir, path, intent, fanned) = fanned_fixture();
    let mixed_text = fanned.replacen("(4 \"In1.Cu\" power)", "(4 \"In1.Cu\" mixed)", 1);
    let off_text = mixed_text.replacen("(net \"unconnected-(J3-Pin_3-Pad3)\")", "(net \"GND\")", 1);
    assert_ne!(off_text, mixed_text);
    let dsn = DSN
        .replacen("    (net \"unconnected-(J3-Pin_3-Pad3)\"\n      (pins J3-3)\n    )\n", "", 1)
        .replacen("        C6-2)", "        C6-2 J3-3)", 1);
    assert_ne!(dsn, DSN);
    let off = konnect_sexp::parse_sexp(&off_text).unwrap();
    let copper = crate::tools::plane_status::BoardCopper::read(&off);
    assert_eq!(crate::tools::plane_status::through_hole_pads_off_fill(&copper, "GND"), vec!["J3.3"]);
    let status = PlaneStatus::read(&off, &intent);
    let gnd_open: BTreeSet<(String, String)> =
        status.pads.iter().filter(|p| p.net == "GND" && p.state == "unconnected").map(|p| (p.pad.clone(), p.net.clone())).collect();
    assert!(!gnd_open.is_empty());
    // Pre-check: J3.3's airwire is GND demand.
    let pre = precheck(&path, &off, &intent);
    let model = BoardModel::read_with_intent(&off, &intent);
    let demand_j33 = mst_airwires(&model).iter().any(|w| w.net == "GND" && [&w.a, &w.b].iter().any(|e| e.pad == Some(("J3".into(), "3".into()))));
    assert!(demand_j33, "the MST joins J3.3");
    assert!(pre["airwires"]["plane_nets_in_job"]["GND"].is_string(), "{}", pre["airwires"]);
    // Export: GND stays in the job; J3.3 is routed, the open pads are not.
    std::fs::write(&path, &off_text).unwrap();
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, &off_text, &dsn, Some(&group)).unwrap();
    assert!(export.kept_nets_already_joined.is_empty(), "{:?}", export.kept_nets_already_joined);
    assert!(export.group.as_ref().unwrap().nets.contains(&"GND".to_string()), "GND stays in the job");
    let kept: BTreeSet<(String, String)> = export.kept_plane_pads_unconnected.iter().map(|p| (p.pad.clone(), p.net.clone())).collect();
    assert_eq!(kept, gnd_open);
    let tree = crate::specctra::parse_dsn_sexp(&export.bundle.dsn).unwrap();
    let gnd_pins: BTreeSet<String> = tree
        .find("network")
        .unwrap()
        .find_all("net")
        .into_iter()
        .filter(|n| n.children().and_then(|c| c.get(1)).and_then(|c| c.as_str()) == Some("GND"))
        .flat_map(|n| n.find("pins").map(|p| p.children().unwrap_or_default().iter().skip(1).filter_map(|c| c.as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default())
        .collect();
    assert!(gnd_pins.contains("J3-3"), "{gnd_pins:?}");
    assert!(export.nets_to_route.contains(&"GND".to_string()), "J3.3 is GND demand in the export too");
    for (pad, _) in &gnd_open {
        let pin = pad.replacen('.', "-", 1);
        assert!(!gnd_pins.contains(&pin), "{pin} left out of the DSN net: {gnd_pins:?}");
    }
}

/// Pass 26 re-review Q4: a 4 × 3.5 mm VBUS pour on the power-typed In2.Cu
/// near U2 (the reviewer's case) is a local island that serves few of
/// VBUS's pads. VBUS stays an ordinary routed net in every tool:
/// `kept_partial_plane`, not fanned by default, not judged, demand in the
/// pre-check, in the export's job.
#[test]
fn a_local_power_layer_island_keeps_its_net_routed_in_every_tool() {
    let (_dir, path, intent, fanned) = fanned_fixture();
    let pts = "(pts (xy 129.5 129.5) (xy 133.5 129.5) (xy 133.5 133) (xy 129.5 133))";
    let zone = format!(
        "\t(zone\n\t\t(net \"VBUS\")\n\t\t(layer \"In2.Cu\")\n\t\t(uuid \"00000000-0000-0000-0000-0000000015a0\")\n\t\t(polygon {pts})\n\t\t(filled_polygon (layer \"In2.Cu\") {pts})\n\t)\n"
    );
    let at = fanned.rfind("\n)").unwrap() + 1;
    let island_text = format!("{}{zone}{}", &fanned[..at], &fanned[at..]);
    let island = konnect_sexp::parse_sexp(&island_text).unwrap();
    let planes = PlaneNets::read(&island, &intent);
    assert!(!planes.is_plane("VBUS"), "{:?}", planes.nets.keys().collect::<Vec<_>>());
    let partial = &planes.partial["VBUS"];
    assert_eq!(partial.disposition, crate::tools::plane_status::Disposition::KeptPartialPlane);
    assert!(partial.disposition_reason.contains("local island"), "{}", partial.disposition_reason);
    assert!(!planes.fanout_nets().contains(&"VBUS".to_string()), "fanout_to_plane does not fan VBUS by default");
    assert!(crate::tools::design_intent::plane_verdicts(&island, &intent).iter().all(|v| v.net != "VBUS"), "the judge does not judge VBUS");
    let pre = precheck(&path, &island, &intent);
    assert!(pre["airwires"]["plane_nets"].get("VBUS").is_none());
    assert!(pre["airwires"]["plane_nets_in_job"]["VBUS"].as_str().unwrap().contains("local island"), "{}", pre["airwires"]);
    let group = crate::specctra::native::RoutingGroup { nets: set(["VBUS"]), classes: BTreeSet::new() };
    let export = crate::specctra::native::lower_grouped(&path, &island_text, DSN, Some(&group)).unwrap();
    assert_eq!(export.kept_for_partial_planes, vec!["VBUS"]);
    assert_eq!(export.group.as_ref().unwrap().nets, vec!["VBUS"], "VBUS is routed");
}

/// Pass 27 (re-review N2), following the tools' own advice: the fan-out
/// leaves C7.1 and U1.9 `no_site` and says an exception is an option; the
/// AI declares one (`datasheet`, as the reviewer did). The pads must stay
/// open in every tool, with `route_path` advice (their net is left to its
/// plane, so the router is not given them). Following that advice (a trace
/// C7.1 → U1.9) alone leaves an isolated island: still open, as
/// `excepted_island`, with mst and KiCad airwires (Pass 27 review P4). Only
/// C7.1 → U1.9 → the plane closes them and shrinks the open set.
#[test]
fn an_excepted_pad_stays_open_until_its_copper_reaches_the_plane() {
    let (dir, path, _, fanned) = fanned_fixture();
    let mut intent_json: Value = serde_json::from_str(INTENT).unwrap();
    intent_json["plane_exceptions"] = serde_json::json!([
        {"kind": "datasheet", "pad": "C7.1", "rule": "VDDA 10 nF joins U1.9 by a short trace on the top layer", "source": "test"},
        {"kind": "datasheet", "pad": "U1.9", "rule": "VDDA pin fed through the filter trace", "source": "test"}
    ]);
    std::fs::write(dir.path().join("stm32_demo_ripped.intent.json"), serde_json::to_string(&intent_json).unwrap()).unwrap();
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    assert!(!intent.plane_exceptions.is_empty());
    let tree = konnect_sexp::parse_sexp(&fanned).unwrap();
    let excepted = set(["C7.1", "U1.9"]);
    // plane_status: open, as excepted_unconnected.
    let status = PlaneStatus::read(&tree, &intent);
    let open: BTreeSet<String> = status.unconnected_left_to_planes().iter().map(|p| p.pad.clone()).collect();
    assert!(excepted.is_subset(&open), "{open:?}");
    assert!(status.pads.iter().filter(|p| excepted.contains(&p.pad)).all(|p| p.state == "excepted_unconnected" && p.exception.is_some()));
    // Fan-out: counted open, named with route_path advice.
    let settings = LowInductance::default();
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let nets = PlaneNets::read(&tree, &intent).fanout_nets();
    let (plan, before) = plan_with_judge(&tree, &nets, &classes, false, &settings, &intent);
    let after = board_with_plan(&fanned, &plan);
    let echo = crate::tools::pcb_routing::FanoutRequestEcho {
        dry_run: true, drc_gate: true, lock: true, legacy: false, board_source: "saved_file", settings: &settings, intent: &intent, intent_file: None, verbose: false,
    };
    let response = crate::tools::pcb_routing::fanout_response((plan.clone(), before.clone(), 0, None, Some(after)), &echo);
    let rows: BTreeSet<String> = response["pads"].as_array().unwrap().iter().filter(|p| p["state"] == "excepted_unconnected").map(|p| p["pad"].as_str().unwrap().to_string()).collect();
    assert_eq!(rows, excepted);
    assert!(response["unconnected_pads"].as_u64().unwrap() >= 2);
    assert!(response["next_step"].as_str().unwrap().contains("route_path"), "{}", response["next_step"]);
    // Pre-check: one action, route_path.
    let pre = precheck(&path, &tree, &intent);
    let action = pre["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "connect_excepted_pads").expect("connect_excepted_pads");
    assert_eq!(action["tool"], "route_path");
    let named: BTreeSet<String> = action["pads"].as_array().unwrap().iter().map(|p| p["pad"].as_str().unwrap().to_string()).collect();
    assert_eq!(named, excepted);
    // Export: listed, and named in next_step's source.
    let group = crate::specctra::native::RoutingGroup { nets: BTreeSet::new(), classes: set(["Default"]) };
    let export = crate::specctra::native::lower_grouped(&path, &fanned, DSN, Some(&group)).unwrap();
    let listed: BTreeSet<String> = export.plane_pads_unconnected.iter().filter(|p| p.state == "excepted_unconnected").map(|p| p.pad.clone()).collect();
    assert_eq!(listed, excepted);
    // Follow the advice, part 1: C7.1 to U1.9 as the exception says. The two
    // pads now share copper, but it reaches nothing else of +3V3: an isolated
    // island, still open (review P4), under both airwire sources.
    let pads = crate::tools::fanout::copper_pads(&tree);
    let at = |name: &str| pads.iter().find(|p| format!("{}.{}", p.reference, p.number) == name).map(|p| (p.center, p.layer)).unwrap();
    let ((a, layer), (b, _)) = (at("C7.1"), at("U1.9"));
    let segment = |from: (f64, f64), to: (f64, f64), uuid: &str| {
        format!("\t(segment\n\t\t(start {} {})\n\t\t(end {} {})\n\t\t(width 0.2)\n\t\t(layer \"{layer}\")\n\t\t(net \"+3V3\")\n\t\t(uuid \"00000000-0000-0000-0000-{uuid}\")\n\t)\n", from.0, from.1, to.0, to.1)
    };
    let end = fanned.rfind("\n)").unwrap() + 1;
    let island_text = format!("{}{}{}", &fanned[..end], segment(a, b, "00000000e7c0"), &fanned[end..]);
    let island = konnect_sexp::parse_sexp(&island_text).unwrap();
    let again = PlaneStatus::read(&island, &intent);
    let rows: Vec<&crate::tools::plane_status::PlanePad> = again.pads.iter().filter(|p| excepted.contains(&p.pad)).collect();
    assert!(rows.iter().all(|p| p.state == "excepted_island" && p.detail.contains("isolated island")), "{rows:?}");
    let still: BTreeSet<String> = again.unconnected_left_to_planes().iter().map(|p| p.pad.clone()).collect();
    assert!(excepted.is_subset(&still), "an island is not closed: {still:?}");
    let island_action = |pre: &Value| -> BTreeSet<String> {
        let action = pre["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "connect_excepted_pads").expect("connect_excepted_pads");
        assert!(action["pads"].as_array().unwrap().iter().all(|p| p["isolated"] == true && p["state"] == "excepted_island"), "{action}");
        action["pads"].as_array().unwrap().iter().map(|p| p["pad"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(island_action(&precheck(&path, &island, &intent)), excepted, "mst airwires");
    // KiCad's airwire for the island runs from one of its pads to the plane
    // net (here: the nearest +3V3 via): explained by the open island pads,
    // not an unexplained plane open.
    let vias = konnect_sexp::board::vias(&island).items;
    let via = vias.iter().filter(|v| v.net.as_deref() == Some("+3V3")).min_by(|x, y| (x.x - b.0).hypot(x.y - b.1).total_cmp(&(y.x - b.0).hypot(y.y - b.1))).expect("a +3V3 via");
    use crate::tools::routability::crossings::{Airwire, AirwireEnd, EndLayers};
    let kicad = vec![Airwire {
        net: "+3V3".into(),
        a: AirwireEnd { at: b, layers: EndLayers::One(layer.to_string()), pad: Some(("U1".into(), "9".into())) },
        b: AirwireEnd { at: (via.x, via.y), layers: EndLayers::All, pad: None },
    }];
    let model = BoardModel::read_with_intent(&island, &intent);
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: true, verbose: false, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() };
    let pre_kicad = analyse(&model, &NetRules::for_board(&path).unwrap(), &kicad, None, &options).unwrap();
    assert_eq!(island_action(&pre_kicad), excepted, "KiCad airwires");
    assert_eq!(pre_kicad["planes"]["unexplained_airwires"], 0, "{}", pre_kicad["planes"]);
    // As the live run saw it (re-review Low): KiCad's airwire anchored at the
    // island's track end on C7.1, with no pad named. Reported once, under
    // connect_excepted_pads, not again as check_plane_connectivity.
    let anchored = vec![Airwire {
        net: "+3V3".into(),
        a: AirwireEnd { at: a, layers: EndLayers::One(layer.to_string()), pad: None },
        b: AirwireEnd { at: (via.x, via.y), layers: EndLayers::All, pad: None },
    }];
    let pre_live = analyse(&model, &NetRules::for_board(&path).unwrap(), &anchored, None, &options).unwrap();
    assert_eq!(island_action(&pre_live), excepted);
    assert!(pre_live["needs_action"].as_array().unwrap().iter().all(|x| x["action"] != "check_plane_connectivity"), "{}", pre_live["needs_action"]);
    // Export: listed as islands.
    std::fs::write(&path, &island_text).unwrap();
    let export = crate::specctra::native::lower_grouped(&path, &island_text, DSN, Some(&group)).unwrap();
    let listed: BTreeSet<String> = export.plane_pads_unconnected.iter().filter(|p| p.state == "excepted_island").map(|p| p.pad.clone()).collect();
    assert_eq!(listed, excepted);
    // Part 2: on from U1.9 to the plane (a track to the nearest +3V3 via):
    // the island reaches the fill, and both pads close.
    let joined_text = format!("{}{}{}", &island_text[..end], segment(b, (via.x, via.y), "00000000e7c1"), &island_text[end..]);
    let joined = konnect_sexp::parse_sexp(&joined_text).unwrap();
    let closed = PlaneStatus::read(&joined, &intent);
    assert!(closed.pads.iter().filter(|p| excepted.contains(&p.pad)).all(|p| p.state == "excepted"), "{:?}", closed.pads.iter().filter(|p| excepted.contains(&p.pad)).collect::<Vec<_>>());
    let open_after: BTreeSet<String> = closed.unconnected_left_to_planes().iter().map(|p| p.pad.clone()).collect();
    assert!(open_after.len() < open.len() && open_after.is_disjoint(&excepted), "open {open:?} → {open_after:?}");
    let pre2 = precheck(&path, &joined, &intent);
    assert!(pre2["needs_action"].as_array().unwrap().iter().all(|a| a["action"] != "connect_excepted_pads"));
    // Pass 28, Low 7: the fan-out's report of the joined board needs no
    // action for the closed excepted pads.
    let report = crate::tools::pcb_routing::fanout_response((plan, before, 0, None, Some(joined_text.clone())), &echo);
    let rows: BTreeSet<String> = report["pads"].as_array().unwrap().iter().map(|p| p["pad"].as_str().unwrap().to_string()).collect();
    assert!(rows.is_disjoint(&excepted), "{rows:?}");
}

/// The board text without the top-level tracks, arcs and vias of `net`.
fn rip_net(text: &str, net: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut block: Vec<&str> = Vec::new();
    for line in text.split_inclusive('\n') {
        let t = line.trim_end_matches(['\n', '\r']);
        if block.is_empty() && matches!(t, "\t(via" | "\t(segment" | "\t(arc") {
            block.push(line);
            continue;
        }
        if !block.is_empty() {
            block.push(line);
            if t == "\t)" {
                let joined: String = block.concat();
                if !joined.contains(&format!("(net \"{net}\")")) {
                    out.push_str(&joined);
                }
                block.clear();
            }
            continue;
        }
        out.push_str(line);
    }
    out
}

/// Pass 27 (re-review N6), following the fan-out's own advice: every
/// `no_site` pad carries `site_advice`; for each pad whose advice is to move
/// one net, rip that net and fan out again: the pad then gets its via (the
/// open set shrinks). A `move_part` advice names only parts whose bodies
/// alone block the sites.
#[test]
fn fanout_site_advice_followed_frees_the_pad() {
    let (_dir, path, intent, _) = fanned_fixture();
    let ripped = konnect_sexp::parse_sexp(BOARD).unwrap();
    let nets = PlaneNets::read(&ripped, &intent).fanout_nets();
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let settings = LowInductance::default();
    let (plan, _) = plan_with_judge(&ripped, &nets, &classes, false, &settings, &intent);
    let no_site: Vec<&crate::tools::fanout::PadDecision> = plan.pads.iter().filter(|d| d.action == "no_site").collect();
    assert!(!no_site.is_empty());
    assert!(no_site.iter().all(|d| d.site_advice.is_some()), "every no_site pad has advice");
    // Pass 28, F5: no advice names a plane or supply net for a rip-up; the
    // demo's J1.B12 (VBUS alone blocks its sites) lists VBUS as protected.
    for d in &no_site {
        let a = d.site_advice.as_ref().unwrap();
        let named: Vec<&str> = a["nets"].as_array().map(|n| n.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
        assert!(named.iter().all(|n| !crate::tools::pcb_routing::supply_like(n) && *n != "GND" && *n != "+3V3"), "{}: {a}", d.pad);
    }
    // Pass 32 (#5): J1.B12, whose straight stubs VBUS alone blocked (the
    // Pass 28 F5 case), now gets a dog-leg via out through its pad's edge;
    // that plan adds no KiCad DRC error on this board (kicad-cli DRC with
    // zones refilled, reviews/pass32-report.md).
    let j1 = plan.pads.iter().find(|d| d.pad == "J1.B12").unwrap();
    assert!(j1.action == "via" && j1.elbow.is_some() && j1.reason.contains("dog-leg"), "{j1:?}");

    // Review P3: every rip-up advice is followed; the pad is freed, and the
    // advice told the truth about the ripped net: it carries a `cost` exactly
    // when the pre-check then finds that net blocked on every layer.
    let rip_advised: Vec<(&crate::tools::fanout::PadDecision, String, bool)> = no_site
        .iter()
        .filter(|d| d.site_advice.as_ref().unwrap()["kind"] == "rip_up_one_net")
        .map(|d| {
            let a = d.site_advice.as_ref().unwrap();
            (*d, a["nets"][0].as_str().unwrap().to_string(), a.get("cost").is_some())
        })
        .collect();
    assert!(!rip_advised.is_empty(), "{:?}", no_site.iter().map(|d| (&d.pad, &d.site_advice)).collect::<Vec<_>>());
    for (pad, blocker, costly) in rip_advised {
        let freed_text = rip_net(BOARD, &blocker);
        let freed = konnect_sexp::parse_sexp(&freed_text).unwrap();
        let (again, _) = plan_with_judge(&freed, &nets, &classes, false, &settings, &intent);
        let now = again.pads.iter().find(|d| d.pad == pad.pad && d.at == pad.at).unwrap();
        assert!(matches!(now.action, "via" | "via_in_pad" | "share" | "tie"), "{} after ripping {blocker}: {} {}", pad.pad, now.action, now.reason);
        let after = konnect_sexp::parse_sexp(&board_with_plan(&freed_text, &again)).unwrap();
        let pre = precheck(&path, &after, &intent);
        let blocked: Vec<String> = pre["rip_up_state"]["blocked_nets"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(blocked.contains(&blocker), costly, "{}: ripping {blocker}, the pre-check's blocked nets {blocked:?}", pad.pad);
    }
    // Advice that would trade a plane pad for a blocked net says so.
    for d in &no_site {
        let advice = d.site_advice.as_ref().unwrap();
        if advice["kind"] == "move_part" && advice.get("alternative").is_some() {
            assert!(advice["alternative"]["cost"].as_str().unwrap().contains("trades this plane pad"), "{advice}");
        }
    }
}
