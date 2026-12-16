//! Pass 34 re-check (2026-12-01) of the final-check fix round (5d83c4e..816bc44):
//! the re-checker's tests rc1–rc8 and rc10
//! (`reviews/pass34-final-artefacts/recheck/tree/.../recheck34_tests.rs`),
//! kept as regression tests for RN1 (rc2–rc4 failed at 816bc44) and RN2
//! (rc10, now with assertions). The only change to the simulation: an
//! import also records `rung_before_bases`, as `apply_specctra_ses` now does.
//!
//! (1) The new "a later rung's own run keeps an earlier record" rule must
//!     not hide a genuine external change on the earlier rung's nets: a hand
//!     route, a moved part or a pin swap made while the later rung runs, or
//!     after it, must still release the earlier record.
//! (2) What the basis sees: a zone refill (no), other nets' copper (no),
//!     an arc on a rung net (yes), a pour on a rung net (reported).
//! Board-side tools are simulated as in final34_tests: the file is edited as
//! the tool leaves it and its route-log event is appended; an import writes
//! what apply_specctra_ses writes (`ladder::import_end_bases`).

use crate::tools::pass32_tests::{call, handler};
use serde_json::{json, Value};
use std::path::Path;

const HEAD2: &str = "(kicad_pcb (version 20260206) (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal)) (gr_rect (start 0 0) (end 30 40) (layer \"Edge.Cuts\"))";

fn part(r: &str, x: f64, y: f64, nets: &[&str]) -> String {
    let pads: String = nets.iter().enumerate().map(|(i, n)| format!("(pad \"{}\" smd rect (at 0 {}) (size 0.8 0.8) (layers \"F.Cu\") (net \"{n}\"))", i + 1, 2 * i)).collect::<Vec<_>>().join(" ");
    format!("(footprint \"P\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") {pads})")
}

#[derive(Clone)]
struct B {
    extra: Vec<String>,
    p2_copper: bool,
    r3: (f64, f64),
    r1_nets: [&'static str; 2],
    hole_x: f64,
}

impl B {
    fn new() -> Self {
        B { extra: Vec::new(), p2_copper: true, r3: (5.0, 27.0), r1_nets: ["/P", "/P2"], hole_x: 2.0 }
    }
    fn text(&self) -> String {
        let mut v = vec![
            HEAD2.to_string(),
            part("R1", 5.0, 5.0, &self.r1_nets),
            part("R2", 25.0, 25.0, &["/P", "/P2"]),
            part("R3", self.r3.0, self.r3.1, &["/Q"]),
            part("R4", 25.0, 3.0, &["/Q"]),
            format!("(footprint \"H\" (layer \"F.Cu\") (at {} 38) (property \"Reference\" \"H1\") (pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\")))", self.hole_x),
        ];
        if self.p2_copper {
            v.push("(segment (start 5 7) (end 12 7) (width 0.25) (layer \"F.Cu\") (net \"/P2\") (uuid \"00000000-0000-4000-8000-000000000101\"))".into());
        }
        v.extend(self.extra.iter().cloned());
        v.join(" ") + ")"
    }
    fn write(&self, p: &Path) {
        std::fs::write(p, self.text()).unwrap();
    }
}

fn log(board: &Path, kind: &str, tool: Option<&str>, nets: &[&str], open: &[&str]) {
    use crate::tools::route_log::{append, read, sha256_hex, Event};
    let text = std::fs::read_to_string(board).unwrap();
    // These imports route nothing: the board before them is the board now.
    let (rung_end_bases, rung_before_bases, rip_copper) = if kind == "import" {
        use crate::tools::routability::ladder;
        (ladder::import_end_bases(&read(board), &text), ladder::import_before_bases(&read(board), &text), ladder::import_rip_copper(&read(board), &text))
    } else {
        Default::default()
    };
    append(board, Event { kind: kind.into(), tool: tool.map(str::to_string), nets: nets.iter().map(|s| s.to_string()).collect(), open_nets: open.iter().map(|s| s.to_string()).collect(), board_sha256: Some(sha256_hex(&text)), rung_end_bases, rung_before_bases, rip_copper, ..Event::default() }).unwrap();
}

fn plain_held(p: &Value) -> bool {
    p["rip_up_state"]["ladder"]["tried"].as_array().unwrap().iter().any(|t| t["kind"] == "plain")
}

#[derive(Clone, Copy, Debug)]
enum Change {
    None,
    HandRouteQ,
    MoveR3,
    PinSwapR1,
    /// A locked hand route on /P2: a net of the plain rung and of the
    /// neighbours rung's rip set (its copper is outside the kept basis).
    HandRouteP2,
}

fn apply(b: &mut B, c: Change, path: &Path) {
    apply_logged(b, c, path, true)
}

/// `logged: false`: the same edit made in KiCad by hand (no route-log event).
fn apply_logged(b: &mut B, c: Change, path: &Path, logged: bool) {
    match c {
        Change::None => return,
        Change::HandRouteQ => b.extra.push("(segment (start 5 27) (end 9 27) (width 0.25) (locked yes) (layer \"F.Cu\") (net \"/Q\") (uuid \"00000000-0000-4000-8000-000000000201\"))".into()),
        Change::MoveR3 => b.r3 = (6.0, 27.0),
        Change::PinSwapR1 => b.r1_nets = ["/P2", "/P"],
        Change::HandRouteP2 => b.extra.push("(segment (start 25 27) (end 21 27) (width 0.25) (locked yes) (layer \"F.Cu\") (net \"/P2\") (uuid \"00000000-0000-4000-8000-000000000202\"))".into()),
    }
    b.write(path);
    if !logged {
        return;
    }
    match c {
        Change::PinSwapR1 => log(path, "pin_swap", None, &[], &[]),
        Change::HandRouteQ | Change::HandRouteP2 => log(path, "tool", Some("route_path"), &[], &[]),
        _ => log(path, "tool", Some("set_component_placements"), &[], &[]),
    }
}

/// plain tried (by the whole-board pass), neighbours offered and run; an
/// external change on the plain rung's nets made `when` ("mid": between the
/// neighbours offer and its import; "after": after the import). Returns the
/// pre-check after it all.
async fn scenario(change: Change, when: &str) -> Value {
    scenario_with(change, when, true, false).await
}

/// `logged`: whether the change has its route-log event; `refill_mid`: a
/// logged `refill_zones` (hash change outside every net) between the
/// neighbours offer and its import.
async fn scenario_with(change: Change, when: &str, logged: bool, refill_mid: bool) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    let mut b = B::new();
    b.write(&path);
    let h = handler().await;
    let args = json!({"board": path, "airwires": "mst"});
    let p0 = call(&h, 1, "check_routability", args.clone()).await;
    assert_eq!(p0["tiebreak"]["kind"], "plain");
    log(&path, "import", None, &[], &["/P", "/P2", "/Q"]);
    let p1 = call(&h, 2, "check_routability", args.clone()).await;
    assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
    assert!(plain_held(&p1));
    if when == "mid" {
        apply_logged(&mut b, change, &path, logged);
    }
    if refill_mid {
        b.hole_x += 0.25;
        b.write(&path);
        log(&path, "tool", Some("refill_zones"), &[], &[]);
    }
    // The neighbours rung: rip-up (the /P2 copper), import that leaves them open.
    b.p2_copper = false;
    b.write(&path);
    log(&path, "rip_up", None, &["/P2"], &[]);
    log(&path, "import", None, &[], &["/P", "/P2"]);
    if when == "after" {
        apply(&mut b, change, &path);
    }
    // build.py's refill (a hash change outside the nets).
    b.hole_x += 0.5;
    b.write(&path);
    log(&path, "tool", Some("refill_zones"), &[], &[]);
    let p2 = call(&h, 3, "check_routability", args).await;
    eprintln!("{change:?} {when}: plain held {} tiebreak {} released {}", plain_held(&p2), p2["tiebreak"], p2["rip_up_state"]["ladder"]["released"]);
    p2
}

#[tokio::test]
async fn rc1_control_the_ladders_own_step_keeps_the_plain_record() {
    let p = scenario(Change::None, "mid").await;
    assert!(plain_held(&p), "control: plain must hold through the neighbours rung's own run");
}

#[tokio::test]
async fn rc2_a_hand_route_on_a_plain_net_during_the_later_rung_releases_it() {
    let p = scenario(Change::HandRouteQ, "mid").await;
    assert!(!plain_held(&p), "a hand route on /Q made while the neighbours rung ran is hidden: plain still held; tiebreak {}", p["tiebreak"]);
}

#[tokio::test]
async fn rc3_a_moved_part_of_a_plain_net_during_the_later_rung_releases_it() {
    let p = scenario(Change::MoveR3, "mid").await;
    assert!(!plain_held(&p), "R3 (/Q) moved while the neighbours rung ran is hidden: plain still held; tiebreak {}", p["tiebreak"]);
}

#[tokio::test]
async fn rc4_a_pin_swap_during_the_later_rung_releases_it() {
    let p = scenario(Change::PinSwapR1, "mid").await;
    assert!(!plain_held(&p), "a pin swap on R1 made while the neighbours rung ran is hidden: plain still held; tiebreak {}", p["tiebreak"]);
}

#[tokio::test]
async fn rc5_a_hand_route_after_the_later_rung_releases_it() {
    let p = scenario(Change::HandRouteQ, "after").await;
    assert!(!plain_held(&p));
}

#[tokio::test]
async fn rc6_a_moved_part_after_the_later_rung_releases_it() {
    let p = scenario(Change::MoveR3, "after").await;
    assert!(!plain_held(&p));
}

#[tokio::test]
async fn rc7_a_pin_swap_after_the_later_rung_releases_it() {
    let p = scenario(Change::PinSwapR1, "after").await;
    assert!(!plain_held(&p));
}

// ── Fix round for RN1: each guard on its own ──

/// RN1, the before-import guard alone: the hand route on /Q made in KiCad
/// while the neighbours rung runs, with no route-log event. Only the board
/// before the import shows it (`rung_before_bases` ≠ the offer's
/// `rung_kept_bases`): plain is released.
#[tokio::test]
async fn rn1_an_unlogged_hand_route_during_the_later_rung_releases_it() {
    let p = scenario_with(Change::HandRouteQ, "mid", false, false).await;
    assert!(!plain_held(&p), "an unlogged hand route on /Q during the neighbours rung is hidden; tiebreak {}", p["tiebreak"]);
}

/// RN1, the event guard alone: a logged hand route (`route_path`) on /P2
/// while the neighbours rung runs. /P2 is in the rung's rip set, so its
/// copper is outside the kept basis and the before-import check cannot see
/// it; the logged event ends the step's claim, and plain is released.
#[tokio::test]
async fn rn1_a_logged_hand_route_on_a_rip_net_during_the_later_rung_releases_it() {
    let p = scenario_with(Change::HandRouteP2, "mid", true, false).await;
    assert!(!plain_held(&p), "a logged hand route on /P2 during the neighbours rung is hidden; tiebreak {}", p["tiebreak"]);
}

/// RN1: a step-neutral tool (`refill_zones`) between the offer and the
/// import does not end the step's claim: plain still holds (f6 must stop).
#[tokio::test]
async fn rn1_a_refill_during_the_later_rung_keeps_the_plain_record() {
    let p = scenario_with(Change::None, "mid", true, true).await;
    assert!(plain_held(&p), "a refill inside the step released plain: tiebreak {}", p["tiebreak"]);
}

fn basis_of(text: &str, nets: &[&str]) -> String {
    let tree = konnect_sexp::parse_sexp(text).unwrap();
    let model = crate::tools::routability::BoardModel::read_with_intent(&tree, &Default::default());
    crate::tools::routability::ladder::basis(&model, &nets.iter().map(|s| s.to_string()).collect())
}

/// What the basis sees. Refill (a GND zone's filled polygon) and other nets'
/// copper: unchanged. An arc on a rung net: changed. A pour (zone) on a rung
/// net: printed (it is not routed copper; reported, not asserted).
#[test]
fn rc8_what_the_basis_sees() {
    let zone = |fill: &str| format!("(zone (net \"GND\") (layer \"F.Cu\") (uuid \"00000000-0000-4000-8000-000000000301\") (connect_pads (clearance 0.2)) (min_thickness 0.2) (fill yes (thermal_gap 0.5) (thermal_bridge_width 0.5)) (polygon (pts (xy 0 30) (xy 30 30) (xy 30 40) (xy 0 40))) (filled_polygon (layer \"F.Cu\") (pts {fill})))");
    let mut b = B::new();
    let nets = ["/P", "/P2", "/Q"];
    b.extra = vec![zone("(xy 0 30) (xy 30 30) (xy 30 40) (xy 0 40)")];
    let base = basis_of(&b.text(), &nets);
    b.extra = vec![zone("(xy 0 31) (xy 29 31) (xy 29 39) (xy 0 39)")];
    assert_eq!(basis_of(&b.text(), &nets), base, "a refill changed the basis");
    b.extra.push("(segment (start 20 35) (end 25 35) (width 0.25) (layer \"F.Cu\") (net \"/OTHER\") (uuid \"00000000-0000-4000-8000-000000000302\"))".into());
    assert_eq!(basis_of(&b.text(), &nets), base, "other nets' copper changed the basis");
    let mut arc = b.clone();
    arc.extra.push("(arc (start 5 27) (mid 7 26) (end 9 27) (width 0.25) (layer \"F.Cu\") (net \"/Q\") (uuid \"00000000-0000-4000-8000-000000000303\"))".into());
    assert_ne!(basis_of(&arc.text(), &nets), base, "an arc on /Q did not change the basis");
    let mut pour = b.clone();
    pour.extra.push("(zone (net \"/Q\") (layer \"B.Cu\") (uuid \"00000000-0000-4000-8000-000000000304\") (connect_pads (clearance 0.2)) (min_thickness 0.2) (fill yes (thermal_gap 0.5) (thermal_bridge_width 0.5)) (polygon (pts (xy 0 0) (xy 30 0) (xy 30 40) (xy 0 40))) (filled_polygon (layer \"B.Cu\") (pts (xy 0 0) (xy 30 0) (xy 30 40) (xy 0 40))))".into());
    eprintln!("RC8 a pour on a rung net (/Q) changes the basis: {}", basis_of(&pour.text(), &nets) != base);
}

/// N4 semantics (RN2; a probe in the re-check, asserted since the fix): no route log (`.konnect` is a file). The caller
/// echoes the reply's `rip_up_state` unchanged as `previous_state` without
/// running anything (a plain re-check). Reports whether the offered rung is
/// then counted as run.
#[tokio::test]
async fn rc10_n4_echo_without_running_the_rung() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    std::fs::write(dir.path().join(".konnect"), "not a dir").unwrap();
    B::new().write(&path);
    let h = handler().await;
    let p0 = call(&h, 1, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    eprintln!("RC10 p0 tiebreak {} rerouted {} log_note {}", p0["tiebreak"]["kind"], p0["rip_up_state"]["rerouted"], p0["rip_up_state"]["log_note"]);
    let p1 = call(&h, 2, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": p0["rip_up_state"]})).await;
    eprintln!("RC10 p1 (echo, nothing run) tiebreak {} exhausted {} ladder {}", p1["tiebreak"]["kind"], !p1["tiebreak_exhausted"].is_null(), p1["rip_up_state"]["ladder"]);
    // RN2 (fix round): an unchanged echo means nothing ran.
    assert_eq!(p1["tiebreak"]["kind"], "plain", "the plain rung never ran: offered again");
    assert!(p1["tiebreak_exhausted"].is_null(), "no false tiebreak_exhausted on an unchanged echo: {}", p1["tiebreak_exhausted"]);
    let mut st = p0["rip_up_state"].clone();
    st["rerouted"] = json!(false);
    let p2 = call(&h, 3, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": st})).await;
    eprintln!("RC10 p2 (echo, rerouted false) tiebreak {} exhausted {}", p2["tiebreak"]["kind"], !p2["tiebreak_exhausted"].is_null());
    assert_eq!(p2["tiebreak"]["kind"], "plain");
    // The caller says it ran the rung (rerouted: true): now it counts.
    let mut ran = p0["rip_up_state"].clone();
    ran["rerouted"] = json!(true);
    let p3 = call(&h, 4, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": ran})).await;
    assert!(p3["tiebreak"].is_null() && !p3["tiebreak_exhausted"].is_null(), "rerouted true: the plain rung counts as run: {} {}", p3["tiebreak"], p3["tiebreak_exhausted"]);
}

mod recheck2 {
    //! Pass 34 re-check 2 (2026-12-01): the re-checker's attacks a0–a5 on the RN1
    //! guards (`reviews/pass34-final-artefacts/recheck2/tree/.../recheck2_tests.rs`),
    //! kept as regression tests for RN3 (a1, a1b) and RN4 (a4, a5), which failed at
    //! 2cc2bc7. Only change: the simulated import also writes `rip_copper`, as
    //! `apply_specctra_ses` now does.
    //!
    //! Flow as rc1: plain tried by a whole-board pass, the neighbours rung (rip
    //! /P, /P2) offered, something happens during the step, the rip-up, an
    //! import (which may route the rip net /P2 again), a refill, a pre-check.
    //! The import records what apply_specctra_ses records: end bases on the
    //! board it left, before bases on the board just before it.

    use crate::tools::pass32_tests::{call, handler};
    use serde_json::{json, Value};
    use std::path::Path;

    const HEAD2: &str = "(kicad_pcb (version 20260206) (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal)) (gr_rect (start 0 0) (end 30 40) (layer \"Edge.Cuts\"))";

    fn part(r: &str, x: f64, y: f64, nets: &[&str]) -> String {
        let pads: String = nets.iter().enumerate().map(|(i, n)| format!("(pad \"{}\" smd rect (at 0 {}) (size 0.8 0.8) (layers \"F.Cu\") (net \"{n}\"))", i + 1, 2 * i)).collect::<Vec<_>>().join(" ");
        format!("(footprint \"P\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") {pads})")
    }

    #[derive(Clone)]
    struct B {
        extra: Vec<String>,
        p2_unlocked: bool,
        r3: (f64, f64),
        hole_x: f64,
    }

    impl B {
        fn new() -> Self {
            B { extra: Vec::new(), p2_unlocked: true, r3: (5.0, 27.0), hole_x: 2.0 }
        }
        fn text(&self) -> String {
            let mut v = vec![
                HEAD2.to_string(),
                part("R1", 5.0, 5.0, &["/P", "/P2"]),
                part("R2", 25.0, 25.0, &["/P", "/P2"]),
                part("R3", self.r3.0, self.r3.1, &["/Q"]),
                part("R4", 25.0, 3.0, &["/Q"]),
                format!("(footprint \"H\" (layer \"F.Cu\") (at {} 38) (property \"Reference\" \"H1\") (pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\")))", self.hole_x),
            ];
            if self.p2_unlocked {
                v.push("(segment (start 5 7) (end 12 7) (width 0.25) (layer \"F.Cu\") (net \"/P2\") (uuid \"00000000-0000-4000-8000-000000000101\"))".into());
            }
            v.extend(self.extra.iter().cloned());
            v.join(" ") + ")"
        }
        fn write(&self, p: &Path) {
            std::fs::write(p, self.text()).unwrap();
        }
    }

    fn ev(board: &Path, kind: &str, tool: Option<&str>, nets: &[&str], open: &[&str], before: Option<&str>) {
        use crate::tools::route_log::{append, read, sha256_hex, Event};
        let text = std::fs::read_to_string(board).unwrap();
        let (end, bef, rip) = if kind == "import" {
            let log = read(board);
            use crate::tools::routability::ladder;
            (ladder::import_end_bases(&log, &text), ladder::import_before_bases(&log, before.unwrap_or(&text)), ladder::import_rip_copper(&log, before.unwrap_or(&text)))
        } else {
            Default::default()
        };
        append(board, Event { kind: kind.into(), tool: tool.map(str::to_string), nets: nets.iter().map(|s| s.to_string()).collect(), open_nets: open.iter().map(|s| s.to_string()).collect(), board_sha256: Some(sha256_hex(&text)), rung_end_bases: end, rung_before_bases: bef, rip_copper: rip, ..Event::default() }).unwrap();
    }

    fn plain_held(p: &Value) -> bool {
        p["rip_up_state"]["ladder"]["tried"].as_array().unwrap().iter().any(|t| t["kind"] == "plain")
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Mid {
        /// nothing (control)
        None,
        /// an unlogged locked hand route on /P2 (a rip net and a plain net)
        HandRouteRipNetUnlogged,
        /// the same, then save_project logs the new hash (a neutral tool)
        HandRouteRipNetThenSave,
        /// an unlogged hand route on /Q, then save_project (neutral)
        HandRouteQThenSave,
        /// R3 (/Q) moved in the GUI, then refill_zones (neutral)
        MoveR3ThenRefill,
        /// run_drc with a refill between the rip-up and the import (legitimate)
        RunDrc,
        /// lock_routing before the group export (legitimate, changes no basis)
        LockRouting,
    }

    /// `import_routes_rip`: the neighbours import routes /P2 again (new rip-net
    /// copper on the board it leaves), as a real grouped pass would.
    async fn run(mid: Mid, import_routes_rip: bool) -> Value {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("X.kicad_pcb");
        std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
        let mut b = B::new();
        b.write(&path);
        let h = handler().await;
        let args = json!({"board": path, "airwires": "mst"});
        let p0 = call(&h, 1, "check_routability", args.clone()).await;
        assert_eq!(p0["tiebreak"]["kind"], "plain");
        ev(&path, "import", None, &[], &["/P", "/P2", "/Q"], None);
        let p1 = call(&h, 2, "check_routability", args.clone()).await;
        assert_eq!(p1["tiebreak"]["kind"], "neighbours", "{}", p1["tiebreak"]);
        assert!(plain_held(&p1));
        match mid {
            Mid::HandRouteRipNetUnlogged | Mid::HandRouteRipNetThenSave => {
                b.extra.push("(segment (start 5 5) (end 9 5) (width 0.25) (locked yes) (layer \"F.Cu\") (net \"/P2\") (uuid \"00000000-0000-4000-8000-000000000401\"))".into());
                b.write(&path);
                if mid == Mid::HandRouteRipNetThenSave {
                    ev(&path, "tool", Some("save_project"), &[], &[], None);
                }
            }
            Mid::HandRouteQThenSave => {
                b.extra.push("(segment (start 5 27) (end 9 27) (width 0.25) (locked yes) (layer \"F.Cu\") (net \"/Q\") (uuid \"00000000-0000-4000-8000-000000000402\"))".into());
                b.write(&path);
                ev(&path, "tool", Some("save_project"), &[], &[], None);
            }
            Mid::MoveR3ThenRefill => {
                b.r3 = (6.0, 27.0);
                b.hole_x += 0.1;
                b.write(&path);
                ev(&path, "tool", Some("refill_zones"), &[], &[], None);
            }
            Mid::LockRouting => {
                b.hole_x += 0.1; // the lock flag changes the hash; stand-in for it
                b.write(&path);
                ev(&path, "tool", Some("lock_routing"), &[], &[], None);
            }
            _ => {}
        }
        // The step's rip-up (unlocked rip-net copper only, as rip_up_args say).
        b.p2_unlocked = false;
        b.write(&path);
        ev(&path, "rip_up", None, &["/P2"], &[], None);
        if mid == Mid::RunDrc {
            b.hole_x += 0.2;
            b.write(&path);
            ev(&path, "tool", Some("run_drc"), &[], &[], None);
        }
        let before = b.text();
        if import_routes_rip {
            b.extra.push("(segment (start 5 7) (end 14 7) (width 0.25) (layer \"F.Cu\") (net \"/P2\") (uuid \"00000000-0000-4000-8000-000000000403\"))".into());
            b.write(&path);
        }
        ev(&path, "import", None, if import_routes_rip { &["/P2"] } else { &[] }, &["/P", "/P2"], Some(&before));
        b.hole_x += 0.5;
        b.write(&path);
        ev(&path, "tool", Some("refill_zones"), &[], &[], None);
        let p2 = call(&h, 3, "check_routability", args).await;
        eprintln!("RC2 {mid:?} import_routes_rip={import_routes_rip}: plain held {} tiebreak {} released {}", plain_held(&p2), p2["tiebreak"]["kind"], p2["rip_up_state"]["ladder"]["released"]);
        p2
    }

    #[tokio::test]
    async fn a0_control_legitimate_step_with_rerouted_rip_net_keeps_plain() {
        assert!(plain_held(&run(Mid::None, true).await));
        assert!(plain_held(&run(Mid::None, false).await));
    }

    #[tokio::test]
    async fn a1_unlogged_hand_route_on_a_rip_net_releases_plain() {
        assert!(!plain_held(&run(Mid::HandRouteRipNetUnlogged, true).await));
    }

    #[tokio::test]
    async fn a1b_hand_route_on_a_rip_net_then_save_releases_plain() {
        assert!(!plain_held(&run(Mid::HandRouteRipNetThenSave, true).await));
    }

    #[tokio::test]
    async fn a2_hand_route_on_q_then_save_releases_plain() {
        assert!(!plain_held(&run(Mid::HandRouteQThenSave, true).await));
    }

    #[tokio::test]
    async fn a3_moved_part_then_refill_releases_plain() {
        assert!(!plain_held(&run(Mid::MoveR3ThenRefill, true).await));
    }

    #[tokio::test]
    async fn a4_run_drc_inside_the_step_keeps_plain() {
        assert!(plain_held(&run(Mid::RunDrc, true).await));
    }

    #[tokio::test]
    async fn a5_lock_routing_inside_the_step_keeps_plain() {
        assert!(plain_held(&run(Mid::LockRouting, true).await));
    }
}

/// Review F-PANIC1 (`review_f_previous_state_round_u64_max_overflows`):
/// `previous_state.round` is schema-checked only for `minimum: 0`; the next
/// round is now a saturating add, so u64::MAX neither panics (debug) nor
/// wraps to 0 (release).
#[tokio::test]
async fn previous_state_round_u64_max_saturates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    std::fs::write(dir.path().join(".konnect"), "not a dir").unwrap();
    B::new().write(&path);
    let h = handler().await;
    let p0 = call(&h, 1, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    let mut state = p0["rip_up_state"].clone();
    state["round"] = json!(u64::MAX);
    state["rerouted"] = json!(true);
    let p1 = call(&h, 2, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": state})).await;
    assert_eq!(p1["rip_up_state"]["round"], json!(u64::MAX), "{}", p1["rip_up_state"]);
}

/// Review D5: without a route log, two pre-checks with nothing done in
/// between (the second given the first's rip_up_state, as log_note asks)
/// are one round, not a reroute round; with `rerouted: true` it is one.
#[tokio::test]
async fn d5_an_echo_after_nothing_ran_is_no_reroute_round() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    std::fs::write(dir.path().join("X.intent.json"), r#"{"schema": 1}"#).unwrap();
    std::fs::write(dir.path().join(".konnect"), "not a dir").unwrap();
    B::new().write(&path);
    let h = handler().await;
    let p0 = call(&h, 1, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    assert_eq!(p0["rip_up_state"]["rerouted"], json!(false), "the reply says nothing ran: {}", p0["rip_up_state"]);
    let p1 = call(&h, 2, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": p0["rip_up_state"]})).await;
    assert_eq!(p1["rip_up_state"]["round"], p0["rip_up_state"]["round"], "nothing ran: same round");
    assert_eq!(p1["rip_up_state"]["rerouted_before_this_round"], json!(false));
    let mut without = p0["rip_up_state"].clone();
    without.as_object_mut().unwrap().remove("rerouted");
    let p1b = call(&h, 3, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": without})).await;
    assert_eq!(p1b["rip_up_state"]["rerouted_before_this_round"], json!(false), "a missing rerouted is false");
    let mut ran = p1["rip_up_state"].clone();
    ran["rerouted"] = json!(true);
    let p2 = call(&h, 4, "check_routability", json!({"board": path, "airwires": "mst", "previous_state": ran})).await;
    assert_eq!(p2["rip_up_state"]["rerouted_before_this_round"], json!(true));
    assert_eq!(p2["rip_up_state"]["round"].as_u64(), p1["rip_up_state"]["round"].as_u64().map(|r| r + 1));
}

/// Review R3-M2: a planner's reply names the planning floor and the
/// spacing rules it did not plan with.
#[tokio::test]
async fn r3_m2_check_routability_reports_the_planning_floor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("X.kicad_pcb");
    B::new().write(&path);
    std::fs::write(
        path.with_extension("kicad_dru"),
        "(version 1)\n(rule \"fab: jlcpcb track to pad\" (condition \"A.Type == 'pad' && B.Type == 'track' && A.Net != B.Net\") (constraint physical_clearance (min 0.2mm)))\n(rule \"HV\" (condition \"A.hasNetclass('HV')\") (constraint clearance (min 1.5mm)))\n",
    )
    .unwrap();
    let h = handler().await;
    let p = call(&h, 1, "check_routability", json!({"board": path, "airwires": "mst"})).await;
    let report = &p["clearance_floor_rules"];
    assert_eq!(report["applied"]["rule"], "fab: jlcpcb track to pad", "{report}");
    assert_eq!(report["not_applied"][0]["rule"], "HV", "{report}");
    assert_eq!(report["declined"], json!(false), "{report}");
}
