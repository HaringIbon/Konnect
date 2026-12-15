//! Review F-INT1: a design-intent file that exists but cannot be used. The
//! tools that act on the board refuse, as fanout_to_plane and the pin-swap
//! tools do; update_pcb_from_schematic runs on and says so; check_routability
//! keeps its `intent_note`.

use crate::tools::pass31_tests::{call, handler_with};
use serde_json::json;
use std::path::{Path, PathBuf};

const OFFLINE: &str = "ipc:///tmp/konnect-intent-refusal-tests-no-such-socket";

/// The pass 31 two-part board, a project, and an intent file that is not
/// JSON.
fn board_with_broken_intent(dir: &Path) -> (PathBuf, String) {
    let board = dir.join("p.kicad_pcb");
    let text = crate::tools::pass31_tests::two_part_board();
    std::fs::write(&board, &text).unwrap();
    std::fs::write(dir.join("p.kicad_pro"), "{}\n").unwrap();
    std::fs::write(dir.join("p.intent.json"), "{\"schema\": 1, \"nets\": {").unwrap();
    (board, text)
}

fn assert_refused(tool: &str, err: bool, body: &serde_json::Value) {
    assert!(err, "{tool}: {body}");
    let text = body.to_string();
    assert!(text.contains(&format!("{tool} refused: the design intent beside the board cannot be used")), "{tool}: {text}");
    assert!(text.contains("Nothing was changed"), "{tool}: {text}");
}

#[tokio::test]
async fn rip_up_nets_refuses_with_an_unusable_intent() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_with_broken_intent(dir.path());
    let h = handler_with("", OFFLINE).await;
    let (err, body) = call(&h, "rip_up_nets", json!({"board": board, "nets": ["A"], "dry_run": false})).await;
    assert_refused("rip_up_nets", err, &body);
    assert_eq!(body["commit_outcome"], "not_committed", "{body}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
}

#[tokio::test]
async fn tidy_routes_refuses_with_an_unusable_intent() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_with_broken_intent(dir.path());
    let h = handler_with("", OFFLINE).await;
    let (err, body) = call(&h, "tidy_routes", json!({"board": board, "dry_run": false})).await;
    assert_refused("tidy_routes", err, &body);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
}

#[tokio::test]
async fn apply_specctra_ses_refuses_with_an_unusable_intent() {
    let dir = tempfile::tempdir().unwrap();
    let (board, _) = board_with_broken_intent(dir.path());
    let h = handler_with("", OFFLINE).await;
    let (err, body) = call(&h, "apply_specctra_ses", json!({"board": board, "ses_path": dir.path().join("p.ses"), "manifest_path": dir.path().join("p.manifest.json"), "candidate_output_path": dir.path().join("p.routed.kicad_pcb")})).await;
    assert_refused("apply_specctra_ses", err, &body);
}

/// route_path's independent batch is judged by the intent's checks too; it
/// refuses before any trial. A single route's gate does not read the intent.
#[tokio::test]
async fn route_paths_independent_batch_refuses_with_an_unusable_intent() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_with_broken_intent(dir.path());
    let h = handler_with("/bin/false", OFFLINE).await;
    let route = |net: &str, y: f64| json!({"net": net, "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": y}, {"x": 19.2, "y": y}]}]});
    let (err, body) = call(&h, "route_path", json!({"board": board, "independent": true, "routes": [route("A", 10.0), route("B", 12.0)]})).await;
    assert_refused("route_path", err, &body);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
}

/// The DSN export judges plane nets by the intent's roles; it refuses.
#[test]
fn the_dsn_export_refuses_with_an_unusable_intent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.kicad_pcb");
    let board = include_str!("../../tests/fixtures/specctra_native_4layer.kicad_pcb");
    let dsn = include_str!("../../tests/fixtures/specctra_native_4layer.dsn");
    std::fs::write(&path, board).unwrap();
    std::fs::write(dir.path().join("p.kicad_pro"), "{}\n").unwrap();
    assert!(crate::specctra::native::lower(&path, board, dsn).is_ok(), "without an intent file the export runs");
    std::fs::write(dir.path().join("p.intent.json"), "{\"schema\": 2}").unwrap();
    let error = crate::specctra::native::lower(&path, board, dsn).err().expect("refused");
    assert!(format!("{error:#}").contains("export_specctra_dsn refused: the design intent beside the board cannot be used"), "{error:#}");
}
