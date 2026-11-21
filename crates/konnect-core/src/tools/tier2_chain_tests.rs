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
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false };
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
    let fails = crate::tools::pcb_routing::new_plane_fails_for_tests(&fanned, &chained, &intent, &set([net.as_str()]));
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
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false };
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
