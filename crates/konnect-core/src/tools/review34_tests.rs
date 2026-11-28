//! Pass 34 review fixes: the Opus reviewer's tests R1–R7
//! (`reviews/pass34-review-artefacts/`) and Fable's D1/D2
//! (`reviews/decisions-2026-11-28/p34tree/`), kept as regression tests.
//! Each failed on 3dd0714 (`reviews/pass34-artefacts/tests/review34-before-fix.log`).
//! Each follows a tool's advice into the next tool and checks the state.

use crate::tools::pass32_tests::{call, handler};
use serde_json::{json, Value};
use std::path::Path;

const HEAD2: &str = "(kicad_pcb (version 20260206) (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal)) (gr_rect (start 0 0) (end 30 40) (layer \"Edge.Cuts\"))";

fn part2(r: &str, x: f64, y: f64, nets: &[&str]) -> String {
    let pads: String = nets.iter().enumerate().map(|(i, n)| format!("(pad \"{}\" smd rect (at 0 {}) (size 0.8 0.8) (layers \"F.Cu\") (net \"{n}\"))", i + 1, 2 * i)).collect::<Vec<_>>().join(" ");
    format!("(footprint \"P\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") {pads})")
}

fn seg2(id: u32, (x1, y1): (f64, f64), (x2, y2): (f64, f64), net: &str, locked: bool, width: f64) -> String {
    format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width {width}) {}(layer \"F.Cu\") (net \"{net}\") (uuid \"00000000-0000-4000-8000-{id:012}\"))", if locked { "(locked yes) " } else { "" })
}

fn log_event(board: &Path, kind: &str, nets: &[&str], open: &[&str], tool: Option<&str>) {
    use crate::tools::route_log::{append, sha256_hex, Event};
    let sha = sha256_hex(&std::fs::read_to_string(board).unwrap());
    append(board, Event { kind: kind.into(), tool: tool.map(str::to_string), nets: nets.iter().map(|s| s.to_string()).collect(), open_nets: open.iter().map(|s| s.to_string()).collect(), board_sha256: Some(sha), ..Event::default() }).unwrap();
}

fn action<'a>(p: &'a Value, name: &str) -> Option<&'a Value> {
    p["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == name)
}

/// What `rip_up_nets` would delete for `args` on the board file (its own
/// selection function on the file's copper records).
fn rip_selection(board: &Path, args: &Value) -> (Vec<String>, Vec<String>) {
    let tree = konnect_sexp::parse_sexp(&std::fs::read_to_string(board).unwrap()).unwrap();
    let records = crate::tools::pcb_routing::records_from_tree(&tree);
    let nets: std::collections::BTreeSet<String> = args["nets"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    let (sel, kept) = crate::tools::pcb_routing::select_rip_up(&records, &nets, None, args["include_locked"].as_bool().unwrap_or(false));
    (sel.into_iter().map(|r| r.uuid).collect(), kept.into_iter().map(|r| r.uuid).collect())
}

/// R1. The lone advice admits a neighbour whose copper is locked (because
/// an import routed it: lock_routing's), but sets include_locked only from
/// the open net's own lock. With the open net bare, the rip-up it advises
/// keeps the neighbour's locked copper: following it changes nothing, and
/// the grouped pass that follows sees the same board.
#[tokio::test]
async fn r1_a_locked_imported_neighbour_is_ripped_by_the_advice() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("L.kicad_pcb");
    let text = [
        HEAD2.to_string(),
        part2("R5", 5.0, 15.0, &["/S", "/S2"]),
        part2("R6", 25.0, 15.0, &["/S", "/S2"]),
        // /S2: autorouted, then locked by build.py's pre-export lock_routing.
        seg2(3, (5.0, 17.0), (25.0, 17.0), "/S2", true, 0.25),
    ]
    .join(" ")
        + ")";
    std::fs::write(&board, &text).unwrap();
    std::fs::write(dir.path().join("L.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_event(&board, "import", &["/S2"], &["/S"], None);
    let p = call(&h, 2, "check_routability", args).await;
    let rwn = action(&p, "route_with_neighbours").unwrap_or_else(|| panic!("{}", p["needs_action"]));
    assert_eq!(rwn["rip_up_args"]["nets"], json!(["/S2"]), "{rwn}");
    let (sel, kept) = rip_selection(&board, &rwn["rip_up_args"]);
    assert!(kept.is_empty() && !sel.is_empty(), "following rip_up_args {} deletes {sel:?} and keeps the locked {kept:?}: the neighbour is not ripped", rwn["rip_up_args"]);
}

/// R2. A net with a locked hand route (from the build's hand-route table)
/// that a later import also routed part of: the lone advice classes the
/// lock as lock_routing's and rips the whole net with include_locked, so
/// following it deletes the hand route.
#[tokio::test]
async fn r2_a_hand_route_is_not_ripped_because_an_import_also_routed_the_net() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("M.kicad_pcb");
    let text = [
        HEAD2.to_string(),
        part2("R5", 5.0, 15.0, &["/W", "/W2"]),
        part2("R6", 25.0, 15.0, &["/W", "/W2"]),
        // The hand route R5.1 → (10, 15), locked, then an autorouted (and
        // lock_routing-locked) stub from R6.1 that stops short.
        seg2(1, (5.0, 15.0), (10.0, 15.0), "/W", true, 0.25),
        seg2(2, (25.0, 15.0), (20.0, 15.0), "/W", true, 0.25),
    ]
    .join(" ")
        + ")";
    std::fs::write(&board, &text).unwrap();
    std::fs::write(dir.path().join("M.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_event(&board, "import", &["/W"], &["/W", "/W2"], None);
    let p = call(&h, 2, "check_routability", args).await;
    eprintln!("R2 needs_action {:#}", p["needs_action"]);
    let all: Vec<&Value> = p["needs_action"].as_array().unwrap().iter().filter(|a| a["action"] == "route_with_neighbours").collect();
    for a in &all {
        let (sel, _) = rip_selection(&board, &a["rip_up_args"]);
        assert!(!sel.contains(&"00000000-0000-4000-8000-000000000001".to_string()), "the advice {} deletes the hand route: {sel:?}", a["rip_up_args"]);
    }
}

/// Board X of Pass 34 (/P, /P2 share R1/R2, both cross /Q: tight) plus a
/// mounting hole far away that a later tool call moves.
fn board_x(hole_x: f64) -> String {
    [
        HEAD2.to_string(),
        part2("R1", 5.0, 5.0, &["/P", "/P2"]),
        part2("R2", 25.0, 25.0, &["/P", "/P2"]),
        part2("R3", 5.0, 27.0, &["/Q"]),
        part2("R4", 25.0, 3.0, &["/Q"]),
        format!("(footprint \"H\" (layer \"F.Cu\") (at {hole_x} 38) (property \"Reference\" \"H1\") (pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\")))"),
    ]
    .join(" ")
        + ")"
}

/// R3. The ladder after the neighbours rung is offered: an unrelated,
/// logged board edit (as any board tool logs it) before the grouped pass is
/// run must not skip the rung. Also: a repeated pre-check is identical.
#[tokio::test]
async fn r3_an_unrelated_edit_does_not_skip_the_neighbours_rung() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    std::fs::write(&board, board_x(2.0)).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    let p0 = call(&h, 1, "check_routability", args.clone()).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain", "{}", p0["tiebreak"]);
    log_event(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    let p1b = call(&h, 3, "check_routability", args.clone()).await;
    assert_eq!(p1b["tiebreak"], p1["tiebreak"], "a repeated pre-check gives the same tiebreak");
    assert_eq!(p1b["needs_action"], p1["needs_action"]);
    // An unrelated edit, logged as a tool event (set_component_placements
    // of H1), before the tiebreak is run.
    std::fs::write(&board, board_x(3.0)).unwrap();
    log_event(&board, "tool", &[], &[], Some("set_component_placements"));
    let p2 = call(&h, 4, "check_routability", args.clone()).await;
    assert_eq!(p2["verdict"], "tight");
    assert!(
        p2["tiebreak"]["kind"] == "neighbours" || action(&p2, "route_with_neighbours").is_some(),
        "the neighbours rung was offered and never run, yet after an unrelated edit: tiebreak {} exhausted {} recommendation {}",
        p2["tiebreak"],
        p2["tiebreak_exhausted"],
        p2["recommendation"]
    );
}

/// R4. Following the neighbours tiebreak step by step: the rip-up first
/// (a logged rip_up event), then a pre-check before the export (an AI that
/// re-checks after each write). The rung must still be the one to run.
#[tokio::test]
async fn r4_a_precheck_between_the_rip_up_and_the_export_keeps_the_rung() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    // /P2 has unlocked copper the rip-up takes.
    let with = |cu: bool| {
        let b = board_x(2.0);
        let extra = if cu { seg2(9, (5.0, 7.0), (12.0, 7.0), "/P2", false, 0.25) } else { String::new() };
        format!("{} {extra})", &b[..b.len() - 1])
    };
    std::fs::write(&board, with(true)).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_event(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    std::fs::write(&board, with(false)).unwrap();
    log_event(&board, "rip_up", &["/P", "/P2"], &[], None);
    let p2 = call(&h, 3, "check_routability", args).await;
    assert!(
        p2["tiebreak"]["kind"] == "neighbours" || p2["tiebreak_exhausted"].is_null(),
        "after the rung's own rip-up: tiebreak {} exhausted {}",
        p2["tiebreak"],
        p2["tiebreak_exhausted"]
    );
}


/// R6. The neighbours rung is followed (rip-up, import that leaves the
/// nets open) and then undone with restore_checkpoint back to the state of
/// the pre-check that offered it, i.e. after the plain pass. The plain pass
/// was tried from this very state; it must not come back.
#[tokio::test]
async fn r6_a_restore_after_the_neighbours_rung_does_not_bring_back_the_plain_pass() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    let with = |cu: bool| {
        let b = board_x(2.0);
        let extra = if cu { seg2(9, (5.0, 7.0), (12.0, 7.0), "/P2", false, 0.25) } else { String::new() };
        format!("{} {extra})", &b[..b.len() - 1])
    };
    std::fs::write(&board, with(true)).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    let p0 = call(&h, 1, "check_routability", args.clone()).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain");
    log_event(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    // Follow it: rip-up, then an import that routes /Q partly (another board state) and leaves all open.
    std::fs::write(&board, with(false)).unwrap();
    log_event(&board, "rip_up", &["/P", "/P2"], &[], None);
    let routed = with(false).replace("(gr_rect", &format!("{} (gr_rect", seg2(20, (5.0, 27.0), (9.0, 27.0), "/Q", false, 0.25)));
    std::fs::write(&board, &routed).unwrap();
    log_event(&board, "import", &["/Q"], &["/P", "/P2", "/Q"], None);
    // Undo back to the pre-check that offered the neighbours rung.
    std::fs::write(&board, with(true)).unwrap();
    log_event(&board, "tool", &[], &[], Some("restore_checkpoint"));
    let p2 = call(&h, 3, "check_routability", args).await;
    eprintln!("R6 source {} tiebreak {} exhausted {} rec {}", p2["rip_up_state"]["source"], p2["tiebreak"], p2["tiebreak_exhausted"], p2["recommendation"]);
    assert_ne!(p2["tiebreak"]["kind"], "plain", "the plain pass tried from this state is offered again: {}", p2["tiebreak"]);
}

/// R7. route_power_by_hand's neck_down: the width comes from the
/// .kicad_dru minimum (max of class and dru), so a neck to the pad's width
/// is under the board's own track_width minimum: route_path's DRC gate
/// refuses it (track_width error), unless a custom neck rule exists.
#[tokio::test]
async fn r7_the_neck_down_hint_stays_within_the_boards_width_rule() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("N.kicad_pcb");
    let narrow = |r: &str, x: f64| format!("(footprint \"P\" (layer \"F.Cu\") (at {x} 10) (property \"Reference\" \"{r}\") (pad \"1\" smd rect (at 0 0) (size 0.3 1.0) (layers \"F.Cu\") (net \"+5V\")))");
    std::fs::write(&board, format!("{HEAD2} {} {})", narrow("U1", 5.0), narrow("U2", 25.0))).unwrap();
    std::fs::write(dir.path().join("N.kicad_dru"), "(version 1)\n(rule \"intent: width +5V\"\n  (condition \"A.NetName == '+5V'\")\n  (constraint track_width (min 0.5mm)))\n").unwrap();
    std::fs::write(dir.path().join("N.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_event(&board, "import", &[], &["+5V"], None);
    let p = call(&h, 2, "check_routability", args).await;
    let power = action(&p, "route_power_by_hand").unwrap_or_else(|| panic!("{}", p["needs_action"]));
    let row = &power["airwires"][0];
    eprintln!("R7 row {row}");
    let neck = row["neck_down"]["to_mm"].as_f64().unwrap();
    assert!(neck >= 0.5 - 1e-9, "neck to {neck} mm is under the board's 0.5 mm track_width rule for +5V: {row}");
    // Agreed row 5: no legal neck here; the row says so and names both remedies.
    assert_eq!(row["neck_down"]["possible"], false, "{row}");
    assert_eq!(row["neck_down"]["remedies"].as_array().map(|a| a.len()), Some(2), "{row}");
    assert!(row["neck_down"]["governing_min"]["from"].as_str().unwrap().contains("intent: width +5V"), "{row}");
}

// ── Fable's tests from the decision consult 2026-11-28 ──

/// D1. After the ladder is exhausted, the advice says "move a part". The
/// part that carries the open nets is moved (a logged tool event): the job
/// is another one now, so "the same job gives the same result" no longer
/// holds. Reports what the next pre-check says.
#[tokio::test]
async fn d1_after_exhaustion_a_moved_part_of_the_open_nets() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    std::fs::write(&board, board_x(2.0)).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    let p0 = call(&h, 1, "check_routability", args.clone()).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain");
    log_event(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    log_event(&board, "rip_up", &["/P", "/P2"], &[], None);
    log_event(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p2 = call(&h, 3, "check_routability", args.clone()).await;
    eprintln!("D1 p2 tiebreak {} exhausted {}", p2["tiebreak"], p2["tiebreak_exhausted"]["tried"]);
    assert!(p2["tiebreak"].is_null() && !p2["tiebreak_exhausted"].is_null(), "expected exhausted at p2");
    // Follow `next`: move a part of the open nets (R2: /P, /P2) well away.
    let moved = board_x(2.0).replace("(at 25 25)", "(at 15 30)");
    assert_ne!(moved, board_x(2.0));
    std::fs::write(&board, &moved).unwrap();
    log_event(&board, "tool", &[], &[], Some("set_component_placements"));
    let p3 = call(&h, 4, "check_routability", args.clone()).await;
    eprintln!("D1 p3 verdict {} source {} tiebreak {} exhausted {} rec {}", p3["verdict"], p3["rip_up_state"]["source"], p3["tiebreak"], p3["tiebreak_exhausted"], p3["recommendation"]);
    assert!(p3["tiebreak_exhausted"].is_null(), "after the advised part move the ladder is still 'exhausted' for a job that was never run: {}", p3["tiebreak_exhausted"]);
}

/// D2. The same, with an unlogged edit (a hand move in KiCad): the stale
/// path. Reports only.
#[tokio::test]
async fn d2_after_exhaustion_an_unlogged_move() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("X.kicad_pcb");
    std::fs::write(&board, board_x(2.0)).unwrap();
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let h = handler().await;
    let args = json!({"board": board, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log_event(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    call(&h, 2, "check_routability", args.clone()).await;
    log_event(&board, "rip_up", &["/P", "/P2"], &[], None);
    log_event(&board, "import", &[], &["/P", "/P2", "/Q"], None);
    let p2 = call(&h, 3, "check_routability", args.clone()).await;
    assert!(!p2["tiebreak_exhausted"].is_null());
    std::fs::write(&board, board_x(3.0)).unwrap(); // only the far mounting hole moves, unlogged
    let p3 = call(&h, 4, "check_routability", args.clone()).await;
    eprintln!("D2 p3 source {} tiebreak {} exhausted {}", p3["rip_up_state"]["source"], p3["tiebreak"], p3["tiebreak_exhausted"]);
    assert!(p3["tiebreak"].is_null(), "an unlogged, unrelated edit (a mounting hole 1 mm) brings a tried tiebreak back: {}", p3["tiebreak"]);
}
