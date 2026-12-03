//! Pass 35: the seeded job order (`export_specctra_dsn.order_seed`) and the
//! whole-board resample in `check_routability`'s ladder.
//!
//! The chained tests follow the served pre-check's own advice, as the Pass 34
//! final-check chains do (`final34_tests.rs`): the board tools that need
//! KiCad or Freerouting (export, route, import, restore) are simulated by
//! editing the board file as the tool would leave it and appending the
//! route-log event the tool writes (an `export` event with the job's seed and
//! the board it read, an `import` event with `job`, `order_seed`,
//! `before_sha256` and its before-import checkpoint). The simulated router
//! is deterministic per job (board state, scope, seed), as Freerouting is.

use crate::tools::pass32_tests::{call, handler, raw};
use crate::tools::route_log::{append, read, sha256_hex, Event, RungRecord};
use crate::tools::routability::{ladder, BoardModel};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const HEAD: &str = "(kicad_pcb (version 20260206) (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal)) (gr_rect (start 0 0) (end 30 40) (layer \"Edge.Cuts\"))";

fn part(r: &str, x: f64, y: f64, nets: &[&str]) -> String {
    let pads: String = nets.iter().enumerate().map(|(i, n)| format!("(pad \"{}\" smd rect (at 0 {}) (size 0.8 0.8) (layers \"F.Cu\" \"B.Cu\") (net \"{n}\"))", i + 1, 2 * i)).collect::<Vec<_>>().join(" ");
    format!("(footprint \"P\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") {pads})")
}

/// Board X of Pass 34 (/P, /P2 share R1/R2 and both cross /Q: tight), with
/// copper items and a far mounting hole H1 standing for an unrelated edit.
#[derive(Clone)]
struct Board {
    items: Vec<(String, String)>,
    hole_x: f64,
    next: u32,
}

impl Board {
    fn new() -> Self {
        let mut b = Board { items: Vec::new(), hole_x: 2.0, next: 100 };
        b.add("/P2", (5.0, 7.0), (12.0, 7.0), "F.Cu");
        b
    }
    fn add(&mut self, net: &str, (x1, y1): (f64, f64), (x2, y2): (f64, f64), layer: &str) {
        let id = self.next;
        self.next += 1;
        self.items.push((net.to_string(), format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width 0.25) (layer \"{layer}\") (net \"{net}\") (uuid \"00000000-0000-4000-8000-{id:012}\"))")));
    }
    fn text(&self) -> String {
        let mut parts = vec![
            HEAD.to_string(),
            part("R1", 5.0, 5.0, &["/P", "/P2"]),
            part("R2", 25.0, 25.0, &["/P", "/P2"]),
            part("R3", 5.0, 27.0, &["/Q"]),
            part("R4", 25.0, 3.0, &["/Q"]),
            format!("(footprint \"H\" (layer \"F.Cu\") (at {} 38) (property \"Reference\" \"H1\") (pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\")))", self.hole_x),
        ];
        parts.extend(self.items.iter().map(|(_, t)| t.clone()));
        parts.join(" ") + ")"
    }
    fn write(&self, path: &Path) {
        std::fs::write(path, self.text()).unwrap();
    }
}

const ALL: [&str; 3] = ["/P", "/P2", "/Q"];

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn strs(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v.as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
    out.sort();
    out
}

fn basis_now(path: &Path, kind: &str, nets: &[String], rip: &[String]) -> String {
    let tree = konnect_sexp::parse_sexp(&std::fs::read_to_string(path).unwrap()).unwrap();
    let model = BoardModel::read_with_intent(&tree, &Default::default());
    ladder::basis(&model, &ladder::basis_nets(kind, nets, rip))
}

/// What `export_specctra_dsn` logs (`log_export`).
fn log_export(path: &Path, job: &str, nets: &[String], seed: u64) -> (String, String, Vec<String>, u64) {
    let sha = sha256_hex(&std::fs::read_to_string(path).unwrap());
    append(path, Event { kind: "export".into(), nets: nets.to_vec(), order_seed: Some(seed), job: Some(job.into()), exported_sha256: Some(sha.clone()), ..Event::default() }).unwrap();
    (sha, job.to_string(), nets.to_vec(), seed)
}

/// What `apply_specctra_ses` logs: the import event with the rung bases,
/// its seed and scope, the board before it and its before-import checkpoint.
fn log_import(path: &Path, before: &str, job: &str, seed: u64, nets: &[String], open: &[String]) {
    let text = std::fs::read_to_string(path).unwrap();
    let checkpoint = crate::tools::board_history::write_checkpoint(path, before, "before-import", "test").unwrap();
    append(
        path,
        Event {
            kind: "import".into(),
            nets: nets.to_vec(),
            open_nets: open.to_vec(),
            board_sha256: Some(sha256_hex(&text)),
            before_sha256: Some(sha256_hex(before)),
            checkpoint: Some(checkpoint),
            rung_end_bases: ladder::import_end_bases(&read(path), &text),
            rung_before_bases: ladder::import_before_bases(&read(path), before),
            rip_copper: ladder::import_rip_copper(&read(path), before),
            rung_rest_bases: ladder::import_rest_bases(&read(path), before),
            order_seed: Some(seed),
            job: Some(job.into()),
            ..Event::default()
        },
    )
    .unwrap();
}

fn log_tool(path: &Path, tool: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    append(path, Event { kind: "tool".into(), tool: Some(tool.into()), board_sha256: Some(sha256_hex(&text)), ..Event::default() }).unwrap();
}

/// The simulated whole-board router: deterministic per seed (the start is
/// always the same board here). `closes`: the seed whose routing completes
/// every net; any other seed lays a stub that differs per seed and leaves
/// all three open.
fn route_whole_board(board: &mut Board, seed: u64, closes: Option<u64>) -> Vec<String> {
    if closes == Some(seed) {
        board.add("/P", (5.0, 5.0), (25.0, 25.0), "F.Cu");
        board.add("/P2", (12.0, 7.0), (25.0, 27.0), "F.Cu");
        board.add("/Q", (5.0, 27.0), (25.0, 3.0), "F.Cu");
        Vec::new()
    } else {
        board.add("/Q", (5.0, 27.0), (6.0 + seed as f64 * 0.25, 27.0), "B.Cu");
        s(&ALL)
    }
}

struct Run {
    transcript: Vec<String>,
    violations: Vec<String>,
    exports: Vec<(String, String, Vec<String>, u64)>,
    last: Value,
    stopped: bool,
    open_start: usize,
    open_end: usize,
}

/// Follow the pre-check's tiebreak (rungs and resamples) until it is null.
/// `precheck_after_restore`: a pre-check between a resample's restore and
/// its export (the resample must then be in progress, with the same seed).
async fn follow(closes: Option<u64>, precheck_after_restore: bool) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let mut board = Board::new();
    board.write(&path);
    let h = handler().await;
    let args = json!({"board": path, "airwires": "mst"});
    let mut run = Run { transcript: Vec::new(), violations: Vec::new(), exports: Vec::new(), last: Value::Null, stopped: false, open_start: 0, open_end: 0 };
    // Keyed by the whole-board sample too (review M2): a rung run on one
    // sample is another job on the next (the other nets' copper differs).
    let mut tried: BTreeMap<(u64, String, Vec<String>, Vec<String>, u64), BTreeSet<String>> = BTreeMap::new();
    let mut sample = 0u64;
    let mut id = 0u64;
    let mut checks = 0;
    macro_rules! precheck {
        ($tag:expr) => {{
            id += 1;
            checks += 1;
            let p = call(&h, id, "check_routability", args.clone()).await;
            let tb = &p["tiebreak"];
            run.transcript.push(format!("{:>2} {:<26} {} open {:?} tiebreak {} seed {} in_progress {} exhausted {}", checks, $tag, p["verdict"], strs(&p["rip_up_state"]["open_nets"]), tb["kind"], tb["order_seed"], tb["in_progress"], !p["tiebreak_exhausted"].is_null()));
            if !tb.is_null() && tb["kind"] != "resample" {
                let kind = tb["kind"].as_str().unwrap().to_string();
                let rip = if kind == "neighbours" { strs(&tb["rip_up"]["args"]["nets"]) } else { Vec::new() };
                let r = (sample, kind, strs(&tb["nets"]), rip, tb["export_args"]["order_seed"].as_u64().unwrap_or(0));
                let b = basis_now(&path, &r.1, &r.2, &r.3);
                if tried.get(&r).is_some_and(|s| s.contains(&b)) && tb["in_progress"] != true {
                    run.violations.push(format!("pre-check {checks} offers {r:?} again on basis {b}"));
                }
            }
            // Review L3 (MUT_LEFT_OFF): seeds 1, 2, ... from one start, so
            // seed k leaves CAP − k resamples after it.
            if tb["kind"] == "resample" {
                let k = tb["order_seed"].as_u64().unwrap_or(0) as usize;
                if tb["resamples_left_after_this"].as_u64() != Some(crate::tools::routability::RESAMPLE_CAP.saturating_sub(k) as u64) {
                    run.violations.push(format!("pre-check {checks}: seed {k} says {} resamples left after it", tb["resamples_left_after_this"]));
                }
            }
            p
        }};
    }
    let p0 = precheck!("start");
    run.open_start = strs(&p0["rip_up_state"]["open_nets"]).len();
    let start_board = board.clone();
    // The whole-board pass (canonical): lock_routing, export, route, import.
    let before = std::fs::read_to_string(&path).unwrap();
    run.exports.push(log_export(&path, "board", &[], 0));
    let open = route_whole_board(&mut board, 0, closes);
    board.write(&path);
    log_import(&path, &before, "board", 0, &[], &open);
    let mut p = precheck!("after the whole-board pass");
    while checks < 80 {
        let tb = p["tiebreak"].clone();
        if tb.is_null() {
            run.stopped = true;
            break;
        }
        let kind = tb["kind"].as_str().unwrap().to_string();
        let seed = tb["export_args"]["order_seed"].as_u64().unwrap_or(0);
        if kind == "resample" {
            if tb["in_progress"] != true {
                // restore_checkpoint with restore_args (a logged tool event).
                let cp = tb["restore_args"]["checkpoint"].as_str().expect("a resample names its checkpoint").to_string();
                let text = crate::tools::board_history::checkpoint_board_text(&path, &cp).expect("the checkpoint exists");
                assert_eq!(text, start_board.text(), "the checkpoint is the whole-board pass's start");
                std::fs::write(&path, &text).unwrap();
                board = Board { next: board.next, ..start_board.clone() };
                log_tool(&path, "restore_checkpoint");
                if precheck_after_restore {
                    let pm = precheck!("after the resample's restore");
                    assert_eq!(pm["tiebreak"]["kind"], "resample", "{}", pm["tiebreak"]);
                    assert_eq!(pm["tiebreak"]["in_progress"], true, "{}", pm["tiebreak"]);
                    assert_eq!(pm["tiebreak"]["order_seed"], json!(seed), "the same seed while in progress");
                    assert_eq!(pm["tiebreak"]["steps_remaining"][0], "lock_routing");
                }
            }
            // lock_routing (nothing to lock: unchanged, not logged), export
            // of the whole board with export_args, route, import.
            assert!(tb["export_args"].get("nets").is_none(), "a resample exports the whole board");
            let before = std::fs::read_to_string(&path).unwrap();
            run.exports.push(log_export(&path, "board", &[], seed));
            let open = route_whole_board(&mut board, seed, closes);
            board.write(&path);
            log_import(&path, &before, "board", seed, &[], &open);
            sample = seed;
            p = precheck!(format!("after resample seed {seed}"));
            continue;
        }
        // A grouped rung (plain or neighbours), as final34's chain runs it.
        let nets = strs(&tb["nets"]);
        let rip = if kind == "neighbours" { strs(&tb["rip_up"]["args"]["nets"]) } else { Vec::new() };
        let start = basis_now(&path, &kind, &nets, &rip);
        if kind == "neighbours" && tb["in_progress"] != true {
            let rips: BTreeSet<&String> = rip.iter().collect();
            let ripped: BTreeSet<String> = board.items.iter().filter(|(n, _)| rips.contains(n)).map(|(n, _)| n.clone()).collect();
            board.items.retain(|(n, _)| !rips.contains(n));
            board.write(&path);
            if !ripped.is_empty() {
                let text = std::fs::read_to_string(&path).unwrap();
                append(&path, Event { kind: "rip_up".into(), nets: ripped.into_iter().collect(), board_sha256: Some(sha256_hex(&text)), ..Event::default() }).unwrap();
            }
        }
        let before = std::fs::read_to_string(&path).unwrap();
        run.exports.push(log_export(&path, "group", &nets, seed));
        board.write(&path);
        log_import(&path, &before, "group", seed, &[], &nets);
        let end = basis_now(&path, &kind, &nets, &rip);
        tried.entry((sample, kind.clone(), nets.clone(), rip.clone(), seed)).or_default().extend([start, end]);
        p = precheck!(format!("after the {kind} rung"));
    }
    run.open_end = strs(&p["rip_up_state"]["open_nets"]).len();
    run.last = p;
    run
}

fn report(name: &str, run: &Run) {
    eprintln!("── {name}\n{}\nviolations: {:#?}\nstopped: {}", run.transcript.join("\n"), run.violations, run.stopped);
}

/// No job is exported twice: (board state read, scope, nets, seed) unique.
fn assert_no_repeated_job(run: &Run) {
    let mut seen = BTreeSet::new();
    for e in &run.exports {
        assert!(seen.insert(e.clone()), "job exported twice (same board state, scope and seed): {e:?}\n{}", run.transcript.join("\n"));
    }
}

/// Requirement 4, the standing rule: the ladder followed through resamples
/// on a router that never closes the nets ends in `tiebreak_exhausted`
/// after exactly RESAMPLE_CAP resamples, never exports a job twice (same
/// board state, scope and seed), and the stop names every seed tried, the
/// samples and a hand-route action.
#[tokio::test]
async fn the_ladder_with_resamples_followed_until_it_stops_never_repeats_a_job() {
    let run = follow(None, false).await;
    report("resamples, router never closes", &run);
    assert!(run.violations.is_empty() && run.stopped, "{:#?}", run.violations);
    assert_no_repeated_job(&run);
    let whole: Vec<u64> = run.exports.iter().filter(|e| e.1 == "board").map(|e| e.3).collect();
    assert_eq!(whole, (0..=crate::tools::routability::RESAMPLE_CAP as u64).collect::<Vec<_>>(), "seed 0, then each resample's next seed, up to the cap");
    let ex = &run.last["tiebreak_exhausted"];
    assert!(!ex.is_null(), "{}", run.last);
    assert_eq!(ex["order_seeds_tried"], json!((0..=crate::tools::routability::RESAMPLE_CAP as u64).collect::<Vec<_>>()));
    assert_eq!(ex["resample"]["available"], false);
    assert_eq!(ex["resample"]["samples"].as_array().unwrap().len(), crate::tools::routability::RESAMPLE_CAP + 1);
    assert!(ex["resample"]["why"].as_str().unwrap().contains("cap"), "{}", ex["resample"]);
    assert!(run.last["needs_action"].as_array().unwrap().iter().any(|a| a["action"] == "route_by_hand"), "{}", run.last["needs_action"]);
}

/// The same with the undo recipe's extra pre-check after each restore: the
/// resample is in progress there (same seed, steps from lock_routing), and
/// following it still never repeats a job.
#[tokio::test]
async fn a_precheck_between_the_restore_and_the_export_keeps_the_resample_in_progress() {
    let run = follow(None, true).await;
    report("resamples with a pre-check after each restore", &run);
    assert!(run.violations.is_empty() && run.stopped);
    assert_no_repeated_job(&run);
    assert!(!run.last["tiebreak_exhausted"].is_null());
}

/// When a resample's sample routes everything, the open set shrinks to
/// none and the ladder stops there (no further resample).
#[tokio::test]
async fn the_ladder_stops_when_a_resample_closes_the_nets() {
    let run = follow(Some(2), false).await;
    report("resamples, seed 2 closes", &run);
    assert!(run.violations.is_empty() && run.stopped);
    assert_no_repeated_job(&run);
    let whole: Vec<u64> = run.exports.iter().filter(|e| e.1 == "board").map(|e| e.3).collect();
    assert_eq!(whole, vec![0, 1, 2]);
    assert!(run.open_end < run.open_start && run.open_end == 0, "{} → {}", run.open_start, run.open_end);
    assert!(run.last["tiebreak_exhausted"].is_null());
}

// ── Unit tests: the ladder's memory per sample ──

fn model_of(text: &str) -> BoardModel {
    BoardModel::read_with_intent(&konnect_sexp::parse_sexp(text).unwrap(), &Default::default())
}

fn rung(kind: &str, nets: &[&str], basis: &str, seed: u64) -> RungRecord {
    RungRecord { kind: kind.into(), nets: s(nets), rip: Vec::new(), basis: basis.into(), rip_needed: false, order_seed: seed }
}

/// Requirement 3: a run with seed s does not mark seed t as tried. A plain
/// rung offered canonical (seed 0) is not tried by an import whose job had
/// seed 3; it is by one with seed 0. A rung offered with seed 2 is tried by
/// seed 2 only, and its record names that seed (key `|seed=2`).
#[test]
fn a_run_with_one_seed_does_not_mark_another_seed_tried() {
    let text = Board::new().text();
    let model = model_of(&text);
    let b = ladder::basis(&model, &ladder::basis_nets("plain", &s(&["/P"]), &[]));
    let offer = |seed| Event { kind: "precheck".into(), rungs_offered: vec![rung("plain", &["/P"], &b, seed)], ..Event::default() };
    let import = |seed| Event { kind: "import".into(), open_nets: s(&["/P"]), order_seed: Some(seed), job: Some("group".into()), ..Event::default() };
    let open: BTreeSet<String> = s(&["/P"]).into_iter().collect();
    let m = ladder::memory(&[offer(0), import(3)], &model, "", None, &open);
    assert!(m.tried.is_empty(), "seed 3 is not the canonical rung's run: {:?}", m.tried);
    let m = ladder::memory(&[offer(0), import(0)], &model, "", None, &open);
    assert!(m.tried_covering("plain", &open, &BTreeSet::new()).is_some());
    // An import logged before Pass 35 (no seed) is the canonical job.
    let mut old = import(0);
    old.order_seed = None;
    assert!(ladder::memory(&[offer(0), old], &model, "", None, &open).tried_covering("plain", &open, &BTreeSet::new()).is_some());
    let m = ladder::memory(&[offer(2), import(0)], &model, "", None, &open);
    assert!(m.tried.is_empty());
    let m = ladder::memory(&[offer(2), import(2)], &model, "", None, &open);
    assert_eq!(m.tried.len(), 1);
    assert_eq!(m.tried[0].rung.order_seed, 2);
    assert!(m.tried_covering("plain", &open, &BTreeSet::new()).is_none(), "a seeded record is not the canonical rung's");
    assert_eq!(ladder::rung_key(&m.tried[0].rung), "plain|/P||seed=2");
    assert_eq!(ladder::rung_key(&rung("plain", &["/P"], &b, 0)), ladder::key("plain", &s(&["/P"]), &[]), "canonical keys are the Pass 34 keys");
    assert_eq!(m.json()["tried"][0]["order_seed"], 2);
}

/// Without a route log, `previous_state.ladder` carries the seed: a tried
/// record keeps its seed, and an offered seeded rung run with
/// `rerouted: true` is a record of that seed only.
#[test]
fn previous_state_keeps_the_seed_of_each_record() {
    let text = Board::new().text();
    let model = model_of(&text);
    let open: BTreeSet<String> = s(&["/P"]).into_iter().collect();
    let b = ladder::basis(&model, &ladder::basis_nets("plain", &s(&["/P"]), &[]));
    let prev = json!({"rerouted": true, "ladder": {"tried": [{"kind": "plain", "nets": ["/P"], "rip": [], "order_seed": 4, "bases": [b]}], "offered": [{"kind": "plain", "nets": ["/P"], "rip": [], "basis": b, "order_seed": 5}]}});
    let m = ladder::memory(&[], &model, "", Some(&prev), &open);
    let seeds: BTreeSet<u64> = m.tried.iter().map(|t| t.rung.order_seed).collect();
    assert_eq!(seeds, [4, 5].into_iter().collect());
    assert!(m.tried_covering("plain", &open, &BTreeSet::new()).is_none(), "neither is the canonical rung");
}

/// `board_resample`: the start is the board before the last whole-board
/// import still in effect; its samples are every whole-board import from
/// that start (any seed, also undone ones); the checkpoint must hash to the
/// start; the next seed is the smallest unused one; a hand edit before a
/// later import makes that import a sample of another start.
#[test]
fn board_resample_reads_the_samples_of_one_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    let mut board = Board::new();
    board.write(&path);
    let start_board = board.clone();
    let start = std::fs::read_to_string(&path).unwrap();
    let start_sha = sha256_hex(&start);
    assert!(ladder::board_resample(&read(&path), &start_sha, &path).is_none(), "no whole-board import yet");
    // Seed 0 from the start.
    route_whole_board(&mut board, 0, None);
    board.write(&path);
    log_import(&path, &start, "board", 0, &[], &s(&ALL));
    let after0 = sha256_hex(&std::fs::read_to_string(&path).unwrap());
    let r = ladder::board_resample(&read(&path), &after0, &path).unwrap();
    assert_eq!(r.start, start_sha);
    assert_eq!(r.seeds(), [0].into_iter().collect());
    assert_eq!(r.next_seed(), 1);
    assert!(r.checkpoint.is_some());
    assert_eq!(r.in_progress, None);
    // Restore, seed 3 (a caller's own choice), restore, seed 1: next is 2.
    for seed in [3u64, 1] {
        std::fs::write(&path, &start).unwrap();
        log_tool(&path, "restore_checkpoint");
        let mut b = Board { next: 500 + seed as u32 * 10, ..start_board.clone() };
        route_whole_board(&mut b, seed, None);
        b.write(&path);
        log_import(&path, &start, "board", seed, &[], &s(&ALL));
    }
    let now = sha256_hex(&std::fs::read_to_string(&path).unwrap());
    let r = ladder::board_resample(&read(&path), &now, &path).unwrap();
    assert_eq!(r.seeds(), [0, 1, 3].into_iter().collect());
    assert_eq!(r.next_seed(), 2);
    assert_eq!(r.samples.len(), 3);
    // A grouped import on top does not end the descent from the start.
    let before = std::fs::read_to_string(&path).unwrap();
    log_import(&path, &before, "group", 0, &[], &s(&["/P"]));
    assert_eq!(ladder::board_resample(&read(&path), &now, &path).unwrap().start, start_sha);
    // A checkpoint that does not hash to the start is not offered.
    let mut events = read(&path);
    for e in events.iter_mut().filter(|e| e.job.as_deref() == Some("board")) {
        e.checkpoint = Some(crate::tools::board_history::write_checkpoint(&path, "(kicad_pcb (version 1))", "other", "test").unwrap());
    }
    assert!(ladder::board_resample(&events, &now, &path).unwrap().checkpoint.is_none());
    // A hand edit before the next whole-board import: another start.
    std::fs::write(&path, &start).unwrap();
    log_tool(&path, "restore_checkpoint");
    let mut b = Board { next: 900, ..start_board.clone() };
    b.hole_x = 3.0;
    b.write(&path);
    log_tool(&path, "move_parts");
    let edited = std::fs::read_to_string(&path).unwrap();
    route_whole_board(&mut b, 2, None);
    b.write(&path);
    log_import(&path, &edited, "board", 2, &[], &s(&ALL));
    let now = sha256_hex(&std::fs::read_to_string(&path).unwrap());
    let r = ladder::board_resample(&read(&path), &now, &path).unwrap();
    assert_eq!(r.start, sha256_hex(&edited));
    assert_eq!(r.seeds(), [2].into_iter().collect(), "the edited start has only its own sample");
}

/// In progress: the last pre-check offered a resample (start, seed), no
/// import ran since, and the board is that start again.
#[test]
fn a_resample_is_in_progress_only_at_its_start_before_its_import() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    let mut board = Board::new();
    board.write(&path);
    let start_board = board.clone();
    let start = std::fs::read_to_string(&path).unwrap();
    let start_sha = sha256_hex(&start);
    route_whole_board(&mut board, 0, None);
    board.write(&path);
    log_import(&path, &start, "board", 0, &[], &s(&ALL));
    append(&path, Event { kind: "precheck".into(), board_sha256: Some(sha256_hex(&board.text())), rungs_offered: vec![rung("resample", &[], &start_sha, 1)], ..Event::default() }).unwrap();
    // Not restored yet: not in progress (the resample is offered afresh).
    let r = ladder::board_resample(&read(&path), &sha256_hex(&board.text()), &path).unwrap();
    assert_eq!(r.in_progress, None);
    // Restored: in progress with seed 1; an export in between changes nothing.
    std::fs::write(&path, &start).unwrap();
    log_tool(&path, "restore_checkpoint");
    log_export(&path, "board", &[], 1);
    let r = ladder::board_resample(&read(&path), &start_sha, &path).unwrap();
    assert_eq!(r.in_progress, Some(1));
    // A hand edit at the start: no longer the start, not in progress.
    let mut b = Board { next: 700, ..start_board.clone() };
    b.hole_x = 4.0;
    assert!(ladder::board_resample(&read(&path), &sha256_hex(&b.text()), &path).is_none_or(|r| r.in_progress.is_none()));
    // After its import: a sample, not in progress.
    let mut b = Board { next: 800, ..start_board.clone() };
    route_whole_board(&mut b, 1, None);
    b.write(&path);
    log_import(&path, &start, "board", 1, &[], &s(&ALL));
    let r = ladder::board_resample(&read(&path), &sha256_hex(&b.text()), &path).unwrap();
    assert_eq!(r.in_progress, None);
    assert_eq!(r.seeds(), [0, 1].into_iter().collect());
}

/// Whole-board samples outside the route log's window are kept as
/// `sample_history`, so a long run never offers a seed again.
#[test]
fn whole_board_samples_outlive_the_log_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    Board::new().write(&path);
    append(&path, Event { kind: "import".into(), job: Some("board".into()), before_sha256: Some("S".into()), order_seed: Some(0), open_nets: s(&["/P"]), board_sha256: Some("A".into()), ..Event::default() }).unwrap();
    append(&path, Event { kind: "import".into(), job: Some("group".into()), before_sha256: Some("S".into()), order_seed: Some(0), board_sha256: Some("B".into()), ..Event::default() }).unwrap();
    for i in 0..crate::tools::route_log::MAX_EVENTS + 5 {
        append(&path, Event { kind: "tool".into(), tool: Some("refill_zones".into()), board_sha256: Some(format!("T{i}")), ..Event::default() }).unwrap();
    }
    let events = read(&path);
    let history: Vec<&Event> = events.iter().filter(|e| e.kind == "sample_history").collect();
    assert_eq!(history.len(), 1, "the whole-board import only, not the grouped one");
    assert_eq!(history[0].sample_start.as_deref(), Some("S"));
    assert_eq!(history[0].order_seed, Some(0));
    assert_eq!(history[0].open_nets, s(&["/P"]));
    assert!(history[0].board_sha256.is_none() && history[0].before_sha256.is_none(), "no place in the board-state logic");
    // A second trim keeps it once.
    append(&path, Event { kind: "tool".into(), tool: Some("refill_zones".into()), board_sha256: Some("U".into()), ..Event::default() }).unwrap();
    assert_eq!(read(&path).iter().filter(|e| e.kind == "sample_history").count(), 1);
}

/// An export event only reads the board: after a pre-check, an export
/// changes neither the "nothing happened since" reading (Pass 32 #9) nor
/// explains a hand edit that follows it.
#[test]
fn an_export_event_reads_only() {
    use crate::tools::route_log::state_since_last_precheck;
    let p = Event { kind: "precheck".into(), board_sha256: Some("A".into()), scope: Some("board".into()), open_nets: s(&["/P"]), ..Event::default() };
    let imp = Event { kind: "import".into(), board_sha256: Some("A0".into()), ..Event::default() };
    let x = Event { kind: "export".into(), exported_sha256: Some("A".into()), order_seed: Some(3), job: Some("board".into()), ..Event::default() };
    let with = state_since_last_precheck(&[imp.clone(), p.clone(), x.clone()], "A", "board").unwrap();
    let without = state_since_last_precheck(&[imp.clone(), p.clone()], "A", "board").unwrap();
    assert_eq!(with, without, "an export after the pre-check changes nothing");
    // A board matching no logged state after an export is stale, not explained.
    let stale = state_since_last_precheck(&[imp, p, x], "HAND-EDIT", "board").unwrap();
    assert_eq!(stale["source"], "route_log_stale", "{stale}");
}

/// `order_seed` is validated before anything else: negative, fractional,
/// over the maximum or not a number is refused naming the field.
#[tokio::test]
async fn export_refuses_an_invalid_order_seed() {
    let h = handler().await;
    for (i, bad) in [json!(-1), json!(1.5), json!(crate::specctra::native::MAX_ORDER_SEED + 1), json!("3")].into_iter().enumerate() {
        let r = raw(&h, i as u64 + 1, "export_specctra_dsn", json!({"board": "/nonexistent/x.kicad_pcb", "output": "/nonexistent/x.dsn", "order_seed": bad})).await;
        assert_eq!(r["isError"], true, "{bad}: {r}");
        assert!(r.to_string().contains("order_seed"), "{bad}: {r}");
    }
}

/// The served schema names order_seed with its range and default.
#[tokio::test]
async fn the_export_schema_has_order_seed() {
    let h = handler().await;
    let list = h.handle_message(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})).await.unwrap().result.unwrap();
    let tool = list["tools"].as_array().unwrap().iter().find(|t| t["name"] == "export_specctra_dsn").unwrap();
    let p = &tool["inputSchema"]["properties"]["order_seed"];
    assert_eq!(p["type"], "integer");
    assert_eq!(p["minimum"], 0);
    assert_eq!(p["maximum"], crate::specctra::native::MAX_ORDER_SEED);
    assert_eq!(p["default"], 0);
}

/// Served, without a route log (`previous_state` is the memory): the
/// schema takes the `order_seed` the reply writes into the ladder rows; a
/// seeded record does not stand for the canonical rung, so the plain rung
/// is offered (with `order_seed: 0`); run canonically, the ladder stops,
/// and with no route log no resample is offered (no checkpoint to resample
/// from), which the stop says.
#[tokio::test]
async fn previous_state_with_seeds_is_served_and_kept_apart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    std::fs::write(dir.path().join(".konnect"), "not a directory").unwrap();
    Board::new().write(&path);
    let h = handler().await;
    let p0 = call(&h, 1, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain", "{}", p0["tiebreak"]);
    let offered = &p0["rip_up_state"]["ladder"]["offered"][0];
    assert_eq!(offered["order_seed"], 0, "{offered}");
    // The caller ran the rung with seed 4 instead (its own choice).
    let mut prev = p0["rip_up_state"].clone();
    prev["ladder"]["offered"][0]["order_seed"] = json!(4);
    prev["rerouted"] = json!(true);
    let p1 = call(&h, 2, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": prev})).await;
    assert_eq!(p1["tiebreak"]["kind"], "plain", "a seed-4 run is not the canonical rung: {}", p1["tiebreak"]);
    let tried = &p1["rip_up_state"]["ladder"]["tried"];
    assert!(tried.as_array().unwrap().iter().any(|t| t["order_seed"] == 4), "{tried}");
    // Echo it back (seeded tried rows pass the schema) and run it canonically.
    let mut prev = p1["rip_up_state"].clone();
    prev["rerouted"] = json!(true);
    let p2 = call(&h, 3, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": prev})).await;
    assert!(p2["tiebreak"].is_null(), "{}", p2["tiebreak"]);
    let ex = &p2["tiebreak_exhausted"];
    assert_eq!(ex["resample"]["available"], false, "{ex}");
    assert!(ex["resample"]["why"].as_str().is_some_and(|w| !w.is_empty()), "{ex}");
}

/// Requirement 1 through dispatch, KiCad closed (KiCad's exporter on the
/// saved file): no `order_seed` and `order_seed: 0` write the same job
/// (KiCad's exporter names its temporary file on the DSN's first line, the
/// only difference between any two exports) and the same manifest less its
/// DSN hash, with no `order_seed` key; a seed writes a permutation of that
/// job, the manifest names the seed and hashes the seeded DSN, the reply
/// echoes the seed, and the same seed again writes the same job. Every
/// export is logged with its seed, the first one starting the route log
/// (review L6), and a repeat of one job is flagged.
#[tokio::test]
#[ignore = "needs kicad-cli and KiCad's Python"]
async fn a_seeded_export_through_dispatch_permutes_the_canonical_job_only() {
    use crate::tools::pass31_tests::{call as call31, handler_with, kicad_cli, two_part_board};
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, two_part_board()).unwrap();
    let h = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass35.sock").await;
    let export = |name: &str, seed: Option<u64>| {
        let dsn = dir.path().join(name);
        let mut args = json!({"board": board, "output": dsn});
        if let Some(s) = seed {
            args["order_seed"] = json!(s);
        }
        let h = &h;
        async move {
            let (err, reply) = call31(h, "export_specctra_dsn", args).await;
            assert!(!err, "{reply}");
            let text = std::fs::read_to_string(&dsn).unwrap();
            let manifest: Value = serde_json::from_str(&std::fs::read_to_string(dsn.with_extension("dsn.konnect.json")).unwrap()).unwrap();
            (reply, text, manifest)
        }
    };
    let body = |t: &str| t.split_once('\n').unwrap().1.to_string();
    let without = |mut m: Value| {
        m.as_object_mut().unwrap().remove("dsn_sha256");
        m
    };
    let (r_none, d_none, m_none) = export("none.dsn", None).await;
    let (r_zero, d_zero, m_zero) = export("zero.dsn", Some(0)).await;
    assert_eq!(body(&d_none), body(&d_zero));
    assert!(m_none.get("order_seed").is_none() && m_zero.get("order_seed").is_none());
    assert_eq!(without(m_none.clone()), without(m_zero));
    assert_eq!((r_none["order_seed"].clone(), r_zero["order_seed"].clone()), (json!(0), json!(0)));
    // Review L6: the first export started the route log; no seed and seed 0
    // are one job, so the second is flagged.
    assert!(r_none.get("repeated_job").is_none(), "{r_none}");
    assert_eq!(r_zero["repeated_job"]["order_seed"], 0, "{r_zero}");
    // The first seed that moves something on this small job (two places,
    // two image pins): the served export is the seeded canonical job.
    let seed = (1u64..64).find(|s| body(&crate::specctra::native::seeded_dsn(&d_none, *s)) != body(&d_none)).expect("some seed permutes the job");
    assert!(seed < 3, "seeds 3 and 4 are used below as new jobs: {seed}");
    let (r_3, d_3, m_3) = export("three.dsn", Some(seed)).await;
    assert_eq!(r_3["order_seed"], seed);
    assert_eq!(m_3["order_seed"], seed);
    assert_eq!(m_3["dsn_sha256"], json!(sha256_hex(&d_3)));
    assert_ne!(body(&d_3), body(&d_none));
    assert_eq!(body(&d_3), body(&crate::specctra::native::seeded_dsn(&d_none, seed)), "the seed is a permutation of the canonical job");
    let words = |t: &str| {
        let mut w: Vec<String> = body(t).split_whitespace().map(str::to_string).collect();
        w.sort();
        w
    };
    assert_eq!(words(&d_3), words(&d_none), "same items, other order");
    assert!(r_3.get("repeated_job").is_none(), "{r_3}");
    let (r_3b, d_3b, _) = export("three-again.dsn", Some(seed)).await;
    assert_eq!(body(&d_3b), body(&d_3), "deterministic");
    assert_eq!(r_3b["repeated_job"]["order_seed"], seed, "{r_3b}");
    // After another logged call, the same: logged, and a repeat is flagged.
    append(&board, Event { kind: "tool".into(), tool: Some("lock_routing".into()), ..Event::default() }).unwrap();
    let (first, _, _) = export("log1.dsn", Some(3)).await;
    assert!(first.get("repeated_job").is_none(), "{first}");
    let (again, _, _) = export("log2.dsn", Some(3)).await;
    assert_eq!(again["repeated_job"]["order_seed"], 3, "{again}");
    let (other, _, _) = export("log3.dsn", Some(4)).await;
    assert!(other.get("repeated_job").is_none(), "{other}");
    let exports: Vec<Event> = read(&board).into_iter().filter(|e| e.kind == "export").collect();
    assert_eq!(exports.iter().map(|e| e.order_seed.unwrap()).collect::<Vec<_>>(), vec![0, 0, seed, seed, 3, 3, 4]);
    assert!(exports.iter().all(|e| e.job.as_deref() == Some("board") && e.exported_sha256.as_deref() == Some(sha256_hex(&two_part_board()).as_str())));
}

/// The tool's whole advice, followed as the live driver does
/// (`reviews/pass35-artefacts/live/follow.py`): `undo_last_round` first,
/// then a rip-up that is not marked as the tiebreak's fallback, then the
/// tiebreak; stop on `stop_rip_up` or when nothing is offered. `grouped`
/// decides what a grouped job routes (by call count), `sample` what a
/// whole-board sample leaves open (by seed). Returns the transcript and the
/// pre-check replies.
async fn follow_all(grouped: impl Fn(usize, &[String]) -> Vec<&'static str>, sample: impl Fn(u64) -> Vec<&'static str>) -> (Vec<String>, Vec<Value>, Vec<(String, Vec<String>, u64)>) {
    follow_all_q(grouped, sample, |_| "F.Cu").await
}

/// [`follow_all`] where the whole-board sample with seed s routes /Q on
/// `qlayer(s)`: "alt" is another path (two segments), so a sample differs
/// from the last in a net that is no rung's own (review M2, `review_r2`).
async fn follow_all_q(grouped: impl Fn(usize, &[String]) -> Vec<&'static str>, sample: impl Fn(u64) -> Vec<&'static str>, qlayer: impl Fn(u64) -> &'static str) -> (Vec<String>, Vec<Value>, Vec<(String, Vec<String>, u64)>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let start_board = Board::new();
    start_board.write(&path);
    let h = handler().await;
    let args = json!({"board": path, "airwires": "mst"});
    let seg = |net: &str| match net {
        "/P" => ((5.0, 5.0), (25.0, 25.0)),
        "/P2" => ((12.0, 7.0), (25.0, 27.0)),
        _ => ((5.0, 27.0), (25.0, 3.0)),
    };
    let mut board = start_board.clone();
    let mut exports = Vec::new();
    let whole = |board: &mut Board, seed: u64, exports: &mut Vec<(String, Vec<String>, u64)>| {
        let before = std::fs::read_to_string(&path).unwrap();
        let x = log_export(&path, "board", &[], seed);
        exports.push((x.0.clone(), x.2, x.3));
        let open: Vec<&str> = sample(seed);
        for n in ALL.iter().filter(|n| !open.contains(n)) {
            let (a, b) = seg(n);
            if *n == "/Q" && qlayer(seed) == "alt" {
                board.add(n, (5.0, 27.0), (15.0, 16.0), "F.Cu");
                board.add(n, (15.0, 16.0), (25.0, 3.0), "F.Cu");
            } else {
                board.add(n, a, b, "F.Cu");
            }
        }
        board.write(&path);
        let routed: Vec<&str> = ALL.iter().copied().filter(|n| !open.contains(n)).collect();
        log_import(&path, &before, "board", seed, &s(&routed), &s(&open));
    };
    whole(&mut board, 0, &mut exports);
    let mut transcript = Vec::new();
    let mut replies = Vec::new();
    let mut groups = 0;
    let mut round_start: Option<Board> = None;
    for id in 1..60u64 {
        let p = call(&h, id, "check_routability", args.clone()).await;
        let acts: BTreeMap<String, Value> = p["needs_action"].as_array().unwrap().iter().filter_map(|a| Some((a["action"].as_str()?.to_string(), a.clone()))).collect();
        let tb = p["tiebreak"].clone();
        transcript.push(format!("{id:>2} open {:?} actions {:?} tiebreak {} {} seed {} exhausted {}", strs(&p["rip_up_state"]["open_nets"]), acts.keys().collect::<Vec<_>>(), tb["kind"], tb["nets"], tb["order_seed"], !p["tiebreak_exhausted"].is_null()));
        replies.push(p.clone());
        // Review L4 (MUT_RESAMPLE_ON_WORSE): never a resample while a round
        // is to be undone (the undo comes first; the sample's start is not
        // this round's start).
        if acts.contains_key("undo_last_round") && tb["kind"] == "resample" {
            transcript.push("   VIOLATION: a resample offered beside undo_last_round".into());
        }
        // Review M3: never open nets with nothing to do.
        if !strs(&p["rip_up_state"]["open_nets"]).is_empty() && acts.is_empty() && tb.is_null() && p["tiebreak_exhausted"].is_null() {
            transcript.push(format!("   VIOLATION: open nets and nothing to do: {}", p["recommendation"]));
        }
        // Every rip-up-and-route the tool offers (followed or not, fallback
        // or not) must not rebuild a job already exported.
        for a in p["needs_action"].as_array().unwrap().iter().filter(|a| a["action"] == "route_with_neighbours") {
            let rips: BTreeSet<String> = strs(&a["rip_up_args"]["nets"]).into_iter().collect();
            let mut after = board.clone();
            after.items.retain(|(n, _)| !rips.contains(n));
            let job = (sha256_hex(&after.text()), strs(&a["then_route_group"]), 0u64);
            if exports.contains(&job) {
                transcript.push(format!("   VIOLATION: route_with_neighbours {rips:?} → {:?} is a job already exported", job.1));
            }
        }
        if acts.contains_key("undo_last_round") {
            let Some(b) = round_start.take() else { transcript.push("undo with no round to undo".into()); break };
            board = Board { next: board.next + 10, ..b };
            board.write(&path);
            log_tool(&path, "restore_checkpoint");
            transcript.push("   undo_last_round".into());
            continue;
        }
        let step = acts.get("rip_up_and_reroute").or(acts.get("route_with_neighbours")).filter(|a| !(tb.is_object() && a["fallback_for"].as_str().is_some_and(|f| f.contains("use it only if"))));
        if acts.contains_key("stop_rip_up") && tb.is_null() {
            transcript.push("   stop_rip_up".into());
            break;
        }
        if let Some(a) = step {
            let rips: BTreeSet<String> = if a["rip_up_args"].is_object() {
                strs(&a["rip_up_args"]["nets"]).into_iter().collect()
            } else {
                a["rip_up_nets"].as_array().unwrap().iter().filter_map(|r| r["net"].as_str().map(str::to_string)).collect()
            };
            round_start = Some(board.clone());
            let had: BTreeSet<String> = board.items.iter().filter(|(n, _)| rips.contains(n)).map(|(n, _)| n.clone()).collect();
            board.items.retain(|(n, _)| !rips.contains(n));
            board.write(&path);
            let text = std::fs::read_to_string(&path).unwrap();
            append(&path, Event { kind: "rip_up".into(), nets: had.into_iter().collect(), board_sha256: Some(sha256_hex(&text)), ..Event::default() }).unwrap();
            let group = strs(&a["then_route_group"]);
            let before = std::fs::read_to_string(&path).unwrap();
            let x = log_export(&path, "group", &group, 0);
            exports.push((x.0.clone(), x.2, x.3));
            groups += 1;
            let routes = grouped(groups, &group);
            for n in &routes {
                let (a, b) = seg(n);
                board.add(n, a, b, "F.Cu");
            }
            board.write(&path);
            let still: Vec<String> = group.iter().filter(|n| !routes.contains(&n.as_str())).cloned().collect();
            log_import(&path, &before, "group", 0, &s(&routes), &still);
            transcript.push(format!("   {} {rips:?} group {group:?} on {} routed {routes:?}", a["action"].as_str().unwrap(), &x.0[..8]));
            continue;
        }
        if tb.is_null() {
            break;
        }
        let kind = tb["kind"].as_str().unwrap().to_string();
        if kind == "resample" {
            let seed = tb["export_args"]["order_seed"].as_u64().unwrap();
            if tb["in_progress"] != true {
                let cp = tb["restore_args"]["checkpoint"].as_str().unwrap().to_string();
                std::fs::write(&path, crate::tools::board_history::checkpoint_board_text(&path, &cp).unwrap()).unwrap();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), start_board.text());
                board = Board { next: board.next + 10, ..start_board.clone() };
                log_tool(&path, "restore_checkpoint");
            }
            whole(&mut board, seed, &mut exports);
            round_start = None;
            transcript.push(format!("   resample seed {seed}"));
            continue;
        }
        let nets = strs(&tb["nets"]);
        round_start = Some(board.clone());
        if kind == "neighbours" && tb["in_progress"] != true {
            let rips: BTreeSet<String> = strs(&tb["rip_up"]["args"]["nets"]).into_iter().collect();
            let had: BTreeSet<String> = board.items.iter().filter(|(n, _)| rips.contains(n)).map(|(n, _)| n.clone()).collect();
            board.items.retain(|(n, _)| !rips.contains(n));
            board.write(&path);
            if !had.is_empty() {
                let text = std::fs::read_to_string(&path).unwrap();
                append(&path, Event { kind: "rip_up".into(), nets: had.into_iter().collect(), board_sha256: Some(sha256_hex(&text)), ..Event::default() }).unwrap();
            }
        }
        let before = std::fs::read_to_string(&path).unwrap();
        let x = log_export(&path, "group", &nets, 0);
        exports.push((x.0.clone(), x.2, x.3));
        groups += 1;
        let routes = grouped(groups, &nets);
        for n in &routes {
            let (a, b) = seg(n);
            board.add(n, a, b, "F.Cu");
        }
        board.write(&path);
        let still: Vec<String> = nets.iter().filter(|n| !routes.contains(&n.as_str())).cloned().collect();
        log_import(&path, &before, "group", 0, &s(&routes), &still);
        transcript.push(format!("   {kind} {nets:?} on {} routed {routes:?}", &x.0[..8]));
    }
    (transcript, replies, exports)
}

/// Requirement 4, the live run 2026-12-03 (b6ba424): the canonical
/// whole-board sample left two nets open, the plain rung closed one, the
/// resample (seed 1) left two other nets open. The pre-check then compared
/// the sample with the round before it: `undo_last_round` (back to the
/// unrouted start), then `stop_rip_up`, and no tiebreak. A resample round is
/// a new sample from the start: no undo, no stop, no "grouped pass failed"
/// fallback; the ladder goes on with the sample's own open nets, every seed
/// is new, and no job is exported twice.
#[tokio::test]
async fn a_resample_that_leaves_other_nets_open_is_not_a_round_to_undo() {
    let (transcript, replies, exports) = follow_all(
        |n, nets| if n == 1 && nets.iter().any(|x| x == "/P") { vec!["/P"] } else { vec![] },
        |seed| if seed == 0 { vec!["/P", "/P2"] } else if seed == 3 { vec![] } else { vec!["/P", "/Q"] },
    )
    .await;
    let t = transcript.join("\n");
    eprintln!("{t}");
    assert!(!t.contains("VIOLATION"), "{t}");
    // The check right after each resample: no undo, no stop, and a next
    // step (a rung, the next sample, or done).
    for (k, line) in transcript.iter().enumerate().filter(|(_, l)| l.contains("   resample seed")) {
        let next = transcript.get(k + 1).expect("a check follows each resample");
        assert!(!next.contains("undo_last_round") && !next.contains("stop_rip_up"), "{line} → {next}\n{t}");
    }
    assert!(t.contains("resample seed 1") && t.contains("resample seed 3"), "{t}");
    assert!(replies.last().unwrap()["rip_up_state"]["open_nets"].as_array().unwrap().is_empty(), "seed 3 closes everything: {t}");
    let mut seen = BTreeSet::new();
    let twice: Vec<_> = exports.iter().filter(|e| !seen.insert((*e).clone())).collect();
    assert!(twice.is_empty(), "a job exported twice: {twice:?}\n{t}");
}

/// The board run 2026-12-03 on e392e53: the plain rung routed nothing, the
/// rip-up fallback made it worse (undo), and the ladder stopped. With the
/// whole-board pass logged, the resample comes after the undo instead of
/// the stop, and every seed is new.
#[tokio::test]
async fn after_an_undone_rip_up_round_the_resample_is_offered() {
    let (transcript, _replies, exports) = follow_all(|_, _| vec![], |seed| if seed == 0 { vec!["/P", "/P2"] } else { vec!["/P", "/Q"] }).await;
    let t = transcript.join("\n");
    eprintln!("{t}");
    assert!(!t.contains("VIOLATION"), "{t}");
    assert!(t.contains("resample seed 1"), "{t}");
    // Where the resample is offered, the hand-routing rows are its fallback
    // and the recommendation leads with the resample.
    for p in _replies.iter().filter(|p| p["tiebreak"]["kind"] == "resample") {
        assert!(p["recommendation"].as_str().unwrap().contains("new sample of the whole-board pass"), "{}", p["recommendation"]);
        for a in p["needs_action"].as_array().unwrap().iter().filter(|a| matches!(a["action"].as_str(), Some("route_by_hand" | "stop_rip_up"))) {
            assert!(a["fallback_for"].as_str().is_some_and(|f| f.contains("resample")), "{a}");
        }
    }
    let mut seen = BTreeSet::new();
    assert!(exports.iter().all(|e| seen.insert(e.clone())), "a job exported twice: {t}");
}

// ───────────── Fix round (Opus review 2026-12-03: M1–M3, L1–L6) ─────────────

fn line(p: &Value) -> String {
    format!(
        "verdict {} open {:?} tiebreak {} {} seed {} in_progress {} exhausted {} actions {:?}",
        p["verdict"],
        strs(&p["rip_up_state"]["open_nets"]),
        p["tiebreak"]["kind"],
        p["tiebreak"]["nets"],
        p["tiebreak"]["order_seed"],
        p["tiebreak"]["in_progress"],
        !p["tiebreak_exhausted"].is_null(),
        p["needs_action"].as_array().unwrap().iter().map(|a| format!("{}{}", a["action"].as_str().unwrap_or("?"), if a.get("fallback_for").is_some() { "(fb)" } else { "" })).collect::<Vec<_>>()
    )
}

/// Board X, a pre-check, then the canonical whole-board sample from the
/// start with `routed` laid on F.Cu (and /Q also on B.Cu when `q_both`, so
/// /P's airwire is blocked on every layer) and the rest open.
async fn start_with_sample(dir: &Path, routed: &[&str], q_both: bool) -> (std::path::PathBuf, crate::mcp::handler::McpHandler, Board, Board) {
    let path = dir.join("X.kicad_pcb");
    std::fs::write(dir.join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let start = Board::new();
    start.write(&path);
    let h = handler().await;
    let _ = call(&h, 1, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    let mut b = start.clone();
    let before = std::fs::read_to_string(&path).unwrap();
    log_export(&path, "board", &[], 0);
    for n in routed {
        match *n {
            "/P" => b.add("/P", (5.0, 5.0), (25.0, 25.0), "F.Cu"),
            "/P2" => b.add("/P2", (12.0, 7.0), (25.0, 27.0), "F.Cu"),
            _ => {
                b.add("/Q", (5.0, 27.0), (25.0, 3.0), "F.Cu");
                if q_both {
                    b.add("/Q", (5.0, 27.0), (25.0, 3.0), "B.Cu");
                }
            }
        }
    }
    b.write(&path);
    let open: Vec<&str> = ALL.iter().copied().filter(|n| !routed.contains(n)).collect();
    log_import(&path, &before, "board", 0, &s(routed), &s(&open));
    (path, h, start, b)
}

/// A grouped pass of `nets` on the board as it is (rip-up done by the
/// caller), routing `routes`.
fn grouped_pass(path: &Path, board: &mut Board, nets: &[String], routes: &[&str]) {
    let before = std::fs::read_to_string(path).unwrap();
    log_export(path, "group", nets, 0);
    for n in routes {
        match *n {
            "/P" => board.add("/P", (5.0, 5.0), (25.0, 25.0), "F.Cu"),
            "/P2" => board.add("/P2", (12.0, 7.0), (25.0, 27.0), "F.Cu"),
            _ => board.add("/Q", (5.0, 27.0), (25.0, 3.0), "F.Cu"),
        }
    }
    board.write(path);
    let still: Vec<String> = nets.iter().filter(|n| !routes.contains(&n.as_str())).cloned().collect();
    log_import(path, &before, "group", 0, &s(routes), &still);
}

fn rip(path: &Path, board: &mut Board, nets: &BTreeSet<String>) {
    let had: BTreeSet<String> = board.items.iter().filter(|(n, _)| nets.contains(n)).map(|(n, _)| n.clone()).collect();
    board.items.retain(|(n, _)| !nets.contains(n));
    board.write(path);
    if !had.is_empty() {
        let text = std::fs::read_to_string(path).unwrap();
        append(path, Event { kind: "rip_up".into(), nets: had.into_iter().collect(), board_sha256: Some(sha256_hex(&text)), ..Event::default() }).unwrap();
    }
}

/// Review M1, the live eth run's pre-checks 4 and 5: a plain rung that
/// routes nothing, its rip-up fallback that makes it worse, the undo; the
/// next check stops the rip-up rounds and offers the resample. Its
/// recommendation must lead with the resample (build.py and an AI read
/// the first sentence), the stop row being its fallback. After the
/// resample's restore, nothing claims a rip-up of the restored start was
/// "tried and undone".
#[tokio::test]
async fn while_the_resample_is_the_tiebreak_the_advice_leads_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let (path, h, start, mut board) = start_with_sample(dir.path(), &["/Q"], true).await;
    let mut id = 10;
    macro_rules! check {
        ($h:expr) => {{
            id += 1;
            call($h, id, "check_routability", json!({"board": path, "airwires": "mst"})).await
        }};
    }
    let mut seen_stop_with_resample = false;
    let mut transcript = Vec::new();
    let mut board_before_round: Option<Board> = None;
    for _ in 0..12 {
        let p = check!(&h);
        transcript.push(line(&p));
        let acts = p["needs_action"].as_array().unwrap().clone();
        let tb = p["tiebreak"].clone();
        if tb["kind"] == "resample" {
            let rec = p["recommendation"].as_str().unwrap();
            let lead = rec.find("whole-board").unwrap_or(usize::MAX);
            for word in ["Stop ripping up", "by hand", "route_path"] {
                assert!(rec.find(word).is_none_or(|i| i > lead), "the recommendation leads with '{word}', not the resample: {rec}\n{}", transcript.join("\n"));
            }
            assert!(!rec.contains("Stop ripping up"), "{rec}");
            for a in acts.iter().filter(|a| matches!(a["action"].as_str(), Some("stop_rip_up" | "route_by_hand"))) {
                assert!(a["fallback_for"].as_str().is_some_and(|f| f.contains("resample")), "{a}");
            }
            seen_stop_with_resample |= acts.iter().any(|a| a["action"] == "stop_rip_up");
            // Follow it: restore the start, then check before the export.
            if tb["in_progress"] != true {
                let cp = tb["restore_args"]["checkpoint"].as_str().unwrap().to_string();
                std::fs::write(&path, crate::tools::board_history::checkpoint_board_text(&path, &cp).unwrap()).unwrap();
                log_tool(&path, "restore_checkpoint");
                let pm = check!(&h);
                transcript.push(format!("after the restore: {}", line(&pm)));
                assert_eq!(pm["tiebreak"]["in_progress"], true, "{}", transcript.join("\n"));
                assert!(pm["recommendation"].as_str().unwrap().starts_with("The whole-board resample"), "{}", pm["recommendation"]);
                assert!(!pm["needs_action"].as_array().unwrap().iter().any(|a| a["action"] == "stop_rip_up"), "a false stop_rip_up after the restore: {}", pm["needs_action"]);
                assert!(!pm.to_string().contains("tried and undone"), "{}", pm["rip_up_state"]);
                assert!(strs(&pm["rip_up_state"]["tried"]).is_empty(), "{}", pm["rip_up_state"]);
            }
            break;
        }
        if acts.iter().any(|a| a["action"] == "undo_last_round") {
            board = board_before_round.take().unwrap();
            board.write(&path);
            log_tool(&path, "restore_checkpoint");
            continue;
        }
        if let Some(a) = acts.iter().find(|a| a["action"] == "rip_up_and_reroute" && a["fallback_for"].as_str().is_some_and(|f| f.contains("applies now"))) {
            board_before_round = Some(board.clone());
            let rips: BTreeSet<String> = a["rip_up_nets"].as_array().unwrap().iter().filter_map(|r| r["net"].as_str().map(str::to_string)).collect();
            rip(&path, &mut board, &rips);
            grouped_pass(&path, &mut board, &strs(&a["then_route_group"]), &[]);
            continue;
        }
        if tb["kind"] == "plain" {
            grouped_pass(&path, &mut board, &strs(&tb["nets"]), &[]);
            continue;
        }
        panic!("unexpected step: {}\n{}", line(&p), transcript.join("\n"));
    }
    eprintln!("{}", transcript.join("\n"));
    let _ = start;
    assert!(seen_stop_with_resample, "the scenario reaches a stop_rip_up beside the resample:\n{}", transcript.join("\n"));
}

/// The grouped rounds (rungs and rip-up rounds) between the import of
/// whole-board sample `k` and the next sample.
fn grouped_on_sample(transcript: &[String], k: u64) -> usize {
    let from = if k == 0 { 0 } else { transcript.iter().position(|l| l.contains(&format!("resample seed {k}"))).map_or(transcript.len(), |i| i + 1) };
    transcript[from..]
        .iter()
        .take_while(|l| !l.contains("   resample seed"))
        .filter(|l| l.starts_with("   plain") || l.starts_with("   neighbours") || l.starts_with("   rip_up_and_reroute") || l.starts_with("   route_with_neighbours"))
        .count()
}

/// Review M2 (the reviewer's `review_r2`): a grouped rung tried on one
/// whole-board sample is another job on a sample that routed another net
/// otherwise (/Q on another path: other obstacles), so the ladder runs the
/// rungs again on that sample before the next seed. On a sample whose rest
/// of the job is one a sample already had (seed 2 routes /Q as seed 0 did),
/// the rungs run there are the same jobs and are not run again. No job is
/// exported twice, and the stop comes at the cap.
#[tokio::test]
async fn a_rung_tried_on_one_whole_board_sample_is_new_on_another() {
    let (transcript, replies, exports) = follow_all_q(|_, _| vec![], |_| vec!["/P", "/P2"], |seed| if seed % 2 == 0 { "F.Cu" } else { "alt" }).await;
    let t = transcript.join("\n");
    eprintln!("{t}");
    assert!(!t.contains("VIOLATION"), "{t}");
    let per: Vec<usize> = (0..=crate::tools::routability::RESAMPLE_CAP as u64).map(|k| grouped_on_sample(&transcript, k)).collect();
    eprintln!("grouped rounds per sample: {per:?}");
    assert!(per[0] > 0 && per[1] > 0, "sample 1 (/Q on another path) is another job for every rung: {per:?}\n{t}");
    // Sample 2 routes /Q as sample 0 did: every rung that applies there ran
    // on sample 0 with this very rest of the job. (A later sample may still
    // run a rung no earlier sample with its rest ran: sample 3 has sample
    // 1's rest, where the plain rung was not offered; the export check
    // below is what rules out a repeat.)
    assert_eq!(per[2], 0, "sample 2 repeats sample 0's rest of the job: {per:?}\n{t}");
    let whole: Vec<u64> = exports.iter().filter(|e| e.1.is_empty()).map(|e| e.2).collect();
    assert_eq!(whole, (0..=crate::tools::routability::RESAMPLE_CAP as u64).collect::<Vec<_>>(), "{t}");
    let mut seen = BTreeSet::new();
    assert!(exports.iter().all(|e| seen.insert(e.clone())), "a job exported twice: {t}");
    assert!(!replies.last().unwrap()["tiebreak_exhausted"].is_null(), "{t}");
}

/// Review M2, the other side: every sample routes /Q the same way (only its
/// KIIDs differ), so a rung's job on sample 1 is byte for byte the job it
/// ran on sample 0 (same own basis, same rest): not run again.
#[tokio::test]
async fn a_rung_whose_job_is_the_same_on_another_sample_is_not_run_again() {
    let (transcript, _replies, exports) = follow_all(|_, _| vec![], |_| vec!["/P", "/P2"]).await;
    let t = transcript.join("\n");
    eprintln!("{t}");
    assert!(!t.contains("VIOLATION"), "{t}");
    let per: Vec<usize> = (0..=crate::tools::routability::RESAMPLE_CAP as u64).map(|k| grouped_on_sample(&transcript, k)).collect();
    assert!(per[0] > 0 && per[1..].iter().all(|&n| n == 0), "{per:?}\n{t}");
    let mut seen = BTreeSet::new();
    assert!(exports.iter().all(|e| seen.insert(e.clone())), "a job exported twice: {t}");
}

/// Review L1 (the reviewer's `review_r8`): the caller restores the sampled
/// start itself (the build's second attempt, an AI's own retry), with no
/// resample offered. The advice names the next unused seed, in progress
/// (no restore needed), never the seed-0 job again.
#[tokio::test]
async fn back_at_a_sampled_start_the_advice_names_the_next_seed() {
    let dir = tempfile::tempdir().unwrap();
    let (path, h, start, _b) = start_with_sample(dir.path(), &["/Q"], false).await;
    std::fs::write(&path, start.text()).unwrap();
    log_tool(&path, "restore_checkpoint");
    let p = call(&h, 20, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("{}\n{}", line(&p), p["recommendation"]);
    assert_eq!(p["tiebreak"]["kind"], "resample", "{}", line(&p));
    assert_eq!(p["tiebreak"]["order_seed"], 1, "{}", line(&p));
    assert_eq!(p["tiebreak"]["in_progress"], true);
    assert_eq!(p["tiebreak"]["export_args"]["order_seed"], 1);
    assert!(p["recommendation"].as_str().unwrap().contains("order_seed 1"), "{}", p["recommendation"]);
    // Followed: seed 1 from the start, a sample of that start.
    let before = std::fs::read_to_string(&path).unwrap();
    log_export(&path, "board", &[], 1);
    let mut b = Board { next: 500, ..start.clone() };
    b.add("/Q", (5.0, 27.0), (6.0, 27.0), "B.Cu");
    b.write(&path);
    log_import(&path, &before, "board", 1, &[], &s(&ALL));
    let r = ladder::board_resample(&read(&path), &sha256_hex(&b.text()), &path).unwrap();
    assert_eq!(r.seeds(), BTreeSet::from([0, 1]));
    assert!(r.just_sampled, "the offer made it a resample round");
    // Back at the start again: seed 2.
    std::fs::write(&path, start.text()).unwrap();
    log_tool(&path, "restore_checkpoint");
    let p = call(&h, 21, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    assert_eq!(p["tiebreak"]["order_seed"], 2, "{}", line(&p));
}

/// Review L1 at the cap: back at a start whose samples used every resample
/// the cap allows, nothing is offered in progress, and the recommendation
/// says a used seed repeats its job and names the best sample to replay.
#[tokio::test]
async fn back_at_a_start_with_the_cap_used_the_advice_names_the_best_sample() {
    let dir = tempfile::tempdir().unwrap();
    let (path, h, start, _b) = start_with_sample(dir.path(), &["/Q"], false).await;
    let cap = crate::tools::routability::RESAMPLE_CAP as u64;
    for seed in 1..=cap {
        std::fs::write(&path, start.text()).unwrap();
        let before = start.text();
        let mut b = Board { next: 600 + 10 * seed as u32, ..start.clone() };
        b.add("/Q", (5.0, 27.0), (25.0, 3.0), "F.Cu");
        let open: Vec<&str> = if seed == 4 { vec!["/P2"] } else { vec!["/P", "/P2"] };
        if seed == 4 {
            b.add("/P", (5.0, 5.0), (25.0, 25.0), "F.Cu");
        }
        b.write(&path);
        log_import(&path, &before, "board", seed, &[], &s(&open));
    }
    std::fs::write(&path, start.text()).unwrap();
    log_tool(&path, "restore_checkpoint");
    let p = call(&h, 30, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("{}\n{}", line(&p), p["recommendation"]);
    assert_ne!(p["tiebreak"]["kind"], "resample", "{}", line(&p));
    let rec = p["recommendation"].as_str().unwrap();
    assert!(rec.contains("cap") && rec.contains("best sample was order_seed 4") && rec.contains("repeated_job"), "{rec}");
}

/// Review M3 (the reviewer's live eth chain): after a whole-board sample, a
/// grouped round of other nets closes one open net and leaves another that
/// no rung record covers and no lone action names (it was not in that
/// round's job). Before the fix the reply was `fine`/`tight` with nothing
/// in needs_action and no tiebreak, while resamples were left. Now the
/// resample is next whenever no grouped step is left.
#[tokio::test]
async fn open_nets_with_no_grouped_step_left_get_the_resample() {
    let dir = tempfile::tempdir().unwrap();
    // Sample 0 routes /Q and /P; /P2 stays open.
    let (path, h, _start, mut board) = start_with_sample(dir.path(), &["/Q", "/P"], false).await;
    let p = call(&h, 39, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("after the sample: {}", line(&p));
    // A grouped round of /Q only (rip it up, route it again): /P2 is in no
    // job since that check.
    rip(&path, &mut board, &BTreeSet::from(["/Q".to_string()]));
    grouped_pass(&path, &mut board, &s(&["/Q"]), &["/Q"]);
    let p = call(&h, 40, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("{}\n{}", line(&p), p["recommendation"]);
    let open = strs(&p["rip_up_state"]["open_nets"]);
    let nothing = p["needs_action"].as_array().unwrap().is_empty() && p["tiebreak"].is_null() && p["tiebreak_exhausted"].is_null();
    assert!(!(open.contains(&"/P2".to_string()) && nothing), "open nets and nothing to do: {}", line(&p));
    if p["tiebreak"]["kind"] == "resample" {
        assert_eq!(p["tiebreak"]["order_seed"], 1);
        assert!(!p["recommendation"].as_str().unwrap().contains("autoroute."), "{}", p["recommendation"]);
    }
}

/// Review M3, the grouped-only flow (no whole-board sample to resample):
/// open nets after a reroute that nothing in needs_action or the tiebreak
/// names get a concrete grouped pass, not "autoroute".
#[tokio::test]
async fn open_nets_with_no_sample_to_resample_get_a_grouped_pass() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let mut board = Board::new();
    board.write(&path);
    let h = handler().await;
    let _ = call(&h, 1, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    // A grouped pass of /Q and /P2 routes both; /P was in no job.
    grouped_pass(&path, &mut board, &s(&["/Q", "/P2"]), &["/Q", "/P2"]);
    let p = call(&h, 2, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    let rec = p["recommendation"].as_str().unwrap();
    assert_eq!(p["verdict"], "fine", "{}", line(&p));
    assert_eq!(strs(&p["rip_up_state"]["open_nets"]), s(&["/P"]), "{}", line(&p));
    let nothing = p["needs_action"].as_array().unwrap().is_empty() && p["tiebreak"].is_null() && p["tiebreak_exhausted"].is_null();
    assert!(nothing, "no sample to resample and no action: {}", line(&p));
    assert!(rec.contains("1 net(s) are still open after the last reroute (/P)") && rec.contains(r#"export_specctra_dsn with nets ["/P"]"#), "{rec}");
    assert!(!rec.contains("autoroute."), "{rec}");
}

/// Review M2 follow-up: a whole-board import is not a run of a grouped rung
/// offered before it, even when its job holds the rung's nets and leaves
/// them open; a grouped import of the same nets is.
#[test]
fn a_whole_board_import_is_not_a_run_of_a_rung_offered_before_it() {
    let text = Board::new().text();
    let model = model_of(&text);
    let b = ladder::basis(&model, &ladder::basis_nets("plain", &s(&["/P"]), &[]));
    let offer = Event { kind: "precheck".into(), rungs_offered: vec![rung("plain", &["/P"], &b, 0)], ..Event::default() };
    let import = |job: &str| Event { kind: "import".into(), nets: s(&["/Q"]), open_nets: s(&["/P"]), order_seed: Some(0), job: Some(job.into()), ..Event::default() };
    let open: BTreeSet<String> = s(&["/P"]).into_iter().collect();
    let m = ladder::memory(&[offer.clone(), import("board")], &model, "", None, &open);
    assert!(m.tried.is_empty(), "the whole-board pass did not run the plain rung: {:?}", m.tried);
    let m = ladder::memory(&[offer, import("group")], &model, "", None, &open);
    assert!(m.tried_covering("plain", &open, &BTreeSet::new()).is_some());
}

/// Review L3 (MUT_BEST_MAX): the best sample is the one that left the
/// fewest job nets open, the first on a tie.
#[test]
fn the_best_sample_left_the_fewest_nets_open() {
    let sample = |seed: u64, open: &[&str]| ladder::Sample { order_seed: seed, open_after: s(open) };
    let r = ladder::BoardResample { samples: vec![sample(0, &["/A", "/B", "/C"]), sample(1, &["/A"]), sample(2, &["/B", "/C"]), sample(3, &["/C"])], ..Default::default() };
    assert_eq!(r.best().unwrap().order_seed, 1);
    assert_eq!(r.next_seed(), 4);
}

/// Review L3 (MUT_HISTORY_IGNORED): the resample reads the samples that
/// left the log window from their history: seed 0's import is gone, seed
/// 1's is in the window, so the next seed is 2, not 1 again.
#[test]
fn the_resample_reads_samples_past_the_log_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    Board::new().write(&path);
    append(&path, Event { kind: "import".into(), job: Some("board".into()), before_sha256: Some("S".into()), order_seed: Some(0), open_nets: s(&["/P"]), board_sha256: Some("A".into()), ..Event::default() }).unwrap();
    for i in 0..crate::tools::route_log::MAX_EVENTS + 5 {
        append(&path, Event { kind: "tool".into(), tool: Some("refill_zones".into()), board_sha256: Some(format!("T{i}")), ..Event::default() }).unwrap();
    }
    append(&path, Event { kind: "tool".into(), tool: Some("restore_checkpoint".into()), board_sha256: Some("S".into()), ..Event::default() }).unwrap();
    append(&path, Event { kind: "import".into(), job: Some("board".into()), before_sha256: Some("S".into()), order_seed: Some(1), open_nets: s(&["/Q"]), board_sha256: Some("B".into()), ..Event::default() }).unwrap();
    let events = read(&path);
    assert!(!events.iter().any(|e| e.kind == "import" && e.order_seed == Some(0)), "seed 0's import left the window");
    let r = ladder::board_resample(&events, "B", &path).unwrap();
    assert_eq!(r.start, "S");
    assert_eq!(r.seeds(), BTreeSet::from([0, 1]), "{:?}", r.samples);
    assert_eq!(r.next_seed(), 2);
    // Back at the start (L1): the same samples.
    let r = ladder::board_resample(&events, "S", &path).unwrap();
    assert_eq!((r.at_start, r.in_progress), (true, Some(2)));
}

/// The reviewer's `review_r1`: the resample reached through the stalled path (an undone rip-up
/// round, as on the e392e53 board run) and followed to the cap. Every
/// resample marks the hand-routing rows "use it only if the samples leave
/// these nets open (tiebreak_exhausted then says so)". At the cap the
/// final check must say so: name the seeds tried and the best sample.
#[tokio::test]
async fn the_stop_after_the_cap_on_the_stalled_path_names_the_samples() {
    let (transcript, replies, exports) = follow_all(|_, _| vec![], |seed| if seed == 0 { vec!["/P", "/P2"] } else { vec!["/P", "/Q"] }).await;
    let t = transcript.join("\n");
    eprintln!("{t}");
    let whole: Vec<u64> = exports.iter().filter(|e| e.1.is_empty()).map(|e| e.2).collect();
    eprintln!("whole-board seeds exported: {whole:?}");
    assert!(whole.len() <= crate::tools::routability::RESAMPLE_CAP + 1, "{whole:?}");
    let last = replies.last().unwrap();
    eprintln!("last {}", line(last));
    assert!(last["tiebreak"].is_null() || last["tiebreak"]["kind"] != "resample", "{}", line(last));
    assert!(!last["tiebreak_exhausted"].is_null(), "after {} resamples the stop does not name the samples (no tiebreak_exhausted): {}", whole.len() - 1, line(last));
}

/// The reviewer's `review_r4`: a hand edit between the resample's restore and its export. The
/// board is no longer the start: not in progress; a resample then offered
/// is the same unused seed with its restore, never a used seed.
#[tokio::test]
async fn a_hand_edit_between_restore_and_export() {
    // Get to an offered resample (the e392e53 board-run path), then stop.
    let dir = tempfile::tempdir().unwrap();
    let (path, h, start, _b) = start_with_sample(dir.path(), &["/Q"], false).await;
    let _p1 = call(&h, 2, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    let mut board = start.clone();
    board.add("/Q", (5.0, 27.0), (25.0, 3.0), "F.Cu");
    let mut round_start: Option<Board> = None;
    let mut offered = None;
    for id in 10..40u64 {
        let p = call(&h, id, "check_routability", json!({"board": path, "airwires": "mst"})).await;
        eprintln!("{id} {}", line(&p));
        let tb = p["tiebreak"].clone();
        let undo = p["needs_action"].as_array().unwrap().iter().any(|a| a["action"] == "undo_last_round");
        if undo {
            board = round_start.take().unwrap();
            board.write(&path);
            log_tool(&path, "restore_checkpoint");
            continue;
        }
        if tb["kind"] == "resample" { offered = Some(p); break; }
        let step = p["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "rip_up_and_reroute" && a["fallback_for"].as_str().is_some_and(|f| f.contains("applies now"))).cloned();
        let (nets, rips): (Vec<String>, BTreeSet<String>) = if let Some(a) = step {
            (strs(&a["then_route_group"]), a["rip_up_nets"].as_array().unwrap().iter().filter_map(|r| r["net"].as_str().map(str::to_string)).collect())
        } else if tb.is_object() {
            (strs(&tb["nets"]), if tb["kind"] == "neighbours" && tb["in_progress"] != true { strs(&tb["rip_up"]["args"]["nets"]).into_iter().collect() } else { BTreeSet::new() })
        } else { break };
        round_start = Some(board.clone());
        let had: BTreeSet<String> = board.items.iter().filter(|(n, _)| rips.contains(n)).map(|(n, _)| n.clone()).collect();
        board.items.retain(|(n, _)| !rips.contains(n));
        board.write(&path);
        if !had.is_empty() {
            append(&path, Event { kind: "rip_up".into(), nets: had.into_iter().collect(), board_sha256: Some(sha256_hex(&std::fs::read_to_string(&path).unwrap())), ..Event::default() }).unwrap();
        }
        let before = std::fs::read_to_string(&path).unwrap();
        log_export(&path, "group", &nets, 0);
        log_import(&path, &before, "group", 0, &[], &nets);
    }
    let p2 = offered.expect("a resample is offered");
    let seed = p2["tiebreak"]["order_seed"].clone();
    std::fs::write(&path, start.text()).unwrap();
    log_tool(&path, "restore_checkpoint");
    let pm = call(&h, 50, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("after restore {}", line(&pm));
    assert_eq!(pm["tiebreak"]["in_progress"], true);
    let mut b = start.clone();
    b.hole_x = 3.0;
    b.write(&path);
    log_tool(&path, "move_parts");
    let p3 = call(&h, 51, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("after hand edit {}", line(&p3));
    assert_ne!(p3["tiebreak"]["in_progress"], true, "{}", line(&p3));
    if p3["tiebreak"]["kind"] == "resample" {
        assert_eq!(p3["tiebreak"]["order_seed"], seed, "{}", line(&p3));
    }
    let mut b2 = start.clone();
    b2.hole_x = 4.0;
    b2.write(&path);
    let p4 = call(&h, 52, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("after unlogged edit {}", line(&p4));
    assert_ne!(p4["tiebreak"]["in_progress"], true, "{}", line(&p4));
    if p4["tiebreak"]["kind"] == "resample" {
        assert_eq!(p4["tiebreak"]["order_seed"], seed, "{}", line(&p4));
    }
}

/// The reviewer's `review_r7`: two whole-board imports from the same start with the same seed (the
/// old build's attempt 2: restore before-autoroute, export again without a
/// seed). The samples list holds seed 0 twice; next_seed is still 1, the
/// cap counts seeds, not imports.
#[tokio::test]
async fn the_same_seed_twice_from_one_start_is_one_sample() {
    let dir = tempfile::tempdir().unwrap();
    let (path, h, start, _b) = start_with_sample(dir.path(), &["/Q"], false).await;
    let _p1 = call(&h, 2, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    std::fs::write(&path, start.text()).unwrap();
    log_tool(&path, "restore_checkpoint");
    let mut b = Board { next: 400, ..start.clone() };
    let before = std::fs::read_to_string(&path).unwrap();
    log_export(&path, "board", &[], 0);
    b.add("/Q", (5.0, 27.0), (25.0, 3.0), "F.Cu");
    b.write(&path);
    log_import(&path, &before, "board", 0, &s(&["/Q"]), &s(&["/P", "/P2"]));
    let r = ladder::board_resample(&read(&path), &sha256_hex(&std::fs::read_to_string(&path).unwrap()), &path).unwrap();
    eprintln!("samples {:?}", r.samples);
    assert_eq!(r.next_seed(), 1);
    let p = call(&h, 9, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("{}", line(&p));
}
