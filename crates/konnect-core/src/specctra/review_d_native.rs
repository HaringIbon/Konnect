// Review D (full Rust review, chunk D): counterexamples for specctra/native.rs
// and routability::NetRules. Included as a child module of specctra/native.rs.
use super::*;

/// D4: the copper-to-edge clearance is read from `.kicad_dru` text by a
/// substring search that drops the unit: `(min 12mil)` becomes 12 mm, a
/// 24 mm keep-out band round the board edge. `NetRules::with_dru` reads the
/// same file and converts mil.
#[test]
fn review_d_edge_clearance_in_mil_is_read_as_mm() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("b.kicad_pcb");
    std::fs::write(board.with_extension("kicad_dru"), "(version 1)\n(rule \"edge\"\n  (constraint edge_clearance (min 12mil)))\n").unwrap();
    let mm = board_edge_clearance_mm(&board);
    eprintln!("REVIEW_D4 edge clearance read: {mm} mm (12 mil = 0.3048 mm)");
    assert!((mm - 0.3048).abs() < 1e-6, "12 mil read as {mm} mm");
}

/// D4b: a commented-out rule counts too.
#[test]
fn review_d_a_commented_edge_rule_counts() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("b.kicad_pcb");
    std::fs::write(board.with_extension("kicad_dru"), "(version 1)\n# old: (constraint edge_clearance (min 5mm))\n(rule \"edge\"\n  (constraint edge_clearance (min 0.3mm)))\n").unwrap();
    let mm = board_edge_clearance_mm(&board);
    eprintln!("REVIEW_D4b edge clearance read: {mm} mm");
    assert!((mm - 0.3).abs() < 1e-9, "read {mm} mm");
}

/// D5: a `#` comment in `.kicad_dru` (KiCad's own comment syntax): does
/// `NetRules::with_dru` still read the width minimum after it?
#[test]
fn review_d_dru_comment_keeps_the_width_minimum() {
    let dru = "(version 1)\n# widths for the power nets\n(rule \"pwr\"\n  (condition \"A.NetName == '/X'\")\n  (constraint track_width (min 0.5mm)))\n";
    let rules = crate::tools::routability::NetRules::from_project(None).with_dru(dru);
    let got = rules.dru_width("/X").map(|(w, _)| w);
    eprintln!("REVIEW_D5 dru_width(/X) with a comment line: {got:?}");
    assert_eq!(got, Some(0.5));
}

/// D6: `nets_to_route` is computed from pins named `REF-PAD`; the seeded
/// text keeps every name (sanity, should pass).
#[test]
fn review_d_seed_max_is_accepted_and_permutes() {
    let dsn = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/module_20261125_job.dsn")).unwrap();
    let c = canonical_dsn(&dsn);
    let s = seeded_dsn(&c, MAX_ORDER_SEED);
    assert_ne!(s, c);
    assert!(crate::specctra::parse_dsn_sexp(&s).is_ok());
}
