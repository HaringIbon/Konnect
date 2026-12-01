//! Pass 34 final check (2026-12-01): the checker's ladder chains f1–f6
//! (`reviews/pass34-final-artefacts/tree/.../final34_tests.rs`), kept as
//! regression tests for N1/N2, and the fix round's tests for N1–N5.
//!
//! The tiebreak ladder followed through the
//! served `check_routability`, rung by rung, until the pre-check says stop.
//! The board tools that need KiCad (rip_up_nets, apply_specctra_ses,
//! refill_zones, restore_checkpoint) are simulated as the reviewer's tests do:
//! the board file is edited as the tool would leave it and the route-log event
//! the tool writes is appended. Every pre-check asserts that the rung it offers
//! (kind, nets, rip set) was not already run and left open from a board with
//! the same basis (`ladder::basis`, the copper and pad places of its nets).
//!
//! Variants (each a separate test):
//! - plain flow (import, then pre-check);
//! - build.py's flow: import, refill_zones (a logged edit that changes the
//!   board hash, not the rung's nets), then pre-check;
//! - the WORKFLOW undo recipe: a pre-check after the rip-up (review R4), the
//!   import, a pre-check, then restore_checkpoint to before the rung (review R6);
//! - both.

use crate::tools::pass32_tests::{call, handler};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const HEAD2: &str = "(kicad_pcb (version 20260206) (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal)) (gr_rect (start 0 0) (end 30 40) (layer \"Edge.Cuts\"))";

fn part2(r: &str, x: f64, y: f64, nets: &[&str]) -> String {
    let pads: String = nets.iter().enumerate().map(|(i, n)| format!("(pad \"{}\" smd rect (at 0 {}) (size 0.8 0.8) (layers \"F.Cu\") (net \"{n}\"))", i + 1, 2 * i)).collect::<Vec<_>>().join(" ");
    format!("(footprint \"P\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") {pads})")
}

#[derive(Clone)]
struct Item {
    #[allow(dead_code)]
    id: u32,
    net: String,
    text: String,
    locked: bool,
}

/// The board as the simulated tools edit it: board X of Pass 34 (/P, /P2
/// share R1/R2 and both cross /Q: tight), copper items, and a far mounting
/// hole H1 whose position stands for edits outside the rung's nets (a zone
/// refill, an unrelated part move).
#[derive(Clone)]
struct Board {
    items: Vec<Item>,
    hole_x: f64,
    next: u32,
}

impl Board {
    fn new() -> Self {
        // /P2 has unlocked autorouted copper the neighbours rip-up takes.
        let mut b = Board { items: Vec::new(), hole_x: 2.0, next: 100 };
        b.add("/P2", (5.0, 7.0), (12.0, 7.0), false);
        b
    }
    fn add(&mut self, net: &str, (x1, y1): (f64, f64), (x2, y2): (f64, f64), locked: bool) {
        let id = self.next;
        self.next += 1;
        let text = format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width 0.25) {}(layer \"F.Cu\") (net \"{net}\") (uuid \"00000000-0000-4000-8000-{id:012}\"))", if locked { "(locked yes) " } else { "" });
        self.items.push(Item { id, net: net.to_string(), text, locked });
    }
    fn text(&self) -> String {
        let mut parts = vec![
            HEAD2.to_string(),
            part2("R1", 5.0, 5.0, &["/P", "/P2"]),
            part2("R2", 25.0, 25.0, &["/P", "/P2"]),
            part2("R3", 5.0, 27.0, &["/Q"]),
            part2("R4", 25.0, 3.0, &["/Q"]),
            format!("(footprint \"H\" (layer \"F.Cu\") (at {} 38) (property \"Reference\" \"H1\") (pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\")))", self.hole_x),
        ];
        parts.extend(self.items.iter().map(|i| i.text.clone()));
        parts.join(" ") + ")"
    }
    fn write(&self, path: &Path) {
        std::fs::write(path, self.text()).unwrap();
    }
}

/// The route-log event the simulated tool writes. An import records what
/// `apply_specctra_ses` records since the fix for N1: each offered rung's
/// basis on the board it left (`ladder::import_end_bases`).
fn log(board: &Path, kind: &str, tool: Option<&str>, nets: &[String], open: &[String]) {
    use crate::tools::route_log::{append, read, sha256_hex, Event};
    let text = std::fs::read_to_string(board).unwrap();
    let rung_end_bases = if kind == "import" { crate::tools::routability::ladder::import_end_bases(&read(board), &text) } else { Default::default() };
    append(board, Event { kind: kind.into(), tool: tool.map(str::to_string), nets: nets.to_vec(), open_nets: open.to_vec(), board_sha256: Some(sha256_hex(&text)), rung_end_bases, ..Event::default() }).unwrap();
}

fn basis_now(board: &Path, kind: &str, nets: &[String], rip: &[String]) -> String {
    let tree = konnect_sexp::parse_sexp(&std::fs::read_to_string(board).unwrap()).unwrap();
    let model = crate::tools::routability::BoardModel::read_with_intent(&tree, &Default::default());
    crate::tools::routability::ladder::basis(&model, &crate::tools::routability::ladder::basis_nets(kind, nets, rip))
}

fn strs(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v.as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
    out.sort();
    out
}

type Rung = (String, Vec<String>, Vec<String>);

fn rung_of(tb: &Value) -> Rung {
    let kind = tb["kind"].as_str().unwrap_or("plain").to_string();
    let rip = if kind == "neighbours" { strs(&tb["rip_up"]["args"]["nets"]) } else { Vec::new() };
    (kind, strs(&tb["nets"]), rip)
}

struct Run {
    transcript: Vec<String>,
    violations: Vec<String>,
    stopped: bool,
}

/// Follow the pre-check's tiebreak until it is null, at most 12 pre-checks.
async fn follow(refill_between: bool, undo_recipe: bool, import_stub: bool) -> Run {
    follow_v(refill_between, undo_recipe, import_stub, false).await
}

/// `vary`: the import's stub differs per run (Freerouting's run-to-run variation on the module before Pass 33's canonical DSN).
async fn follow_v(refill_between: bool, undo_recipe: bool, import_stub: bool, vary: bool) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let mut board = Board::new();
    board.write(&path);
    let h = handler().await;
    let args = json!({"board": path, "airwires": "mst"});
    let mut tried: BTreeMap<Rung, BTreeSet<String>> = BTreeMap::new();
    let mut run = Run { transcript: Vec::new(), violations: Vec::new(), stopped: false };
    let mut id = 0u64;
    let mut checks = 0;
    // One pre-check, judged; returns it.
    macro_rules! precheck {
        ($tag:expr) => {{
            id += 1;
            checks += 1;
            let p = call(&h, id, "check_routability", args.clone()).await;
            let tb = &p["tiebreak"];
            let line = format!("{:>2} {:<22} {} tiebreak {} exhausted {} released {}", checks, $tag, p["verdict"], if tb.is_null() { "null".to_string() } else { format!("{:?} in_progress {}", rung_of(tb), tb["in_progress"]) }, !p["tiebreak_exhausted"].is_null(), p["rip_up_state"]["ladder"]["released"]);
            run.transcript.push(line);
            if !tb.is_null() {
                let r = rung_of(tb);
                let b = basis_now(&path, &r.0, &r.1, &r.2);
                if tried.get(&r).is_some_and(|s| s.contains(&b)) && tb["in_progress"] != true {
                    run.violations.push(format!("pre-check {} ({}) offers {:?} again on basis {b}, which it was run from or left with its nets open", checks, $tag, r));
                }
            }
            p
        }};
    }
    precheck!("start");
    // Make the first plain rung run: an import before any pre-check is the
    // whole-board pass that left them open.
    log(&path, "import", None, &[], &["/P".into(), "/P2".into(), "/Q".into()]);
    if refill_between {
        board.hole_x += 0.5;
        board.write(&path);
        log(&path, "tool", Some("refill_zones"), &[], &[]);
    }
    let mut p = precheck!("after whole-board pass");
    while checks < 12 {
        let tb = p["tiebreak"].clone();
        if tb.is_null() {
            run.stopped = true;
            break;
        }
        let r = rung_of(&tb);
        let before = board.clone();
        let start = basis_now(&path, &r.0, &r.1, &r.2);
        if r.0 == "neighbours" && tb["in_progress"] != true {
            // rip_up_nets with tiebreak.rip_up.args.
            let include_locked = tb["rip_up"]["args"]["include_locked"].as_bool().unwrap_or(false);
            let rip: BTreeSet<String> = r.2.iter().cloned().collect();
            let ripped: BTreeSet<String> = board.items.iter().filter(|i| rip.contains(&i.net) && (include_locked || !i.locked)).map(|i| i.net.clone()).collect();
            board.items.retain(|i| !(rip.contains(&i.net) && (include_locked || !i.locked)));
            board.write(&path);
            if !ripped.is_empty() {
                log(&path, "rip_up", None, &ripped.into_iter().collect::<Vec<_>>(), &[]);
            }
            if undo_recipe {
                let pm = precheck!("after the rip-up");
                assert!(pm["tiebreak"]["in_progress"] == true, "after the rung's own rip-up the rung must be in progress: {}", pm["tiebreak"]);
            }
        }
        // export / route / apply_specctra_ses of the group: it leaves every
        // net open; with `import_stub` it routes a stub of the first net.
        let mut imported = Vec::new();
        if import_stub {
            let net = r.1[0].clone();
            let (a, b) = match net.as_str() {
                // Freerouting is deterministic for one job: the same stub.
                "/Q" => ((5.0, 27.0), (7.0 + if vary { checks as f64 * 0.1 } else { 0.0 }, 27.0)),
                _ => ((5.0, 5.0), (7.0 + if vary { checks as f64 * 0.1 } else { 0.0 }, 5.0)),
            };
            if !board.items.iter().any(|i| i.net == net && i.text.contains(&format!("(start {} {}) (end {} {})", a.0, a.1, b.0, b.1))) {
                board.add(&net, a, b, false);
            }
            imported.push(net);
        }
        board.write(&path);
        log(&path, "import", None, &imported, &r.1);
        let end = basis_now(&path, &r.0, &r.1, &r.2);
        tried.entry(r.clone()).or_default().extend([start, end]);
        if refill_between {
            board.hole_x += 0.5;
            board.write(&path);
            log(&path, "tool", Some("refill_zones"), &[], &[]);
        }
        p = precheck!("after the rung's import");
        if undo_recipe && !p["tiebreak"].is_null() {
            // restore_checkpoint to before the rung (a logged tool event).
            board = Board { next: board.next, ..before };
            board.write(&path);
            log(&path, "tool", Some("restore_checkpoint"), &[], &[]);
            p = precheck!("after the restore");
        }
    }
    run
}

fn report(name: &str, run: &Run) {
    eprintln!("── {name}\n{}\nviolations: {:#?}\nstopped: {}", run.transcript.join("\n"), run.violations, run.stopped);
}

#[tokio::test]
async fn f1_the_ladder_followed_plainly_stops_without_repeats() {
    let run = follow(false, false, false).await;
    report("f1 plain flow", &run);
    assert!(run.violations.is_empty() && run.stopped);
}

#[tokio::test]
async fn f2_build_py_flow_refill_after_each_import() {
    let run = follow(true, false, true).await;
    report("f2 build.py flow (import routes a stub, refill_zones before the pre-check)", &run);
    assert!(run.violations.is_empty() && run.stopped);
}

#[tokio::test]
async fn f3_undo_recipe_precheck_after_rip_and_restore_after_each_failed_rung() {
    let run = follow(false, true, false).await;
    report("f3 undo recipe", &run);
    assert!(run.violations.is_empty() && run.stopped);
}

#[tokio::test]
async fn f4_build_py_flow_and_undo_recipe() {
    let run = follow(true, true, true).await;
    report("f4 both", &run);
    assert!(run.violations.is_empty() && run.stopped);
}

#[tokio::test]
async fn f6_build_py_flow_with_a_router_that_varies_run_to_run() {
    let run = follow_v(true, false, true, true).await;
    report("f6 build.py flow, the import's stub varies per run", &run);
    assert!(run.violations.is_empty() && run.stopped);
}

#[tokio::test]
async fn f5_refill_only_no_stub() {
    let run = follow(true, false, false).await;
    report("f5 refill, import routes nothing", &run);
    assert!(run.violations.is_empty() && run.stopped);
}

// ── Fix round (2026-12-01) ──

/// The ladder memory's JSON in a pre-check reply.
fn ladder_of(p: &Value) -> &Value {
    &p["rip_up_state"]["ladder"]
}

fn tried_kinds(p: &Value) -> Vec<String> {
    ladder_of(p)["tried"].as_array().into_iter().flatten().filter_map(|t| t["kind"].as_str().map(str::to_string)).collect()
}

/// N2. The undo recipe on the neighbours rung: a pre-check after its own
/// rip-up (it re-offers the rung in progress, on the ripped board), a second
/// one (still in progress), the import that leaves the nets open, then
/// `restore_checkpoint` to the board the rung started from. The rung was run
/// from that very board: its record must hold, with no "changed" reason.
/// Before the fix the in-progress re-offer replaced the start basis, so the
/// restore released the record (false reason) and offered the rung again.
#[tokio::test]
async fn n2_a_restore_to_the_rungs_start_board_keeps_its_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let mut board = Board::new();
    board.write(&path);
    let h = handler().await;
    let args = json!({"board": path, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    // The plain whole-board pass left them open; there the neighbours rung is offered.
    log(&path, "import", None, &[], &["/P".into(), "/P2".into(), "/Q".into()]);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    let start = board.clone();
    // Its rip-up (the /P2 copper), then two pre-checks: both in progress, nothing released.
    board.items.retain(|i| i.net != "/P2");
    board.write(&path);
    log(&path, "rip_up", None, &["/P2".into()], &[]);
    for id in [3, 4] {
        let p = call(&h, id, "check_routability", args.clone()).await;
        assert_eq!(p["tiebreak"]["kind"], "neighbours", "{}", p["tiebreak"]);
        assert_eq!(p["tiebreak"]["in_progress"], true, "pre-check {id} after the rung's rip-up: {}", p["tiebreak"]);
        assert_eq!(ladder_of(&p)["released"], json!([]), "the rung's own rip-up releases nothing: {}", ladder_of(&p));
    }
    // The import leaves the nets open, then the restore to the start board.
    log(&path, "import", None, &[], &["/P".into(), "/P2".into()]);
    start.write(&path);
    log(&path, "tool", Some("restore_checkpoint"), &[], &[]);
    let p = call(&h, 5, "check_routability", args.clone()).await;
    assert_eq!(ladder_of(&p)["released"], json!([]), "the board is the rung's own start board: {}", ladder_of(&p));
    assert!(tried_kinds(&p).contains(&"neighbours".to_string()), "the neighbours record holds: {}", ladder_of(&p));
    assert_ne!(p["tiebreak"]["kind"], "neighbours", "the rung is not offered again on its start board: {}", p["tiebreak"]);
}

/// N1. What `apply_specctra_ses` records in the import event: every rung a
/// pre-check offered, with its basis on the board the import left. The
/// basis is the copper the router places (tracks, vias) and the pads'
/// places, not a zone's fill: `refill_zones` between the import and the
/// next pre-check leaves it unchanged, a new track on a rung's net does not.
#[test]
fn n1_the_import_records_each_offered_rungs_end_basis_and_a_refill_does_not_change_it() {
    use crate::tools::route_log::{Event, RungRecord};
    use crate::tools::routability::ladder;
    let mut board = Board::new();
    let zone = |filled: bool| {
        format!(
            "(zone (net \"/Q\") (layer \"F.Cu\") (uuid \"00000000-0000-4000-8000-0000000000aa\") (polygon (pts (xy 1 30) (xy 29 30) (xy 29 39) (xy 1 39))){})",
            if filled { " (filled_polygon (layer \"F.Cu\") (pts (xy 1.2 30.2) (xy 28.8 30.2) (xy 28.8 38.8) (xy 1.2 38.8)))" } else { "" }
        )
    };
    let with_zone = |b: &Board, filled: bool| {
        let t = b.text();
        format!("{} {})", &t[..t.len() - 1], zone(filled))
    };
    let rung = |kind: &str, nets: &[&str], rip: &[&str]| RungRecord { kind: kind.into(), nets: nets.iter().map(|s| s.to_string()).collect(), rip: rip.iter().map(|s| s.to_string()).collect(), basis: "start".into(), rip_needed: false };
    let events = vec![
        Event { kind: "precheck".into(), rungs_offered: vec![rung("plain", &["/P", "/P2", "/Q"], &[])], ..Event::default() },
        Event { kind: "import".into(), ..Event::default() },
        Event { kind: "precheck".into(), rungs_offered: vec![rung("neighbours", &["/P", "/P2"], &["/P", "/P2"])], ..Event::default() },
    ];
    let unfilled = ladder::import_end_bases(&events, &with_zone(&board, false));
    let keys: Vec<&String> = unfilled.keys().collect();
    assert_eq!(keys, vec!["neighbours|/P,/P2|/P,/P2", "plain|/P,/P2,/Q|"], "every rung the log offered, the earlier run's too");
    let model = |text: &str| crate::tools::routability::BoardModel::read_with_intent(&konnect_sexp::parse_sexp(text).unwrap(), &Default::default());
    let m = model(&with_zone(&board, false));
    assert_eq!(unfilled["plain|/P,/P2,/Q|"], ladder::basis(&m, &ladder::basis_nets("plain", &["/P".into(), "/P2".into(), "/Q".into()], &[])), "the basis on the board the import left");
    // refill_zones: the fill changes, the basis does not.
    assert_eq!(ladder::import_end_bases(&events, &with_zone(&board, true)), unfilled, "a zone refill does not change a rung's basis");
    // A track on /Q (the plain rung's net, not the neighbours rung's).
    board.add("/Q", (5.0, 27.0), (9.0, 27.0), false);
    let routed = ladder::import_end_bases(&events, &with_zone(&board, true));
    assert_ne!(routed["plain|/P,/P2,/Q|"], unfilled["plain|/P,/P2,/Q|"], "routed copper changes the plain rung's basis");
    assert_eq!(routed["neighbours|/P,/P2|/P,/P2"], unfilled["neighbours|/P,/P2|/P,/P2"], "and not the basis of a rung without /Q");
    // A board after the import that cannot be read records nothing (the
    // memory then falls back to the first pre-check with the import's hash).
    assert!(ladder::import_end_bases(&events, "(kicad_pcb").is_empty());
}

/// N4. A caller without a route log (it cannot be written beside the
/// board) keeps the ladder memory through `previous_state`: the reply's
/// `rip_up_state` passed back after following the tiebreak. Chained: the
/// plain rung is followed (the router routes nothing), the pre-check says
/// stop (`tiebreak_exhausted`) and keeps saying it on an echo; a moved part
/// of those nets makes another job, offered once, then stop again. Before
/// the fix `previous_state.ladder` was never read: the same plain pass was
/// offered after every run.
#[tokio::test]
async fn n4_previous_state_keeps_the_ladder_without_a_route_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    // `.konnect` is a file: the route log cannot be written.
    std::fs::write(dir.path().join(".konnect"), "not a directory").unwrap();
    let board = Board::new();
    board.write(&path);
    let h = handler().await;
    let check = |id: u64, prev: Option<&Value>| {
        let mut args = json!({"board": path, "airwires": "mst"});
        if let Some(p) = prev {
            args["previous_state"] = p["rip_up_state"].clone();
        }
        let h = &h;
        async move { call(h, id, "check_routability", args).await }
    };
    let p0 = check(1, None).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain", "{}", p0["tiebreak"]);
    assert!(p0["rip_up_state"]["log_note"].as_str().is_some_and(|n| n.contains("pass previous_state")), "{}", p0["rip_up_state"]);
    assert_eq!(ladder_of(&p0)["offered"][0]["kind"], "plain", "the reply carries the rung it offers, with its basis: {}", ladder_of(&p0));
    // A previous_state that says nothing was rerouted: the rung is not run.
    let mut not_run = p0.clone();
    not_run["rip_up_state"]["rerouted"] = json!(false);
    let pn = check(2, Some(&not_run)).await;
    assert_eq!(pn["tiebreak"]["kind"], "plain", "rerouted false: not run, offered again: {}", pn["tiebreak"]);
    // Followed: the plain pass ran and routed nothing.
    let p1 = check(3, Some(&p0)).await;
    assert!(p1["tiebreak"].is_null(), "the plain pass ran from this board: {}", p1["tiebreak"]);
    assert_eq!(p1["tiebreak_exhausted"]["tried"][0]["kind"], "plain", "{}", p1["tiebreak_exhausted"]);
    assert!(ladder_of(&p1)["tried"][0]["bases"].as_array().is_some_and(|b| !b.is_empty()), "the record carries its bases: {}", ladder_of(&p1));
    // Echoed again, nothing changed: still stop.
    let p2 = check(4, Some(&p1)).await;
    assert!(p2["tiebreak"].is_null() && !p2["tiebreak_exhausted"].is_null(), "{} {}", p2["tiebreak"], p2["tiebreak_exhausted"]);
    // A part of those nets moved (R2): another job, offered once.
    std::fs::write(&path, board.text().replacen("(at 25 25)", "(at 24 25)", 1)).unwrap();
    let p3 = check(5, Some(&p2)).await;
    assert_eq!(p3["tiebreak"]["kind"], "plain", "a moved part releases the record: {}", p3["tiebreak"]);
    assert_eq!(ladder_of(&p3)["released"].as_array().map(Vec::len), Some(1), "{}", ladder_of(&p3));
    // Followed again: stop.
    let p4 = check(6, Some(&p3)).await;
    assert!(p4["tiebreak"].is_null() && !p4["tiebreak_exhausted"].is_null(), "{} {}", p4["tiebreak"], p4["tiebreak_exhausted"]);
}
