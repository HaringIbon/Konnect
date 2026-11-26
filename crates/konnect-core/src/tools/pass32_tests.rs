//! Pass 32 (board-run fixes): the MCP tools through `tools/call` (schema
//! validation and dispatch), on the module's before-routing fixture, and the
//! chained test tie planner → fan-out → routability pre-check.

use crate::tools::ServerConfig;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};


/// The module fixture as a project in `dir`.
pub(crate) fn module(dir: &Path) -> PathBuf {
    let board = dir.join("stm32_nrf_module.kicad_pcb");
    std::fs::write(&board, include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_pcb")).unwrap();
    std::fs::write(board.with_extension("kicad_pro"), include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_pro")).unwrap();
    std::fs::write(board.with_extension("kicad_dru"), include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_dru")).unwrap();
    std::fs::write(dir.join("stm32_nrf_module.intent.json"), include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.intent.json")).unwrap();
    board
}

pub(crate) async fn handler() -> crate::mcp::handler::McpHandler {
    crate::mcp::handler::McpHandler::new(ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap()
}

pub(crate) async fn raw(h: &crate::mcp::handler::McpHandler, id: u64, name: &str, args: Value) -> Value {
    h.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}})).await.expect("a response").result.expect("a tool result")
}

pub(crate) async fn call(h: &crate::mcp::handler::McpHandler, id: u64, name: &str, args: Value) -> Value {
    let result = raw(h, id, name, args).await;
    assert_ne!(result["isError"], true, "{name}: {result}");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// #12 (last bullet): `verbosity: "full"` lists every pad in `pads`, the
/// pads that need action first; `summary` only those. Through the served
/// schema: an unknown verbosity is refused.
#[tokio::test]
async fn fanout_full_verbosity_lists_every_pad_through_the_served_tool() {
    let dir = tempfile::tempdir().unwrap();
    let board = module(dir.path());
    let h = handler().await;
    let base = json!({"board": board, "nets": ["GND", "+3V3"], "dry_run": true, "via_size": 0.6, "via_drill": 0.3});
    let mut full = base.clone();
    full["verbosity"] = json!("full");
    let f = call(&h, 1, "fanout_to_plane", full).await;
    let decisions: u64 = f["decisions"].as_object().unwrap().values().map(|v| v.as_u64().unwrap()).sum();
    let pads = f["pads"].as_array().unwrap();
    assert_eq!(pads.len() as u64, decisions, "every pad has a row: {}", f["decisions"]);
    assert_eq!(f["all_pads"].as_array().unwrap().len() as u64, decisions);
    let need: Vec<&Value> = pads.iter().filter(|p| p["needs_action"] == true).collect();
    assert_eq!(need.len() as u64, f["needs_action"].as_u64().unwrap());
    // Action rows first.
    let first_false = pads.iter().position(|p| p["needs_action"] == false).unwrap_or(pads.len());
    assert!(pads[first_false..].iter().all(|p| p["needs_action"] == false));
    assert!(pads.iter().all(|p| p["decision"].is_string() && p["pad"].is_string()), "{pads:?}");
    let s = call(&h, 2, "fanout_to_plane", base.clone()).await;
    assert_eq!(s["pads"].as_array().unwrap().len() as u64, s["needs_action"].as_u64().unwrap());
    let mut bad = base;
    bad["verbosity"] = json!("everything");
    assert_eq!(raw(&h, 3, "fanout_to_plane", bad).await["isError"], true);
}

/// #3: a 30 × 30 mm four-layer board, GND on In1 and +3V3 on In2, via
/// keep-outs everywhere except window E (U1.2's only via site, east of it)
/// and the strip y ≥ 17.2. C1 is tied to U1.2 (1.5 mm) and parked off its
/// place. The best tie place (east of U1.2, level with it) puts C1's body
/// over window E.
fn via_room_board() -> String {
    let fill = |net: &str, layer: &str| format!("(zone (net \"{net}\") (layers \"{layer}\") (polygon (pts (xy 0 0) (xy 30 0) (xy 30 30) (xy 0 30))) (filled_polygon (layer \"{layer}\") (pts (xy 0 0) (xy 30 0) (xy 30 30) (xy 0 30))))");
    let ko = |x0: f64, y0: f64, x1: f64, y1: f64| format!("(zone (layers \"F.Cu\" \"In1.Cu\" \"In2.Cu\" \"B.Cu\") (keepout (tracks allowed) (vias not_allowed)) (polygon (pts (xy {x0} {y0}) (xy {x1} {y0}) (xy {x1} {y1}) (xy {x0} {y1}))))");
    // Allowed: E = [16.6, 17.4] × [14.6, 15.4], and y ≥ 17.2 (beyond U1.2's 1.5 mm limit).
    let keepouts = [ko(0.0, 0.0, 30.0, 14.6), ko(0.0, 14.6, 16.6, 17.2), ko(17.4, 14.6, 30.0, 17.2), ko(16.6, 15.4, 17.4, 17.2)].concat();
    format!(
        "(kicad_pcb (version 20260206) (general (thickness 1.6))
          (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
          (gr_rect (start 0 0) (end 30 30) (layer \"Edge.Cuts\"))
          {} {} {keepouts}
          (footprint \"IC\" (layer \"F.Cu\") (at 15 16) (property \"Reference\" \"U1\")
            (fp_rect (start -0.5 -1.4) (end 1.5 -0.6) (layer \"F.CrtYd\") (width 0.05))
            (pad \"1\" smd rect (at 0 -1) (size 0.6 0.6) (layers \"F.Cu\") (net \"SIG\"))
            (pad \"2\" smd rect (at 1 -1) (size 0.6 0.6) (layers \"F.Cu\") (net \"+3V3\")))
          (footprint \"C_0402\" (layer \"F.Cu\") (at 25 25) (property \"Reference\" \"C1\")
            (fp_rect (start -0.93 -0.47) (end 0.93 0.47) (layer \"F.CrtYd\") (width 0.05))
            (pad \"1\" smd roundrect (at -0.48 0) (size 0.56 0.62) (layers \"F.Cu\") (roundrect_rratio 0.25) (net \"+3V3\"))
            (pad \"2\" smd roundrect (at 0.48 0) (size 0.56 0.62) (layers \"F.Cu\") (roundrect_rratio 0.25) (net \"GND\"))))",
        fill("GND", "In1.Cu"),
        fill("+3V3", "In2.Cu")
    )
}

fn via_room_intent() -> crate::tools::design_intent::DesignIntent {
    use crate::tools::design_intent::{DesignIntent, Tie};
    DesignIntent { schema: 1, ties: vec![Tie { part: "C1".into(), to: "U1".into(), pin: Some("2".into()), max_mm: Some(1.5), ..Default::default() }], ..Default::default() }
}

/// #3 unit: without the via-room check the planner puts C1 over U1.2's
/// only via site; with it, the first candidate that keeps every nearby
/// plane pad a site is taken, the tie still met.
#[test]
fn the_tie_planner_keeps_the_via_room_the_fanout_needs() {
    use crate::tools::design_intent::{plan_ties, plan_ties_with};
    use crate::tools::fanout::{tree_with_footprint_at, FanoutOptions, ViaRoom};
    let tree = konnect_sexp::parse_sexp(&via_room_board()).unwrap();
    let intent = via_room_intent();
    let options = |_: &str| FanoutOptions::default();
    let room = ViaRoom::new(&tree, &intent, &options).expect("plane nets");
    let region = (0.0, 0.0, 30.0, 30.0);
    let (plain, _) = plan_ties(&tree, &intent, 0.2);
    let p = &plain[0];
    let placed = tree_with_footprint_at(&tree, "C1", p.x, p.y, p.rotation);
    assert!(room.no_site(&placed, region).contains("U1.2"), "the plain planner starves U1.2: {p:?}");
    let (with, notes) = plan_ties_with(&tree, &intent, 0.2, Some(&room));
    let q = &with[0];
    assert!(q.meets, "{q:?} {notes:?}");
    assert_eq!(q.via_room.as_ref().unwrap()["ok"], true, "{q:?}");
    assert!(q.via_room.as_ref().unwrap()["checked"].as_u64().unwrap() > 1, "better-scored places were refused: {q:?}");
    let placed = tree_with_footprint_at(&tree, "C1", q.x, q.y, q.rotation);
    let starved = room.no_site(&placed, region);
    assert!(!starved.contains("U1.2") && !starved.contains("C1.1") && !starved.contains("C1.2"), "{starved:?} with {q:?}");
}

/// A board tree back to text (test helper: atoms bare, strings quoted).
pub(crate) fn sexp_text(node: &konnect_sexp::SexpNode) -> String {
    use konnect_sexp::SexpNode;
    match node {
        SexpNode::Atom(a) => a.clone(),
        SexpNode::Str(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
        SexpNode::List(items) => format!("({})", items.iter().map(sexp_text).collect::<Vec<_>>().join(" ")),
    }
}

/// The chained test (Pass 32): tie planner → fan-out → routability
/// pre-check on the module. The tied capacitors are parked off the board
/// (as `build.py`'s place phase does); the tie planner, with the fan-out as
/// its constraint, places them; every tie is met; the fan-out (0.45 mm
/// vias, the build's size) finds a site for every plane pad; and the
/// pre-check on the fanned-out board sees no open plane pad, the same plane
/// nets, and no doomed reason.
#[test]
fn tie_planner_then_fanout_then_precheck_compose_on_the_module() {
    use crate::tools::design_intent::{check_board_json, plan_ties_with};
    use crate::tools::fanout::{board_with_plan, plan_with_judge, tree_with_footprint_at, FanoutOptions, LowInductance, ViaRoom};
    use crate::tools::routability::{analyse, mst_airwires, BoardModel, NetRules, Options, DEFAULT_LAYOUT_EFFICIENCY};
    let dir = tempfile::tempdir().unwrap();
    let path = module(dir.path());
    let (intent, _) = crate::tools::design_intent::intent_for_board(&path).unwrap();
    let mut tree = konnect_sexp::parse_sexp(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for n in 2..=12 {
        tree = tree_with_footprint_at(&tree, &format!("C{n}"), 131.0 + 3.0 * (n % 5) as f64, 100.0 + 3.0 * (n / 5) as f64, 0.0);
    }
    let classes = crate::tools::pcb_routing::netclass_fanout_options_for_tests(&path);
    let options = move |net: &str| FanoutOptions { via_size_mm: 0.45, via_drill_mm: 0.3, ..classes(net) };
    let room = ViaRoom::new(&tree, &intent, &options).unwrap();
    for _ in 0..2 {
        let (plans, _) = plan_ties_with(&tree, &intent, 0.2, Some(&room));
        if plans.is_empty() {
            break;
        }
        for p in &plans {
            assert_eq!(p.via_room.as_ref().map(|v| v["ok"].clone()), Some(json!(true)), "{p:?}");
            tree = tree_with_footprint_at(&tree, &p.reference, p.x, p.y, p.rotation);
        }
    }
    let text = sexp_text(&tree);
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let checks: Vec<Value> = check_board_json(&tree, &intent);
    let failing: Vec<String> = checks.iter().filter(|c| c["kind"] == "tie" && c["status"] != "pass").map(|c| format!("{} {}", c["subject"], c["status"])).collect();
    assert!(checks.iter().filter(|c| c["kind"] == "tie").count() >= 10, "the module's ties are checked");
    assert!(failing.is_empty(), "every tie is met: {failing:?}");
    let nets = crate::tools::plane_status::PlaneNets::read(&tree, &intent).fanout_nets();
    let (plan, _) = plan_with_judge(&tree, &nets, &options, false, &LowInductance::default(), &intent);
    let no_site: Vec<&String> = plan.pads.iter().filter(|d| d.action == "no_site").map(|d| &d.pad).collect();
    assert!(no_site.is_empty(), "the placement left the fan-out its via room: {no_site:?}");
    let fanned = konnect_sexp::parse_sexp(&board_with_plan(&text, &plan)).unwrap();
    let model = BoardModel::read_with_intent(&fanned, &intent);
    let rules = NetRules::for_board(&path).unwrap();
    let opts = Options { signal_layers: None, cell_mm: 1.0, efficiency: DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: false, previous: None };
    let pre: Value = analyse(&model, &rules, &mst_airwires(&model), None, &opts).unwrap();
    assert_ne!(pre["verdict"], "doomed", "{}", pre["reasons"]);
    let actions: Vec<&str> = pre["needs_action"].as_array().unwrap().iter().filter_map(|a| a["action"].as_str()).collect();
    assert!(!actions.contains(&"fan_out_plane_pads"), "no plane pad is left open: {actions:?}");
    let planes: Vec<String> = crate::tools::plane_status::PlaneNets::read(&fanned, &intent).fanout_nets();
    assert_eq!(planes, nets, "the pre-check's plane nets are the fan-out's");
}

/// #3 through the served tool: the new arguments pass the schema, each
/// placement reports via_room, and the summary says it was checked.
#[tokio::test]
async fn plan_tie_placement_reports_via_room_through_the_served_tool() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, via_room_board()).unwrap();
    std::fs::write(board.with_extension("kicad_pro"), "{}").unwrap();
    std::fs::write(dir.path().join("t.intent.json"), serde_json::to_string(&via_room_intent()).unwrap()).unwrap();
    let h = handler().await;
    let project = board.with_extension("kicad_pro");
    let r = call(&h, 1, "plan_tie_placement", json!({"project": project, "board_source": "saved", "via_size": 0.6, "via_drill": 0.3})).await;
    assert_eq!(r["via_room"]["checked"], true, "{r}");
    assert_eq!(r["via_room"]["ok"], true, "{r}");
    assert_eq!(r["detail"][0]["via_room"]["ok"], true, "{r}");
    let off = call(&h, 2, "plan_tie_placement", json!({"project": project, "board_source": "saved", "via_room": false})).await;
    assert_eq!(off["via_room"]["checked"], false, "{off}");
    assert!(off["detail"][0].get("via_room").is_none(), "{off}");
    assert_eq!(raw(&h, 3, "plan_tie_placement", json!({"project": project, "via_rooms": true})).await["isError"], true);
    assert_eq!(raw(&h, 4, "plan_tie_placement", json!({"project": project, "board_source": "saved", "via_size": 0.2, "via_drill": 0.3})).await["isError"], true);
}
