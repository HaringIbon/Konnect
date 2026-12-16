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
    let text = std::fs::read_to_string(board).unwrap();
    log_with_before(board, kind, tool, nets, open, &text);
}

/// As `log`; an import also records what `apply_specctra_ses` records on
/// the board before it (`before`: the file before the import's edit;
/// re-check RN1, `ladder::import_before_bases`).
fn log_with_before(board: &Path, kind: &str, tool: Option<&str>, nets: &[String], open: &[String], before: &str) {
    use crate::tools::route_log::{append, read, sha256_hex, Event};
    use crate::tools::routability::ladder;
    let text = std::fs::read_to_string(board).unwrap();
    let (rung_end_bases, rung_before_bases, rip_copper) = if kind == "import" { (ladder::import_end_bases(&read(board), &text), ladder::import_before_bases(&read(board), before), ladder::import_rip_copper(&read(board), before)) } else { Default::default() };
    append(board, Event { kind: kind.into(), tool: tool.map(str::to_string), nets: nets.to_vec(), open_nets: open.to_vec(), board_sha256: Some(sha256_hex(&text)), rung_end_bases, rung_before_bases, rip_copper, ..Event::default() }).unwrap();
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
        let before_import = std::fs::read_to_string(&path).unwrap();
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
        log_with_before(&path, "import", None, &imported, &r.1, &before_import);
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
    let rung = |kind: &str, nets: &[&str], rip: &[&str]| RungRecord { kind: kind.into(), nets: nets.iter().map(|s| s.to_string()).collect(), rip: rip.iter().map(|s| s.to_string()).collect(), basis: "start".into(), rip_needed: false, order_seed: 0 };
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
    // `ran`: the caller ran the tiebreak it was given (re-check RN2: it says
    // so with rerouted: true; an unchanged echo means nothing ran).
    let check = |id: u64, prev: Option<&Value>, ran: bool| {
        let mut args = json!({"board": path, "airwires": "mst"});
        if let Some(p) = prev {
            args["previous_state"] = p["rip_up_state"].clone();
            if ran {
                args["previous_state"]["rerouted"] = json!(true);
            }
        }
        let h = &h;
        async move { call(h, id, "check_routability", args).await }
    };
    let p0 = check(1, None, false).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain", "{}", p0["tiebreak"]);
    assert!(p0["rip_up_state"]["log_note"].as_str().is_some_and(|n| n.contains("pass previous_state")), "{}", p0["rip_up_state"]);
    assert_eq!(ladder_of(&p0)["offered"][0]["kind"], "plain", "the reply carries the rung it offers, with its basis: {}", ladder_of(&p0));
    // A previous_state that says nothing was rerouted: the rung is not run.
    let mut not_run = p0.clone();
    not_run["rip_up_state"]["rerouted"] = json!(false);
    let pn = check(2, Some(&not_run), false).await;
    assert_eq!(pn["tiebreak"]["kind"], "plain", "rerouted false: not run, offered again: {}", pn["tiebreak"]);
    // RN2: the reply echoed unchanged (a plain re-check): not run either.
    let pe = check(2, Some(&p0), false).await;
    assert_eq!(pe["tiebreak"]["kind"], "plain", "an unchanged echo: not run, offered again: {}", pe["tiebreak"]);
    assert!(pe["tiebreak_exhausted"].is_null(), "an unchanged echo must not exhaust a rung that never ran: {}", pe["tiebreak_exhausted"]);
    // Followed: the plain pass ran and routed nothing.
    let p1 = check(3, Some(&p0), true).await;
    assert!(p1["tiebreak"].is_null(), "the plain pass ran from this board: {}", p1["tiebreak"]);
    assert_eq!(p1["tiebreak_exhausted"]["tried"][0]["kind"], "plain", "{}", p1["tiebreak_exhausted"]);
    assert!(ladder_of(&p1)["tried"][0]["bases"].as_array().is_some_and(|b| !b.is_empty()), "the record carries its bases: {}", ladder_of(&p1));
    // Echoed again, nothing changed: still stop.
    let p2 = check(4, Some(&p1), false).await;
    assert!(p2["tiebreak"].is_null() && !p2["tiebreak_exhausted"].is_null(), "{} {}", p2["tiebreak"], p2["tiebreak_exhausted"]);
    // A part of those nets moved (R2): another job, offered once.
    std::fs::write(&path, board.text().replacen("(at 25 25)", "(at 24 25)", 1)).unwrap();
    let p3 = check(5, Some(&p2), false).await;
    assert_eq!(p3["tiebreak"]["kind"], "plain", "a moved part releases the record: {}", p3["tiebreak"]);
    assert_eq!(ladder_of(&p3)["released"].as_array().map(Vec::len), Some(1), "{}", ladder_of(&p3));
    // Followed again: stop.
    let p4 = check(6, Some(&p3), true).await;
    assert!(p4["tiebreak"].is_null() && !p4["tiebreak_exhausted"].is_null(), "{} {}", p4["tiebreak"], p4["tiebreak_exhausted"]);
}

// ── N3: the DRC condition reader against KiCad's grammar and kicad-cli ──

/// The final check's kicad-cli variants (`reviews/pass34-final-artefacts/
/// scripts/l5_order.py`, verdicts in `offline/l5/kicad.json`): a via 0.35 mm
/// (hole edge to hole edge) from an NPTH; the rules in file order and the
/// Board Setup `min_hole_to_hole`. Per variant: whether KiCad 10.0.8 flags
/// the via, and the minimum Konnect must read.
fn l5_variants() -> Vec<(&'static str, Vec<String>, f64, bool, f64)> {
    let gen = r#"(rule "general 0.45" (constraint hole_to_hole (min 0.45mm)))"#.to_string();
    let vv = r#"(rule "via/via 0.2" (condition "A.Type == 'Via' && B.Type == 'Via'") (constraint hole_to_hole (min 0.2mm)))"#.to_string();
    let vp = |v: f64| format!(r#"(rule "via/pad {v}" (condition "A.Type == 'Via' && B.Type == 'Pad' || A.Type == 'Pad' && B.Type == 'Via'") (constraint hole_to_hole (min {v}mm)))"#);
    let va = |v: f64| format!(r#"(rule "va {v}" (condition "A.Type == 'Via' && B.Type == 'Pad'") (constraint hole_to_hole (min {v}mm)))"#);
    let net = r#"(rule "GND 0.45" (condition "A.NetName == 'GND' || B.NetName == 'GND'") (constraint hole_to_hole (min 0.45mm)))"#.to_string();
    vec![
        // (variant, rules, Board Setup, KiCad flags it, Konnect's minimum)
        ("v0_none_setup0.25", vec![], 0.25, false, 0.25),
        ("v1_general0.45", vec![gen.clone()], 0.25, true, 0.45),
        ("v2_general_then_viavia0.2", vec![gen.clone(), vv.clone()], 0.25, true, 0.45),
        ("v3_viapad0.3_then_general0.45", vec![vp(0.3), gen.clone()], 0.25, true, 0.45),
        // N3: the unparenthesised via/pad rule never matches a via/pad pair
        // (`||` binds tighter), so "general" governs; 5d83c4e read 0.3.
        ("v4_general0.45_then_viapad0.3", vec![gen.clone(), vp(0.3)], 0.25, true, 0.45),
        ("v5_viapad0.3_then_GNDnet0.45", vec![vp(0.3), net.clone()], 0.25, true, 0.45),
        // N3: Board Setup governs; 5d83c4e read the rule's 0.2.
        ("v6_viapad0.2_setup0.4", vec![vp(0.2)], 0.4, true, 0.4),
        ("v7_none_setup0.4", vec![], 0.4, true, 0.4),
        // N3: the rule does not match; 5d83c4e read 0.4 (KiCad: no violation).
        ("v8_viapad0.4_setup0.25", vec![vp(0.4)], 0.25, false, 0.25),
        ("v9_viapad0.3_typesonly_A_Via", vec![r#"(rule "A via 0.4" (condition "A.Type == 'Via'") (constraint hole_to_hole (min 0.4mm)))"#.into()], 0.25, true, 0.4),
        ("p1_A_via_B_pad_0.4", vec![va(0.4)], 0.25, true, 0.4),
        ("p2_A_pad_B_via_0.4", vec![r#"(rule "av 0.4" (condition "A.Type == 'Pad' && B.Type == 'Via'") (constraint hole_to_hole (min 0.4mm)))"#.into()], 0.25, true, 0.4),
        ("p3_parenthesised_both_0.4", vec![r#"(rule "both 0.4" (condition "(A.Type == 'Via' && B.Type == 'Pad') || (A.Type == 'Pad' && B.Type == 'Via')") (constraint hole_to_hole (min 0.4mm)))"#.into()], 0.25, true, 0.4),
        ("p4_unparenthesised_both_0.4", vec![vp(0.4)], 0.25, false, 0.25),
        ("p5_general0.45_then_A_via_B_pad_0.3", vec![gen.clone(), va(0.3)], 0.25, false, 0.3),
        ("p6_A_via_B_pad_0.2_setup0.4", vec![va(0.2)], 0.4, false, 0.2),
        ("p7_A_via_B_pad_0.3_then_GND0.45", vec![va(0.3), net], 0.25, true, 0.45),
        // `A.Type == 'Via' || A.Type == 'Track' && B.Type == 'Track'` is
        // `(… || …) && B.Type == 'Track'`: never a via/pad pair.
        ("p8_true_or_false_and_false", vec![r#"(rule "prec 0.4" (condition "A.Type == 'Via' || A.Type == 'Track' && B.Type == 'Track'") (constraint hole_to_hole (min 0.4mm)))"#.into()], 0.25, false, 0.25),
    ]
}

fn l5_project(dir: &Path, rules: &[String], setup: f64) -> std::path::PathBuf {
    let board = dir.join("o.kicad_pcb");
    std::fs::write(&board, concat!(
        "(kicad_pcb (version 20260206) (generator \"t\") (general (thickness 1.6))\n",
        " (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))\n",
        " (setup (pad_to_mask_clearance 0))\n",
        " (net 0 \"\") (net 1 \"GND\")\n",
        " (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\") (stroke (width 0.1) (type default)))\n",
        " (footprint \"H\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"H1\") (pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\" \"*.Mask\")))\n",
        " (via (at 11.0 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net 1))\n",
        ")\n"
    ))
    .unwrap();
    std::fs::write(dir.join("o.kicad_pro"), json!({"board": {"design_settings": {"rules": {"min_hole_to_hole": setup, "min_hole_clearance": 0.0, "min_clearance": 0.0}}}, "meta": {"filename": "o.kicad_pro", "version": 3}}).to_string()).unwrap();
    if !rules.is_empty() {
        std::fs::write(dir.join("o.kicad_dru"), format!("(version 1)\n{}\n", rules.join("\n"))).unwrap();
    }
    board
}

/// N3. The fan-out's hole gap on every kicad-cli variant: Konnect's minimum
/// is KiCad's governing one, so its via sites pass KiCad exactly when KiCad
/// passes them (the via sits at 0.35 mm: KiCad flags it iff the minimum is
/// above 0.35). At 5d83c4e (`&&` read tighter than `||`) v4, v6 and v8
/// disagreed with KiCad.
#[test]
fn n3_the_hole_gap_reader_agrees_with_kicad_on_every_oracle_variant() {
    for (name, rules, setup, flagged, want) in l5_variants() {
        let dir = tempfile::tempdir().unwrap();
        let board = l5_project(dir.path(), &rules, setup);
        let (min, from) = crate::tools::fanout::hole_rules_for_board(&board).unwrap_or_else(|| panic!("{name}: no minimum"));
        assert!((min - want).abs() < 1e-9, "{name}: Konnect reads {min} ({from}), KiCad's governing minimum is {want}");
        assert_eq!(min > 0.35 + 1e-9, flagged, "{name}: KiCad {} the via at 0.35 mm; Konnect reads {min} ({from})", if flagged { "flags" } else { "passes" });
    }
}

/// N3. `condition_decided` against KiCad 10.0.8's grammar
/// (`kicad-10-0-8-libeval-grammar-lemon`): precedence, parentheses, `!`,
/// non-associative comparisons, and what stays undecided.
#[test]
fn n3_conditions_are_read_with_kicads_precedence() {
    use crate::tools::fanout::condition_decided as d;
    // `||` binds tighter than `&&` (grammar.lemon: %left G_BOOL_AND before %left G_BOOL_OR).
    let unparen = "A.Type == 'Via' && B.Type == 'Pad' || A.Type == 'Pad' && B.Type == 'Via'";
    assert_eq!((d(unparen, "via", "pad"), d(unparen, "pad", "via")), (Some(false), Some(false)), "p4: never a via/pad pair");
    let paren = "(A.Type == 'Via' && B.Type == 'Pad') || (A.Type == 'Pad' && B.Type == 'Via')";
    assert_eq!((d(paren, "via", "pad"), d(paren, "pad", "via")), (Some(true), Some(true)), "p3");
    assert_eq!(d("A.Type == 'Via' || A.Type == 'Track' && B.Type == 'Track'", "via", "pad"), Some(false), "p8");
    assert_eq!(d("A.Type == 'Via' || (A.Type == 'Track' && B.Type == 'Track')", "via", "pad"), Some(true));
    // Three-valued: a net term leaves it open unless the type terms decide.
    assert_eq!(d("A.Type == 'Via' && A.NetName == 'GND'", "via", "pad"), None);
    assert_eq!(d("A.Type == 'Pad' && A.NetName == 'GND'", "via", "pad"), Some(false));
    assert_eq!(d("A.NetName == 'GND' || A.Type == 'Via'", "via", "pad"), Some(true));
    assert_eq!(d("A.NetName == 'GND' || B.NetName == 'GND'", "via", "pad"), None);
    // Case-insensitive (VALUE::EqualTo), either side of the comparison, != too.
    assert_eq!(d("'VIA' == A.Type && B.Type != 'via'", "via", "pad"), Some(true));
    // `!` binds tighter than `==`: `!A.Type == 'Via'` compares `!A.Type`; undecided.
    assert_eq!(d("!A.Type == 'Via'", "via", "pad"), None);
    assert_eq!(d("!(A.Type == 'Via')", "via", "pad"), Some(false));
    // Functions, numbers with units, other properties: undecided terms.
    assert_eq!(d("A.Type == 'Via' && A.isPlated()", "via", "pad"), None);
    assert_eq!(d("A.Type == 'Via' && A.Hole_Size > 0.3mm", "via", "pad"), None);
    assert_eq!(d("A.Type == 'Pad' && A.intersectsCourtyard('U1')", "via", "pad"), Some(false));
    // A wildcard literal is undecided.
    assert_eq!(d("A.Type == 'V*'", "via", "pad"), None);
    // What cannot be read is undecided, never guessed: comparisons do not
    // chain (%nonassoc), unbalanced parentheses, a character KiCad rejects.
    assert_eq!(d("A.Type == 'Via' == 'Pad'", "via", "pad"), None);
    assert_eq!(d("(A.Type == 'Via'", "via", "pad"), None);
    assert_eq!(d("A.Type == 'Via' # x", "via", "pad"), None);
    assert_eq!(d("A.Type == \"Via\"", "via", "pad"), None);
    // No condition: every pair.
    assert_eq!(d("  ", "via", "pad"), Some(true));
}

/// N3 with KiCad itself as the oracle: each variant through kicad-cli's DRC,
/// KiCad's verdict against Konnect's reading. Needs kicad-cli (KICAD_CLI or
/// PATH): `cargo test -p konnect-core --lib -- --ignored drc_oracle`.
#[tokio::test]
#[ignore]
async fn drc_oracle_hole_gap_conditions_follow_kicads_precedence() {
    let cli = std::env::var("KICAD_CLI").unwrap_or_else(|_| "kicad-cli".to_string());
    for (name, rules, setup, flagged, _) in l5_variants() {
        let dir = tempfile::tempdir().unwrap();
        let board = l5_project(dir.path(), &rules, setup);
        let text = std::fs::read_to_string(&board).unwrap();
        let (report, _) = crate::tools::pcb_routing::drc_with_project_rules(&cli, &board, &text, false).await.unwrap();
        let kicad = report.violations.iter().any(|v| v.rule == "hole_to_hole");
        assert_eq!(kicad, flagged, "{name}: kicad-cli changed its verdict");
        let (min, from) = crate::tools::fanout::hole_rules_for_board(&board).unwrap();
        assert_eq!(min > 0.35 + 1e-9, kicad, "{name}: KiCad {} the via at 0.35 mm; Konnect reads {min} ({from})", if kicad { "flags" } else { "passes" });
    }
}

/// N3 in `apply_fab_rules`' `board_setup_minimums`: a custom rule after the
/// fab set whose condition depends on the net is named per pair as one that
/// may govern some pairs (never silently skipped); and the unparenthesised
/// via/pad rule, which KiCad never applies to a via/pad pair, governs none.
#[tokio::test]
async fn n3_board_setup_minimums_name_the_rules_konnect_cannot_decide() {
    let dir = tempfile::tempdir().unwrap();
    let board = crate::tools::pass32_tests::module(dir.path());
    let pro = board.with_extension("kicad_pro");
    let mut p: Value = serde_json::from_str(&std::fs::read_to_string(&pro).unwrap()).unwrap();
    p["board"]["design_settings"]["rules"]["min_hole_to_hole"] = json!(0.25);
    std::fs::write(&pro, p.to_string()).unwrap();
    let dru = board.with_extension("kicad_dru");
    let mut text = std::fs::read_to_string(&dru).unwrap();
    text.push_str("\n(rule \"GND holes\" (condition \"A.NetName == 'GND'\") (constraint hole_to_hole (min 0.5mm)))\n");
    text.push_str("(rule \"via/pad loose\" (condition \"A.Type == 'Via' && B.Type == 'Pad' || A.Type == 'Pad' && B.Type == 'Via'\") (constraint hole_to_hole (min 0.2mm)))\n");
    std::fs::write(&dru, text).unwrap();
    let h = handler().await;
    let r = call(&h, 1, "apply_fab_rules", json!({"project": pro, "dry_run": true})).await;
    let h2h = r["board_setup_minimums"].as_array().unwrap().iter().find(|s| s["setting"] == "min_hole_to_hole").cloned().unwrap_or_else(|| panic!("{r}"));
    let row = |pair: &str| h2h["by_pair"].as_array().unwrap().iter().find(|x| x["pair"] == pair).cloned().unwrap();
    for pair in ["via/pad", "via/via", "pad/pad"] {
        assert_eq!(row(pair)["undecided_rules"], json!(["GND holes"]), "{pair}: {}", row(pair));
    }
    let vp = row("via/pad");
    assert_ne!(vp["governed_by"], "via/pad loose", "KiCad never applies the unparenthesised rule to a via/pad pair: {vp}");
}

/// N5 (agreed 2026-11-28 row 3, D-8): a tie part placed beside a reserved
/// corridor on a synthetic board (U1's pin 1, C1 tied to it within 2 mm).
/// `tht`: C1 has plated through-hole pads (copper on every layer).
fn d8_board(tht: bool) -> konnect_sexp::SexpNode {
    konnect_sexp::parse_sexp(&format!(
        "(kicad_pcb (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))
          (gr_rect (start 0 0) (end 60 40) (layer \"Edge.Cuts\"))
          (footprint \"QFP\" (layer \"F.Cu\") (at 20 20) (property \"Reference\" \"U1\")
            (fp_rect (start -4 -4) (end 4 4) (layer \"F.CrtYd\"))
            (pad \"1\" smd rect (at -3.5 0) (size 1.0 0.3) (layers \"F.Cu\") (net \"VDD\"))
            (pad \"2\" smd rect (at -3.5 0.5) (size 1.0 0.3) (layers \"F.Cu\") (net \"SIG\")))
          (footprint \"C\" (layer \"F.Cu\") (at 50 30) (property \"Reference\" \"C1\")
            (fp_rect (start -1.5 -0.75) (end 1.5 0.75) (layer \"F.CrtYd\"))
            {}))",
        if tht {
            "(pad \"1\" thru_hole circle (at -0.8 0) (size 0.9 0.9) (drill 0.5) (layers \"*.Cu\") (net \"VDD\")) (pad \"2\" thru_hole circle (at 0.8 0) (size 0.9 0.9) (drill 0.5) (layers \"*.Cu\") (net \"GND\"))"
        } else {
            "(pad \"1\" smd rect (at -0.8 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"VDD\")) (pad \"2\" smd rect (at 0.8 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"GND\"))"
        }
    ))
    .unwrap()
}

/// The planned C1's pads, edge to the corridor's edge (every pad: a plated
/// hole has copper on the corridor's layer too).
fn d8_gap(board: &konnect_sexp::SexpNode, corridor: &crate::tools::design_intent::Corridor, reserve: bool) -> (f64, (f64, f64)) {
    use crate::tools::design_intent::{plan_ties_reserved, DesignIntent, Tie};
    let mut intent = DesignIntent { schema: 1, ..Default::default() };
    intent.ties.push(Tie { part: "C1".into(), to: "U1".into(), pin: Some("1".into()), max_mm: Some(2.0), ..Default::default() });
    let (plans, notes) = plan_ties_reserved(board, &intent, 0.2, None, if reserve { std::slice::from_ref(corridor) } else { &[] }, &|_| 0.2);
    let p = plans.first().unwrap_or_else(|| panic!("no placement: {notes:?}"));
    let moved = crate::tools::fanout::tree_with_footprint_at(board, "C1", p.x, p.y, p.rotation);
    let gap = crate::tools::fanout::copper_pads(&moved)
        .iter()
        .filter(|q| q.reference == "C1")
        .map(|q| crate::tools::fanout::polygon_distance(&[corridor.a, corridor.b], &q.outline) - corridor.half_width)
        .fold(f64::INFINITY, f64::min);
    (gap, (p.x, p.y))
}

/// N5 (`MUT_D8C`): the corridor keeps max(planner clearance, the corridor
/// net's own rule, the part's mask expansion). Here the reserved net's rule
/// is 0.6 mm against the planner's 0.2: C1 lands at least 0.6 mm from it.
/// Without the reservation C1 sits where the corridor runs (14.4–15.2 mm).
#[test]
fn n5_a_reserved_corridor_keeps_its_nets_own_clearance() {
    use crate::tools::design_intent::Corridor;
    let corridor = Corridor { net: "X".into(), layer: "F.Cu".into(), a: (14.4, 10.0), b: (14.4, 30.0), half_width: 0.1, clearance: 0.6, what: "reserved" };
    assert!(d8_gap(&d8_board(false), &corridor, false).0 < 0.6, "unreserved, C1 would crowd the corridor");
    let (gap, at) = d8_gap(&d8_board(false), &corridor, true);
    assert!(gap >= 0.6 - 1e-6, "C1 at {at:?} is {gap:.3} mm from the reserved corridor, under its net's 0.6 mm rule");
    // The part's mask expansion counts the same way.
    let mut masked = d8_board(false);
    let text = crate::tools::pass32_tests::sexp_text(&masked).replacen("(property \"Reference\" \"C1\")", "(property \"Reference\" \"C1\") (solder_mask_margin 0.7)", 1);
    masked = konnect_sexp::parse_sexp(&text).unwrap();
    let narrow = Corridor { clearance: 0.2, ..corridor };
    let (gap, at) = d8_gap(&masked, &narrow, true);
    assert!(gap >= 0.7 - 1e-6, "C1 at {at:?} is {gap:.3} mm from the corridor, under its 0.7 mm mask expansion");
}

/// N5 (`MUT_D8LAYER`): a part with plated holes has copper on every layer,
/// so a corridor on B.Cu keeps it clear though its first pad's layer is F.Cu.
#[test]
fn n5_a_through_hole_part_keeps_clear_of_a_corridor_on_another_layer() {
    use crate::tools::design_intent::Corridor;
    let corridor = Corridor { net: "X".into(), layer: "B.Cu".into(), a: (13.6, 10.0), b: (13.6, 30.0), half_width: 0.1, clearance: 0.2, what: "reserved" };
    assert!(d8_gap(&d8_board(true), &corridor, false).0 < 0.0, "unreserved, C1's pad sits on the corridor");
    let (gap, at) = d8_gap(&d8_board(true), &corridor, true);
    assert!(gap >= 0.2 - 1e-6, "C1 (plated holes) at {at:?} is {gap:.3} mm from the B.Cu corridor");
}

/// N5 (`MUT_EXH`): `tiebreak_exhausted` only on positive records
/// (`ladder::Memory::exhausted`, agreed row 2 point 6). The pre-check sets it
/// where no tiebreak is left, so a mutant "any tried record ends the ladder"
/// differs there only for an empty plain group; the decision is tested on
/// its own: a record of another group, a released one, or a plain record
/// while the lone rung is untried does not end it.
#[test]
fn n5_the_ladder_is_exhausted_only_on_positive_records() {
    use crate::tools::route_log::RungRecord;
    use crate::tools::routability::ladder::{Memory, Tried};
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    let tried = |kind: &str, nets: &[&str], rip: &[&str], held: bool| Tried { rung: RungRecord { kind: kind.into(), nets: nets.iter().map(|s| s.to_string()).collect(), rip: rip.iter().map(|s| s.to_string()).collect(), basis: "b".into(), rip_needed: false, order_seed: 0 }, bases: Default::default(), held, own_held: held, ..Default::default() };
    let plain = set(&["/P", "/P2", "/Q"]);
    let lone = (set(&["/P", "/P2"]), set(&["/P", "/P2"]));
    let mem = |t: Vec<Tried>| Memory { tried: t, ..Default::default() };
    // No record, or only another group's: not exhausted.
    assert!(!mem(vec![]).exhausted(&plain, None));
    assert!(!mem(vec![tried("plain", &["/X"], &[], true)]).exhausted(&plain, None), "another group's record");
    assert!(!mem(vec![tried("neighbours", &["/P", "/P2"], &["/P", "/P2"], true)]).exhausted(&plain, None), "a neighbours record is not the plain rung");
    // An empty plain group is never exhausted, whatever is recorded.
    assert!(!mem(vec![tried("plain", &["/P"], &[], true)]).exhausted(&BTreeSet::new(), None));
    // A released record does not count.
    assert!(!mem(vec![tried("plain", &["/P", "/P2", "/Q"], &[], false)]).exhausted(&plain, None), "released");
    // The plain rung tried: exhausted, unless the lone rung fires untried.
    let p = tried("plain", &["/P", "/P2", "/Q"], &[], true);
    assert!(mem(vec![p.clone()]).exhausted(&plain, None));
    assert!(!mem(vec![p.clone()]).exhausted(&plain, Some(&lone)), "the lone rung is untried");
    assert!(!mem(vec![p.clone(), tried("neighbours", &["/P", "/P2"], &["/P2"], true)]).exhausted(&plain, Some(&lone)), "a narrower rip set does not cover the rung");
    assert!(mem(vec![p, tried("neighbours", &["/P", "/P2"], &["/P", "/P2"], true)]).exhausted(&plain, Some(&lone)));
}

/// N5 (`MUT_ONEROW`, review M3b): two open nets of one group (/P and /P2
/// share R1 and R2) give one `route_with_neighbours` row with both nets and
/// one rip-up of the group, not a row each (two rows would rip and route
/// the same group twice).
#[tokio::test]
async fn n5_one_group_gives_one_neighbours_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    Board::new().write(&path);
    let h = handler().await;
    let args = json!({"board": path, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log(&path, "import", None, &[], &["/P".into(), "/P2".into(), "/Q".into()]);
    let p = call(&h, 2, "check_routability", args).await;
    let rows: Vec<&Value> = p["needs_action"].as_array().unwrap().iter().filter(|a| a["action"] == "route_with_neighbours").collect();
    assert_eq!(rows.len(), 1, "one row per group: {rows:?}");
    assert_eq!(strs(&rows[0]["nets"]), ["/P", "/P2"], "{}", rows[0]);
    assert_eq!(strs(&rows[0]["rip_up_args"]["nets"]), ["/P", "/P2"], "one rip-up of the whole group: {}", rows[0]);
    assert_eq!(strs(&p["tiebreak"]["rip_up"]["args"]["nets"]), ["/P", "/P2"], "{}", p["tiebreak"]);
}

/// N5 (`MUT_L4`, review L4): the lone advice covers the first 6 nets and 8
/// airwires; every other lone net is named in `lone_not_shown`, so none is
/// dropped. Eight lone nets after an import: two are past the cap.
#[tokio::test]
async fn n5_lone_nets_past_the_cap_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Y.kicad_pcb");
    std::fs::write(dir.path().join("Y.intent.json"), r#"{"schema": 1}"#).unwrap();
    let mut parts = vec![HEAD2.to_string()];
    let nets: Vec<String> = (0..8).map(|k| format!("/N{k}")).collect();
    for (k, n) in nets.iter().enumerate() {
        parts.push(part2(&format!("L{k}"), 3.0, 3.0 + 4.0 * k as f64, &[n]));
        parts.push(part2(&format!("R{k}"), 27.0, 3.0 + 4.0 * k as f64, &[n]));
    }
    std::fs::write(&path, parts.join(" ") + ")").unwrap();
    let h = handler().await;
    let args = json!({"board": path, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log(&path, "import", None, &[], &nets);
    let p = call(&h, 2, "check_routability", args).await;
    assert_eq!(strs(&p["lone_not_shown"]), ["/N6", "/N7"], "{}", p["lone_not_shown"]);
    // Every lone net is either in an action or named past the cap.
    let mut covered: BTreeSet<String> = strs(&p["lone_not_shown"]).into_iter().collect();
    for a in p["needs_action"].as_array().unwrap() {
        covered.extend(a["net"].as_str().map(str::to_string));
        covered.extend(a["airwires"].as_array().into_iter().flatten().filter_map(|w| w["net"].as_str().map(str::to_string)));
    }
    assert_eq!(covered, nets.iter().cloned().collect::<BTreeSet<_>>(), "no lone net is dropped: {}", p["needs_action"]);
}

/// Pass 37 (`M17`): a net a route-lock replay wrote is never in a
/// neighbour's rip set. /P stays open after an import; /P2 shares R1 and R2
/// with it and has unlocked copper, so the lone advice rips /P2 — unless a
/// replay in effect wrote /P2.
#[tokio::test]
async fn p37_a_replayed_net_is_not_ripped_as_a_neighbour() {
    let rips = |p: &Value| -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for a in p["needs_action"].as_array().into_iter().flatten() {
            out.extend(strs(&a["rip_up_args"]["nets"]));
            for r in a["rip_up_nets"].as_array().into_iter().flatten() {
                out.extend(r["net"].as_str().map(str::to_string));
            }
        }
        out.extend(strs(&p["tiebreak"]["rip_up"]["args"]["nets"]));
        out
    };
    let h = handler().await;
    // Without a replay: /P2 is ripped as /P's neighbour.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    Board::new().write(&path);
    let args = json!({"board": path, "airwires": "mst"});
    call(&h, 1, "check_routability", args.clone()).await;
    log(&path, "import", None, &[], &["/P".into(), "/Q".into()]);
    let p = call(&h, 2, "check_routability", args).await;
    assert!(rips(&p).contains("/P2"), "precondition: {}", p["needs_action"]);
    // A replay of /P2 in effect: never ripped.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    Board::new().write(&path);
    let args = json!({"board": path, "airwires": "mst"});
    log(&path, "replay", Some("replay_route_lock"), &["/P2".into()], &[]);
    call(&h, 3, "check_routability", args.clone()).await;
    log(&path, "import", None, &[], &["/P".into(), "/Q".into()]);
    let p = call(&h, 4, "check_routability", args).await;
    assert_eq!(strs(&p["rip_up_state"]["replayed"]), ["/P2"], "{}", p["rip_up_state"]);
    assert!(!rips(&p).contains("/P2"), "{} {}", p["needs_action"], p["tiebreak"]);
}

/// Review G-L2: the tie planner's three gaps.
mod review_g_l2 {
    use crate::tools::design_intent::{plan_ties_reserved, DesignIntent, Tie};

    /// U1 lists its SIG pad first; C1 shares VDD with U1's pin 1.
    fn board(extra: &str, c1_margin: &str) -> konnect_sexp::SexpNode {
        konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))
              (gr_rect (start 0 0) (end 60 40) (layer \"Edge.Cuts\"))
              (footprint \"QFP\" (layer \"F.Cu\") (at 20 20) (property \"Reference\" \"U1\")
                (fp_rect (start -4 -4) (end 4 4) (layer \"F.CrtYd\"))
                (pad \"2\" smd rect (at -3.5 0.6) (size 1.0 0.3) (layers \"F.Cu\") (net \"SIG\") (solder_mask_margin 0.3))
                (pad \"1\" smd rect (at -3.5 0) (size 1.0 0.3) (layers \"F.Cu\") (net \"VDD\")))
              (footprint \"C\" (layer \"F.Cu\") (at 50 30) (property \"Reference\" \"C1\") {c1_margin}
                (fp_rect (start -1.5 -0.75) (end 1.5 0.75) (layer \"F.CrtYd\"))
                (pad \"1\" smd rect (at -0.8 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"VDD\"))
                (pad \"2\" smd rect (at 0.8 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"GND\")))
              {extra})"
        ))
        .unwrap()
    }

    fn plan(board: &konnect_sexp::SexpNode, pin: Option<&str>) -> (Option<crate::tools::design_intent::TiePlacement>, Vec<serde_json::Value>) {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.ties.push(Tie { part: "C1".into(), to: "U1".into(), pin: pin.map(str::to_string), max_mm: Some(2.0), ..Default::default() });
        let (plans, notes) = plan_ties_reserved(board, &intent, 0.2, None, &[], &|_| 0.2);
        (plans.into_iter().next(), notes)
    }

    fn c1_pads_at(board: &konnect_sexp::SexpNode, p: &crate::tools::design_intent::TiePlacement) -> Vec<crate::tools::fanout::CopperPad> {
        let moved = crate::tools::fanout::tree_with_footprint_at(board, "C1", p.x, p.y, p.rotation);
        crate::tools::fanout::copper_pads(&moved).into_iter().filter(|q| q.reference == "C1").collect()
    }

    #[test]
    fn a_tie_without_a_pin_is_to_the_nearest_pad_on_a_shared_net_and_says_so() {
        let b = board("", "");
        let (p, notes) = plan(&b, None);
        let chosen = notes.iter().find(|n| n["status"] == "pin_chosen").unwrap_or_else(|| panic!("{notes:?}"));
        assert_eq!(chosen["pin"], "1", "{chosen}");
        let p = p.unwrap_or_else(|| panic!("{notes:?}"));
        let pin1 = crate::tools::fanout::copper_pads(&b).into_iter().find(|q| q.reference == "U1" && q.number == "1").unwrap();
        let vdd = c1_pads_at(&b, &p).into_iter().find(|q| q.net.as_deref() == Some("VDD")).unwrap();
        assert!(crate::tools::fanout::polygon_distance(&vdd.outline, &pin1.outline) <= 2.0 + 1e-6, "C1's VDD pad meets the VDD pin");
    }

    #[test]
    fn a_placed_pad_keeps_both_mask_expansions_from_another_parts_pad() {
        let b = board("", "(solder_mask_margin 0.3)");
        let (p, notes) = plan(&b, Some("1"));
        let p = p.unwrap_or_else(|| panic!("{notes:?}"));
        let sig = crate::tools::fanout::copper_pads(&b).into_iter().find(|q| q.reference == "U1" && q.number == "2").unwrap();
        let gap = c1_pads_at(&b, &p).iter().map(|q| crate::tools::fanout::polygon_distance(&q.outline, &sig.outline)).fold(f64::INFINITY, f64::min);
        assert!(gap >= 0.6 - 1e-6, "C1 is {gap:.3} mm from U1's SIG pad: KiCad's mask bridge test needs 0.3 + 0.3");
    }

    #[test]
    fn a_rule_area_without_pads_is_never_a_place() {
        // A keep-out that disallows pads over the whole strip left of U1.
        let area = "(zone (net 0) (net_name \"\") (layer \"F.Cu\") (keepout (tracks allowed) (vias allowed) (pads not_allowed) (copperpour allowed) (footprints allowed)) (polygon (pts (xy 0 0) (xy 16.2 0) (xy 16.2 40) (xy 0 40))))";
        let b = board(area, "");
        let (p, notes) = plan(&b, Some("1"));
        if let Some(p) = p {
            for q in c1_pads_at(&b, &p) {
                assert!(q.outline.iter().all(|c| c.0 > 16.2 - 1e-6), "C1 pad inside the rule area: {:?} {notes:?}", q.outline);
            }
        }
        assert!(notes.iter().any(|n| n["blocking"].get("rule area (keep-out)").is_some()), "{notes:?}");
    }
}
