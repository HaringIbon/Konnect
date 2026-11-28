//! Pass 33 through served `tools/call` (schema validation and dispatch).
//! Tests that need kicad-cli are ignored by default:
//! `cargo test -p konnect-core --lib -- --ignored pass33`.

use crate::tools::pass31_tests::{call, handler_with, kicad_cli};
use serde_json::json;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

fn board_from(dir: &Path, name: &str) -> PathBuf {
    let board = dir.join("m.kicad_pcb");
    std::fs::write(&board, fixture(name)).unwrap();
    board
}

/// The standing rule's chained test for tidy_routes: follow its own advice
/// (dry run, then apply), then call it again: the defect score falls, the
/// DRC adds nothing, and the second call has nothing left to do or names
/// why (skipped, boxed in).
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn tidy_routes_followed_twice_shrinks_the_defects_then_says_stop() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_from(dir.path(), "pass33_module_j7_41ca058.kicad_pcb");
    let original = std::fs::read_to_string(&board).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let (err, dry) = call(&handler, "tidy_routes", json!({"board": board})).await;
    assert!(!err, "{dry}");
    let before = dry["quality_before"]["defect_score"].as_u64().unwrap();
    assert!(before > 0, "{dry}");
    assert!(!dry["edits"].as_array().unwrap().is_empty(), "{dry}");
    for e in dry["edits"].as_array().unwrap() {
        assert!(e["defect_score_after"].as_u64() < e["defect_score_before"].as_u64(), "{e}");
    }
    let (err, done) = call(&handler, "tidy_routes", json!({"board": board, "dry_run": false})).await;
    assert!(!err, "{done}");
    let after = done["quality_after"]["defect_score"].as_u64().unwrap();
    assert!(after < before, "{before} -> {after}: {done}");
    // KiCad's DRC of the result: no error the original did not have.
    let report_after = crate::tools::cli::run_drc(&kicad_cli(), &board, false).await.unwrap();
    let orig = dir.path().join("orig").join("m.kicad_pcb");
    std::fs::create_dir_all(orig.parent().unwrap()).unwrap();
    std::fs::write(&orig, &original).unwrap();
    let report_before = crate::tools::cli::run_drc(&kicad_cli(), &orig, false).await.unwrap();
    let errors = |r: &crate::tools::cli::DrcReport| r.violations.iter().filter(|v| v.severity == "error").count();
    assert!(errors(&report_after) <= errors(&report_before));
    assert_eq!(report_after.unconnected_items.map(|u| u.len()), report_before.unconnected_items.map(|u| u.len()));
    // Called again: nothing more it can do, or it says why not.
    let (err, again) = call(&handler, "tidy_routes", json!({"board": board})).await;
    assert!(!err, "{again}");
    let edits = again["edits"].as_array().map(Vec::len).unwrap_or(0);
    let score_again = again["quality_before"]["defect_score"].as_u64().unwrap();
    assert_eq!(score_again, after);
    assert!(edits == 0 || again["quality_after"]["defect_score"].as_u64() < Some(after), "a second round only if it helps: {again}");
    if edits == 0 {
        // Every defect left is named: locked, protected or boxed in.
        let rows = again["skipped"].as_array().map(Vec::len).unwrap_or(0);
        assert!(after == 0 || rows > 0, "{again}");
    }
}

