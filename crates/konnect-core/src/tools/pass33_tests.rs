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


/// Board run N10: an independent batch commits the routes that pass and
/// refuses the one that adds an error, with its location, in one call; the
/// DRC of a board text already checked is not run again.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn route_path_independent_batch_keeps_the_good_route_and_locates_the_bad_one() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let board = board_from(dir.path(), "pass33_module_j7_41ca058.kicad_pcb");
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let good = json!({"net": "/NRF_SWDIO", "paths": [{"layer": "F.Cu", "points": [{"ref": "U4", "pad": "51"}, {"ref": "J7", "pad": "2"}]}]});
    // SWDCLK onto J7.2 (SWDIO's pad): a short.
    let bad = json!({"net": "/NRF_SWDCLK", "paths": [{"layer": "F.Cu", "points": [{"ref": "U4", "pad": "53"}, {"x": 117.715, "y": 109.27}]}]});
    let args = json!({"board": board, "width": 0.2, "independent": true, "routes": [good, bad]});
    let mut dry = args.clone();
    dry["dry_run"] = json!(true);
    let (err, first) = call(&handler, "route_path", dry.clone()).await;
    assert!(!err, "{first}");
    assert_eq!(first["refused_routes"].as_array().unwrap().len(), 1, "{first}");
    assert_eq!(first["refused_routes"][0]["net"], "/NRF_SWDCLK");
    assert!(first["refused_routes"][0]["violations"].as_array().is_some_and(|v| !v.is_empty()), "{first}");
    assert!(first["partial"].is_string());
    // The same dry run again: every DRC is a cache hit.
    let hits = crate::tools::pcb_routing::DRC_CACHE_HITS.load(Ordering::Relaxed);
    let (_, again) = call(&handler, "route_path", dry).await;
    assert_eq!((again["refused_routes"][0]["net"].clone(), again["refused_routes"][0]["why"].clone()), (first["refused_routes"][0]["net"].clone(), first["refused_routes"][0]["why"].clone()));
    assert!(crate::tools::pcb_routing::DRC_CACHE_HITS.load(Ordering::Relaxed) >= hits + 1, "the baseline DRC is reused");
    // Written: the good route only.
    let (err, done) = call(&handler, "route_path", args).await;
    assert!(!err, "{done}");
    assert!(done["written"].is_string(), "{done}");
    let text = std::fs::read_to_string(&board).unwrap();
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let segs = crate::tools::route_quality::segments(&tree);
    assert!(segs.iter().any(|s| s.net == "/NRF_SWDIO" && s.a == (115.15, 106.65) && s.b == (117.715, 109.27)), "the good route is on the board");
    assert!(!segs.iter().any(|s| s.net == "/NRF_SWDCLK" && (s.b == (117.715, 109.27) || s.a == (117.715, 109.27))), "the bad one is not");
    // Every route refused: an error naming each.
    let only_bad = json!({"board": board, "width": 0.2, "independent": true, "dry_run": true, "routes": [
        {"net": "/NRF_SWDCLK", "paths": [{"layer": "F.Cu", "points": [{"ref": "U4", "pad": "53"}, {"x": 117.715, "y": 109.27}]}]},
        {"net": "/NRF_SWDCLK", "paths": [{"layer": "F.Cu", "points": [{"ref": "U4", "pad": "53"}, {"x": 118.985, "y": 108.0}]}]}]});
    let (err, refused) = call(&handler, "route_path", only_bad).await;
    assert!(err, "{refused}");
    assert_eq!(refused["refused_routes"].as_array().unwrap().len(), 2, "{refused}");
}

/// P31 final check N6 (H2 call site): a job exported from the saved file is
/// accepted for KiCad's text of the same board listing its tracks in
/// another order, and refused for a board that really changed.
#[tokio::test]
#[ignore = "needs kicad-cli and KiCad's Python"]
async fn an_offline_job_is_accepted_for_the_same_board_in_another_order() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let copper = "\t(segment (start 9.2 10) (end 9.2 12) (width 0.2) (locked yes) (layer \"F.Cu\") (net \"A\") (uuid \"66660000-0000-4000-8000-000000000001\"))\n\t(segment (start 20.8 10) (end 20.8 12) (width 0.2) (locked yes) (layer \"F.Cu\") (net \"C\") (uuid \"66660000-0000-4000-8000-000000000002\"))\n";
    let text = crate::tools::pass31_tests::two_part_board().replace("\t(gr_rect", &format!("{copper}\t(gr_rect"));
    std::fs::write(&board, &text).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let dsn = dir.path().join("job.dsn");
    let (err, exported) = call(&handler, "export_specctra_dsn", json!({"board": board, "output": dsn})).await;
    assert!(!err, "{exported}");
    let manifest = std::fs::read_to_string(dir.path().join("job.dsn.konnect.json")).unwrap();
    let file = std::fs::read_to_string(&board).unwrap();
    // KiCad's live text of the same board: the two tracks swapped.
    let a = file.find("\t(segment (start 9.2").unwrap();
    let b = file.find("\t(segment (start 20.8").unwrap();
    let first = &file[a..b];
    let end = b + file[b..].find(")\n").unwrap() + 2;
    let second = &file[b..end];
    let live = format!("{}{}{}{}", &file[..a], second, first, &file[end..]);
    assert_ne!(live, file);
    let accepted = crate::specctra_ses::parse_import_plan(&board, &live, &manifest, "(session x)");
    let message = accepted.err().map(|e| format!("{e:#}")).unwrap_or_default();
    assert!(!message.contains("revision does not match"), "the same board in another order: {message}");
    let changed = live.replace("(end 9.2 12)", "(end 9.2 12.5)");
    let refused = crate::specctra_ses::parse_import_plan(&board, &changed, &manifest, "(session x)").err().map(|e| format!("{e:#}")).unwrap_or_default();
    assert!(refused.contains("revision does not match"), "{refused}");
}

/// P31 final check N2: KiCad holding the board (it answers over IPC) gets
/// the remedy "without board_source 'saved'", not the stale-lock text.
#[tokio::test]
async fn a_saved_file_write_refused_while_kicad_holds_the_board_names_the_live_path() {
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    std::fs::write(dir.path().join("~t.kicad_pcb.lck"), "{}").unwrap();
    let path = board.clone();
    let server = crate::test_support::MockIpcServer::spawn("held", move |request| {
        let command = request.message.unwrap();
        let name = command.type_url.rsplit('/').next().unwrap().to_string();
        let document = kiapi::common::types::DocumentSpecifier {
            r#type: kiapi::common::types::DocumentType::DoctypePcb as i32,
            identifier: Some(kiapi::common::types::document_specifier::Identifier::BoardFilename("t.kicad_pcb".into())),
            project: Some(kiapi::common::types::ProjectSpecifier { name: "t".into(), path: path.parent().unwrap().display().to_string() }),
        };
        let ok = |message: Option<prost_types::Any>| kiapi::common::ApiResponse { status: Some(kiapi::common::ApiResponseStatus { status: kiapi::common::ApiStatusCode::AsOk as i32, error_message: String::new() }), header: None, message };
        match name.as_str() {
            "kiapi.common.commands.GetOpenDocuments" => ok(Some(prost_types::Any { type_url: "type.googleapis.com/kiapi.common.commands.GetOpenDocumentsResponse".into(), value: kiapi::common::commands::GetOpenDocumentsResponse { documents: vec![document] }.encode_to_vec() })),
            other => ok(Some(prost_types::Any { type_url: format!("type.googleapis.com/{other}Response"), value: vec![] })),
        }
    });
    let handler = handler_with("kicad-cli", server.address()).await;
    let args = json!({"board": board, "board_source": "saved", "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}], "width": 0.2, "net": "A"});
    let (err, refused) = call(&handler, "route_path", args).await;
    assert!(err, "{refused}");
    let text = refused.to_string();
    assert!(text.contains("without board_source 'saved'") && text.contains("answered over IPC"), "{text}");
    assert!(!text.contains("left from a crash"), "{text}");
}

/// User decision Q6: `any_angle` is schema-validated (a string is refused
/// before the handler runs).
#[tokio::test]
async fn tidy_routes_any_angle_is_schema_validated() {
    let handler = handler_with("kicad-cli", "ipc:///nonexistent/konnect-pass33.sock").await;
    let (err, body) = call(&handler, "tidy_routes", json!({"board": "/nonexistent/m.kicad_pcb", "any_angle": "no"})).await;
    assert!(err, "{body}");
    assert!(body.to_string().contains("any_angle"), "{body}");
}

/// Review M1, the standing rule's chained test for the advice: follow
/// check_design_intent's tidy_routes action until it stops; it must stop
/// (no tidy action, or a different set of nets each time) within three
/// rounds, and tidy_routes called again plans nothing.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn check_design_intents_tidy_advice_converges_when_followed() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_from(dir.path(), "pass33_module_j7_41ca058.kicad_pcb");
    for (from, to) in [("pass33_module.intent.json", "m.intent.json"), ("pass33_module.kicad_pro", "m.kicad_pro")] {
        std::fs::write(dir.path().join(to), fixture(from)).unwrap();
    }
    let project = dir.path().join("m.kicad_pro");
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let mut seen: Vec<serde_json::Value> = Vec::new();
    for round in 0..4 {
        let (err, check) = call(&handler, "check_design_intent", json!({"project": project})).await;
        assert!(!err, "{check}");
        let actions = check["routing_quality"]["needs_action"].as_array().cloned().unwrap_or_default();
        let Some(action) = actions.first() else {
            // Converged: nothing advised; what is left is said to be reported only.
            assert!(check["routing_quality"]["defect_score"].as_u64() == Some(0) || check["routing_quality"]["note"].as_str().is_some_and(|n| n.contains("reported only")), "{}", check["routing_quality"]);
            assert!(round <= 2, "converged only after {round} rounds");
            let (_, again) = call(&handler, "tidy_routes", json!({"board": board})).await;
            assert!(again["edits"].as_array().is_none_or(|e| e.is_empty()), "a second call plans nothing: {again}");
            return;
        };
        assert!(!seen.contains(&action["args"]["nets"]), "the same advice twice: {action}");
        seen.push(action["args"]["nets"].clone());
        let mut args = action["args"].clone();
        args["dry_run"] = json!(false);
        let (err, done) = call(&handler, "tidy_routes", args).await;
        assert!(!err, "{done}");
    }
    panic!("the advice did not converge: {seen:?}");
}

/// The module board (575c5f7, the current hand routes) with its project,
/// rules and intent, as `m.*` in `dir`.
fn module_board(dir: &Path) -> (PathBuf, PathBuf) {
    let board = board_from(dir, "pass33_module_board_575c5f7.kicad_pcb");
    for (from, to) in [("pass33_module.intent.json", "m.intent.json"), ("pass33_module.kicad_pro", "m.kicad_pro"), ("pass33_module.kicad_dru", "m.kicad_dru")] {
        std::fs::write(dir.join(to), fixture(from)).unwrap();
    }
    (board, dir.join("m.kicad_pro"))
}

/// Final check N1 and N5 (the checker's served chain, `pass33-final-artefacts/
/// scripts/offline_chain.py`, on the module board): follow
/// check_design_intent's advice the way tidy_routes asks (dry run first, then
/// apply). The apply makes every edit the dry run accepted (the memory is per
/// edit: a dry run's one refusal does not drop its net's other edits); the
/// advice stops within three rounds, never repeats itself, and names what is
/// left as reported only; a plain tidy_routes then plans nothing at all.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn the_module_advice_followed_dry_run_first_applies_every_accepted_edit_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let (board, project) = module_board(dir.path());
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let mut seen: Vec<serde_json::Value> = Vec::new();
    let mut scores = Vec::new();
    for round in 0..4 {
        let (err, check) = call(&handler, "check_design_intent", json!({"project": project})).await;
        assert!(!err, "{check}");
        let quality = &check["routing_quality"];
        scores.push(quality["defect_score"].as_u64().unwrap());
        let actions = quality["needs_action"].as_array().cloned().unwrap_or_default();
        let Some(action) = actions.first() else {
            assert!(round >= 1 && round <= 3, "converged after {round} rounds: {scores:?}");
            assert!(quality["note"].as_str().is_some_and(|n| n.contains("reported only")), "{quality}");
            // A plain tidy plans nothing: every edit left was refused on
            // this board, every net left is settled.
            let (err, again) = call(&handler, "tidy_routes", json!({"board": board})).await;
            assert!(!err, "{again}");
            assert!(again["edits_planned"].as_u64().unwrap_or(0) == 0 && again["edits"].as_array().is_none_or(|e| e.is_empty()), "a plain tidy plans nothing: {again}");
            assert!(scores.windows(2).all(|w| w[1] <= w[0]), "{scores:?}");
            assert!(scores.last() < scores.first(), "{scores:?}");
            return;
        };
        assert!(!seen.contains(&action["args"]["nets"]), "the same advice twice (round {round}): {action}");
        seen.push(action["args"]["nets"].clone());
        let mut dry = action["args"].clone();
        dry["dry_run"] = json!(true);
        let (err, planned) = call(&handler, "tidy_routes", dry).await;
        assert!(!err, "{planned}");
        let mut apply = action["args"].clone();
        apply["dry_run"] = json!(false);
        let (err, done) = call(&handler, "tidy_routes", apply).await;
        assert!(!err, "{done}");
        // N1: every edit the dry run accepted is made (as a set: net, kind,
        // place), and the score is the one the dry run promised.
        let ids = |body: &serde_json::Value| -> Vec<String> {
            let mut v: Vec<String> = body["edits"].as_array().into_iter().flatten().map(|e| format!("{} {} {}", e["net"], e["kind"], e["at"])).collect();
            v.sort();
            v
        };
        assert_eq!(ids(&done), ids(&planned), "round {round}: the apply makes what the dry run accepted\ndry: {planned}\napply: {done}");
        assert_eq!(done["quality_after"]["defect_score"], planned["quality_after"]["defect_score"], "round {round}");
    }
    panic!("the advice did not converge: {seen:?} {scores:?}");
}

/// Review M2 (the reviewer's G/B case, `pass33-review-artefacts/scripts/indep.py`):
/// a good partial route on a multi-pad net is not refused because another
/// route in the batch shorts, in either order.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_good_partial_route_is_kept_when_another_in_the_batch_fails() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_from(dir.path(), "pass33_module_unrouted_cut.kicad_pcb");
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let g = json!({"net": "/NRST", "paths": [{"layer": "F.Cu", "points": [{"ref": "U1", "pad": "7"}, {"x": 110.25, "y": 118.6}, {"ref": "C12", "pad": "1"}]}]});
    let b = json!({"net": "GND", "paths": [{"layer": "F.Cu", "points": [{"ref": "C12", "pad": "2"}, {"x": 110.425, "y": 117.95}]}]});
    for routes in [json!([g, b]), json!([b, g])] {
        let (err, r) = call(&handler, "route_path", json!({"board": board, "dry_run": true, "independent": true, "width": 0.2, "routes": routes})).await;
        assert!(!err, "{r}");
        let refused: Vec<&str> = r["refused_routes"].as_array().unwrap().iter().map(|x| x["net"].as_str().unwrap()).collect();
        assert_eq!(refused, vec!["GND"], "{r}");
        assert_eq!(r["would_commit"], true, "{r}");
    }
}

/// The startup race (review follow-up): KiCad answers IPC but lists no board
/// document (pcbnew still loading). Every saved-file write refuses as busy
/// (`editor_not_ready`, retry hint) and leaves the file unchanged; a dry run
/// still reads the saved file.
#[tokio::test]
async fn saved_file_writes_refuse_while_kicad_lists_no_document() {
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let text = crate::tools::pass31_tests::two_part_board();
    std::fs::write(&board, &text).unwrap();
    let id = crate::tools::board_history::write_checkpoint(&board, &text, "start", "saved file").unwrap();
    std::fs::write(&board, text.replace("(gr_rect", "(gr_line (start 1 1) (end 2 2) (layer \"F.SilkS\") (uuid \"77770000-0000-4000-8000-000000000001\"))\n\t(gr_rect")).unwrap();
    let before = std::fs::read_to_string(&board).unwrap();
    let server = crate::test_support::MockIpcServer::spawn("loading", move |request| {
        let command = request.message.unwrap();
        let name = command.type_url.rsplit('/').next().unwrap().to_string();
        let ok = |message: Option<prost_types::Any>| kiapi::common::ApiResponse { status: Some(kiapi::common::ApiResponseStatus { status: kiapi::common::ApiStatusCode::AsOk as i32, error_message: String::new() }), header: None, message };
        match name.as_str() {
            "kiapi.common.commands.GetOpenDocuments" => ok(Some(prost_types::Any { type_url: "type.googleapis.com/kiapi.common.commands.GetOpenDocumentsResponse".into(), value: kiapi::common::commands::GetOpenDocumentsResponse { documents: vec![] }.encode_to_vec() })),
            other => ok(Some(prost_types::Any { type_url: format!("type.googleapis.com/{other}Response"), value: vec![] })),
        }
    });
    let handler = handler_with("kicad-cli", server.address()).await;
    // The endpoint's process here is this test process: a large start-up
    // window stands for a KiCad that has just started.
    crate::tools::pcb_board::set_startup_window_for_test(&board, 1_000_000);
    let route = json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}]});
    let (err, refused) = call(&handler, "route_path", route.clone()).await;
    assert!(err && refused.to_string().contains("lists no board document yet"), "{refused}");
    assert!(refused.to_string().contains("editor_not_ready"), "{refused}");
    assert!(refused["error"]["retry_after_s"].as_u64().is_some_and(|s| (1..=15).contains(&s)), "{refused}");
    // tidy_routes on a board with edits (the J7 fixture): its trial runs on
    // the saved text, then the write refuses.
    let j7 = dir.path().join("j7");
    std::fs::create_dir_all(&j7).unwrap();
    let j7_board = board_from(&j7, "pass33_module_j7_41ca058.kicad_pcb");
    crate::tools::pcb_board::set_startup_window_for_test(&j7_board, 1_000_000);
    let j7_before = std::fs::read_to_string(&j7_board).unwrap();
    let (err, refused) = call(&handler, "tidy_routes", json!({"board": j7_board, "dry_run": false})).await;
    assert!(err && refused.to_string().contains("lists no board document yet"), "{refused}");
    assert_eq!(std::fs::read_to_string(&j7_board).unwrap(), j7_before);
    let (err, refused) = call(&handler, "restore_checkpoint", json!({"board": board, "checkpoint": id})).await;
    assert!(err && refused.to_string().contains("lists no board document yet"), "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before, "the saved file is untouched");
    // Final check N2: a KiCad that has listed no document for longer than a
    // start-up takes gets a final refusal: no retry hint, a person must act.
    crate::tools::pcb_board::set_startup_window_for_test(&board, 0);
    let (err, last) = call(&handler, "route_path", route).await;
    assert!(err, "{last}");
    assert!(last["error"]["retry_after_s"].is_null() && last["retry"] == false, "{last}");
    assert!(last["message"].as_str().unwrap().contains("Ask the user") && last["needs_action"][0]["action"] == "ask_user", "{last}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before, "the saved file is untouched");
}

/// The startup race as seen live: pcbnew runs with the board but serves no
/// IPC yet and has no lock. A process named `pcbnew` whose command line names
/// the board makes every saved-file write refuse as busy.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn saved_file_writes_refuse_while_a_pcbnew_for_the_board_is_starting() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    let before = std::fs::read_to_string(&board).unwrap();
    // A stand-in pcbnew: `tail -f <board>` under the name pcbnew.
    let fake = dir.path().join("pcbnew");
    std::os::unix::fs::symlink("/usr/bin/tail", &fake).unwrap();
    let child = StandIn::spawn(&fake, &board);
    assert_eq!(crate::tools::pcb_board::kicad_process_for(&board), Some(child.id()));
    let handler = handler_with("kicad-cli", "ipc:///nonexistent/konnect-pass33.sock").await;
    let route = json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}]});
    crate::tools::pcb_board::set_startup_window_for_test(&board, 1_000_000);
    let (err, refused) = call(&handler, "route_path", route.clone()).await;
    assert!(err && refused.to_string().contains("may still be opening it") && refused.to_string().contains("editor_not_ready"), "{refused}");
    assert!(refused["error"]["retry_after_s"].as_u64().is_some_and(|s| (1..=15).contains(&s)), "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before, "the saved file is untouched");
    // Final check N2: the diagnosis is bounded in time. The same process,
    // older than the start-up window, no longer blocks the write (no lock,
    // no IPC: nothing holds the board).
    crate::tools::pcb_board::set_startup_window_for_test(&board, 0);
    let (err, written) = call(&handler, "route_path", route).await;
    assert!(!err && written["written"].is_string(), "{written}");
    drop(child);
    assert_eq!(crate::tools::pcb_board::kicad_process_for(&board), None, "gone with the process");
}

/// Final check N9: a stand-in KiCad process (`tail -f <file>` under the name
/// `pcbnew` or `kicad`) that is killed when it goes out of scope, so a
/// failing assertion cannot leave a process that every owner check on this
/// machine (`pgrep -x pcbnew`) takes for a running pcbnew.
#[cfg(target_os = "linux")]
pub(crate) struct StandIn(std::process::Child);

#[cfg(target_os = "linux")]
impl StandIn {
    /// `exe` is a symlink to `tail` named like the KiCad program; `arg` the
    /// file its command line names. Waits until the process is visible.
    pub(crate) fn spawn(exe: &Path, arg: &Path) -> Self {
        let child = std::process::Command::new(exe).arg("-f").arg(arg).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        Self(child)
    }

    pub(crate) fn id(&self) -> u32 {
        self.0.id()
    }
}

#[cfg(target_os = "linux")]
impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// N9: the stand-in is gone after a panic in the test that owns it.
#[cfg(target_os = "linux")]
#[test]
fn a_stand_in_kicad_process_ends_when_its_test_panics() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("t.kicad_pcb");
    std::fs::write(&file, "(kicad_pcb)").unwrap();
    let fake = dir.path().join("pcbnew");
    std::os::unix::fs::symlink("/usr/bin/tail", &fake).unwrap();
    let pid = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let seen = pid.clone();
    let (fake2, file2) = (fake.clone(), file.clone());
    let outcome = std::thread::spawn(move || {
        let child = StandIn::spawn(&fake2, &file2);
        seen.store(child.id(), std::sync::atomic::Ordering::SeqCst);
        panic!("an assertion fails while the stand-in runs");
    })
    .join();
    assert!(outcome.is_err());
    let pid = pid.load(std::sync::atomic::Ordering::SeqCst);
    assert!(pid > 0);
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    assert!(state.is_empty() || state.split_whitespace().nth(2) == Some("Z"), "the stand-in still runs: {state}");
    assert_eq!(crate::tools::pcb_board::kicad_process_for(&file), None);
}

// ─── Final check N2 and N7: the startup-race rule ──────────────────────────

fn proc_(pid: u32, name: &str, age: u64) -> crate::tools::pcb_board::KiCadProcess {
    crate::tools::pcb_board::KiCadProcess { pid, name: name.into(), age_s: Some(age) }
}

/// Each branch of the rule, from the evidence (window 60 s).
#[test]
fn the_startup_race_rule_ends_and_believes_the_endpoints_own_answer() {
    use crate::tools::pcb_board::{startup_verdict, KiCadAnswer::*, StartupVerdict::*};
    let pm = proc_(10, "kicad", 5);
    let pcbnew = proc_(20, "pcbnew", 58);
    // Nothing answers, a pcbnew naming the board started 58 s ago: starting,
    // retry in the 2 s left; 60 s or older: the write may go on.
    assert_eq!(startup_verdict(NoAnswer, &[pcbnew.clone()], None, None, 60), Starting { process: pcbnew.clone(), retry_after_s: 2 });
    assert_eq!(startup_verdict(NoAnswer, &[proc_(20, "pcbnew", 60)], None, None, 60), Proceed);
    assert_eq!(startup_verdict(NoAnswer, &[proc_(20, "pcbnew", 1)], None, None, 60), Starting { process: proc_(20, "pcbnew", 1), retry_after_s: 15 });
    // N2: the project manager answers "no PCB editor" for itself: it is not
    // loading the board, however young.
    assert_eq!(startup_verdict(NoPcbEditor, &[pm.clone()], Some((10, Some(5))), None, 60), Proceed);
    // ... but its answer says nothing about another KiCad process.
    assert_eq!(startup_verdict(NoPcbEditor, &[pm.clone()], Some((99, Some(500))), None, 60), Starting { process: pm.clone(), retry_after_s: 15 });
    assert_eq!(startup_verdict(NoPcbEditor, &[pm.clone()], None, None, 60), Starting { process: pm.clone(), retry_after_s: 15 });
    assert_eq!(startup_verdict(NoPcbEditor, &[proc_(10, "kicad", 3600)], None, None, 60), Proceed);
    // N7: another board listed wins over the command line of the endpoint's
    // own process, and when the endpoint's process is unknown.
    assert_eq!(startup_verdict(OtherBoards, &[proc_(20, "pcbnew", 5)], Some((20, Some(5))), None, 60), Proceed);
    assert_eq!(startup_verdict(OtherBoards, &[proc_(20, "pcbnew", 5)], None, None, 60), Proceed);
    assert_eq!(startup_verdict(OtherBoards, &[proc_(20, "pcbnew", 5)], Some((30, Some(900))), None, 60), Starting { process: proc_(20, "pcbnew", 5), retry_after_s: 15 });
    // No board document listed: loading while young, then a person.
    assert_eq!(startup_verdict(NoBoardDocument, &[], Some((30, Some(50))), None, 60), Loading { retry_after_s: 10 });
    assert_eq!(startup_verdict(NoBoardDocument, &[], Some((30, Some(61))), None, 60), NeedsUser { owner_age_s: Some(61) });
    assert_eq!(startup_verdict(NoBoardDocument, &[], None, Some(3), 60), Loading { retry_after_s: 15 });
    assert_eq!(startup_verdict(NoBoardDocument, &[], None, Some(75), 60), NeedsUser { owner_age_s: None });
    // An inconclusive answer (a rejection) counts every young process.
    assert_eq!(startup_verdict(Inconclusive, &[pm.clone()], Some((10, Some(5))), None, 60), Starting { process: pm, retry_after_s: 15 });
    assert_eq!(startup_verdict(Inconclusive, &[], Some((10, Some(5))), None, 60), Proceed);
}

/// The process that serves an endpoint is found (here: this test process
/// binding a Unix socket), and its age is read.
#[cfg(target_os = "linux")]
#[test]
fn the_endpoints_own_process_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("api.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    assert_eq!(crate::tools::pcb_board::endpoint_owner(&format!("ipc://{}", path.display())), Some(std::process::id()));
    assert_eq!(crate::tools::pcb_board::endpoint_owner(&format!("ipc://{}", dir.path().join("none.sock").display())), None);
    // KiCad's second instance binds api-<pid>.sock.
    let pid_sock = dir.path().join(format!("api-{}.sock", std::process::id()));
    std::fs::write(&pid_sock, "").unwrap();
    assert_eq!(crate::tools::pcb_board::endpoint_owner(&format!("ipc://{}", pid_sock.display())), Some(std::process::id()));
    let age = crate::tools::pcb_board::process_age_s(std::process::id()).unwrap();
    assert!(age < 24 * 3600, "{age}");
}

/// A mock KiCad answering every command AS_UNHANDLED: the project manager
/// with no PCB editor open.
fn project_manager_mock() -> crate::test_support::MockIpcServer {
    use konnect_ipc::gen::kiapi;
    crate::test_support::MockIpcServer::spawn("project-manager", |_| kiapi::common::ApiResponse {
        status: Some(kiapi::common::ApiResponseStatus { status: kiapi::common::ApiStatusCode::AsUnhandled as i32, error_message: "no handler available for request of type kiapi.common.commands.GetOpenDocuments".into() }),
        header: None,
        message: None,
    })
}

/// Final check N2 (live case, through tools/call): KiCad answers "no PCB
/// editor" and a `kicad` process names the project. When that process is not
/// the endpoint (here the endpoint is this test process), it may be starting
/// the board: refused with a bounded retry hint that names the project
/// manager; once it is older than the start-up window, the write goes to the
/// file. With no process at all the write goes to the file at once (as at
/// bbda7c0).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_project_manager_without_the_pcb_editor_blocks_writes_only_while_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    let project = dir.path().join("t.kicad_pro");
    std::fs::write(&project, "{}").unwrap();
    let server = project_manager_mock();
    let handler = handler_with("kicad-cli", server.address()).await;
    let route = |y: f64| json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": y}]}]});
    // No KiCad process names the board: written.
    let (err, written) = call(&handler, "route_path", route(12.0)).await;
    assert!(!err && written["written"].is_string(), "{written}");
    // A young `kicad` naming the project, not the endpoint: starting.
    let fake = dir.path().join("kicad");
    std::os::unix::fs::symlink("/usr/bin/tail", &fake).unwrap();
    let child = StandIn::spawn(&fake, &project);
    crate::tools::pcb_board::set_startup_window_for_test(&board, 1_000_000);
    let before = std::fs::read_to_string(&board).unwrap();
    let (err, refused) = call(&handler, "route_path", route(13.0)).await;
    assert!(err && refused["error"]["kind"] == "editor_not_ready", "{refused}");
    assert!(refused["message"].as_str().unwrap().contains("KiCad's project manager") && refused["message"].as_str().unwrap().contains(&child.id().to_string()), "{refused}");
    assert!(refused["error"]["retry_after_s"].as_u64().is_some_and(|s| (1..=15).contains(&s)), "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before);
    // Older than the window: written.
    crate::tools::pcb_board::set_startup_window_for_test(&board, 0);
    let (err, written) = call(&handler, "route_path", route(13.0)).await;
    assert!(!err && written["written"].is_string(), "{written}");
    drop(child);
}

/// A mock KiCad holding `other` only, on an `ipc://` socket file (so its
/// process, this test process, is known as the endpoint's owner).
fn kicad_holding_other_at(socket: &Path, other: &Path) -> crate::test_support::MockIpcServer {
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    let document = kiapi::common::types::DocumentSpecifier {
        r#type: kiapi::common::types::DocumentType::DoctypePcb as i32,
        identifier: Some(kiapi::common::types::document_specifier::Identifier::BoardFilename(other.file_name().unwrap().to_string_lossy().to_string())),
        project: Some(kiapi::common::types::ProjectSpecifier { name: "other".into(), path: other.parent().unwrap().display().to_string() }),
    };
    crate::test_support::MockIpcServer::spawn_at(format!("ipc://{}", socket.display()), move |request| {
        let command = request.message.unwrap();
        let ok = |message: Option<prost_types::Any>| kiapi::common::ApiResponse { status: Some(kiapi::common::ApiResponseStatus { status: kiapi::common::ApiStatusCode::AsOk as i32, error_message: String::new() }), header: None, message };
        if command.type_url.ends_with("GetOpenDocuments") {
            return ok(Some(prost_types::Any { type_url: "type.googleapis.com/kiapi.common.commands.GetOpenDocumentsResponse".into(), value: kiapi::common::commands::GetOpenDocumentsResponse { documents: vec![document.clone()] }.encode_to_vec() }));
        }
        ok(None)
    })
}

/// Final check N7: the three saved-file gates (the shared write gate, the
/// file-only guard and the saved-file hold) give one answer for each case.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_three_saved_file_gates_agree() {
    use crate::tools::pcb_board::{attempt_ipc_write, board_mock, refuse_if_board_open_in_kicad, saved_file_hold, BoardWrite};
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    let other = dir.path().join("other.kicad_pcb");
    std::fs::write(&other, "").unwrap();
    // The endpoint's process unknown (an in-process endpoint has no file).
    let holding_other = board_mock::spawn_kicad_holding_board(&other, |_| None);
    // The endpoint's process known (this test process, not the stand-in).
    let socket = dir.path().join("api.sock");
    let holding_other_known = kicad_holding_other_at(&socket, &other);
    let pm = project_manager_mock();
    let fake = dir.path().join("pcbnew");
    std::os::unix::fs::symlink("/usr/bin/tail", &fake).unwrap();
    async fn verdicts(address: &str, board: &Path) -> [bool; 3] {
        let ctx = board_mock::ctx_talking_to(address.to_string());
        let shared = matches!(attempt_ipc_write(&ctx, board, "test", |_| Ok(())).await.unwrap(), BoardWrite::Refused(_));
        let guard = refuse_if_board_open_in_kicad(&ctx, board, "test").await.unwrap().is_some();
        let hold = saved_file_hold(&ctx, board, "test").await.unwrap().is_some();
        [shared, guard, hold]
    }
    // No process: another board listed or no PCB editor → every gate lets the
    // file write go on (the shared gate refuses AS_UNHANDLED as before, #577).
    assert_eq!(verdicts(holding_other.address(), &board).await, [false, false, false]);
    assert_eq!(verdicts(holding_other_known.address(), &board).await, [false, false, false]);
    assert_eq!(verdicts(pm.address(), &board).await[1..], [false, false]);
    // A young pcbnew names this board.
    let child = StandIn::spawn(&fake, &board);
    crate::tools::pcb_board::set_startup_window_for_test(&board, 1_000_000);
    // The endpoint lists another board and is not that process (or is not
    // known): N7, the list wins.
    assert_eq!(verdicts(holding_other.address(), &board).await, [false, false, false]);
    // The endpoint is known to be another process: that pcbnew may be
    // starting with this board, every gate refuses.
    assert_eq!(verdicts(holding_other_known.address(), &board).await, [true, true, true]);
    // Nothing answering: every gate refuses.
    assert_eq!(verdicts("", &board).await, [true, true, true]);
    // Older than the window: every gate lets it go on.
    crate::tools::pcb_board::set_startup_window_for_test(&board, 0);
    assert_eq!(verdicts(holding_other_known.address(), &board).await, [false, false, false]);
    assert_eq!(verdicts("", &board).await, [false, false, false]);
    drop(child);
}

/// A stand-in kicad-cli: before its DRC it runs `hook` (a shell line), then
/// writes a clean report (no violation, nothing unconnected) where
/// `--output` says. For gates whose DRC result does not matter.
#[cfg(target_os = "linux")]
fn fake_kicad_cli(dir: &Path, hook: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-kicad-cli");
    std::fs::write(&script, format!("#!/bin/sh\n{hook}\nout=\"\"; prev=\"\"\nfor a in \"$@\"; do [ \"$prev\" = \"--output\" ] && out=\"$a\"; prev=\"$a\"; done\nprintf '{{\"violations\":[],\"unconnected_items\":[],\"schematic_parity\":[]}}' > \"$out\"\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// Kills the process whose pid a file holds (a stand-in started by a script).
#[cfg(target_os = "linux")]
struct KillByPidFile(PathBuf);

#[cfg(target_os = "linux")]
impl Drop for KillByPidFile {
    fn drop(&mut self) {
        if let Some(pid) = std::fs::read_to_string(&self.0).ok().and_then(|p| p.trim().parse::<i32>().ok()) {
            let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
        }
    }
}

/// Final check N6: route_path checks the startup-race guard again right
/// before its write, not only before its DRC trial. Here a pcbnew naming the
/// board starts during the trial (the stand-in kicad-cli starts it): the
/// write is refused and the file is untouched.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn route_path_checks_the_race_guard_right_before_its_write() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    let before = std::fs::read_to_string(&board).unwrap();
    let fake = dir.path().join("pcbnew");
    std::os::unix::fs::symlink("/usr/bin/tail", &fake).unwrap();
    let pid_file = dir.path().join("standin.pid");
    let _kill = KillByPidFile(pid_file.clone());
    // `timeout` ends the stand-in even if this test is killed.
    let hook = format!("[ -f '{pid}' ] || {{ timeout 120 '{fake}' -f '{board}' >/dev/null 2>&1 & echo $! > '{pid}'; sleep 0.3; }}", pid = pid_file.display(), fake = fake.display(), board = board.display());
    let cli = fake_kicad_cli(dir.path(), &hook);
    crate::tools::pcb_board::set_startup_window_for_test(&board, 1_000_000);
    let handler = handler_with(cli.to_str().unwrap(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let route = json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}]});
    let (err, refused) = call(&handler, "route_path", route).await;
    assert!(pid_file.is_file(), "the trial ran: {refused}");
    assert!(err && refused["error"]["kind"] == "editor_not_ready", "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before, "the saved file is untouched");
}

/// A board where net A's two pads sit either side of a thin G pour that joins
/// G's two pads, and net C's two pads stand apart: a route of A across the
/// pour cuts it (G's unconnected count rises), a route of C is harmless.
fn pour_cut_board() -> String {
    let pad = |r: &str, x: f64, y: f64, net: &str, u: u32| {
        format!("\t(footprint \"T:P\" (layer \"F.Cu\") (uuid \"5555{u:04}-0000-4000-8000-000000000000\") (at {x} {y}) (property \"Reference\" \"{r}\" (at 0 -1.5 0) (layer \"F.Fab\") (uuid \"5555{u:04}-0000-4000-8000-000000000001\") (effects (font (size 0.5 0.5) (thickness 0.1)))) (pad \"1\" smd rect (at 0 0) (size 0.8 0.8) (layers \"F.Cu\" \"F.Mask\") (net \"{net}\") (uuid \"5555{u:04}-0000-4000-8000-000000000002\")))\n")
    };
    let parts = [pad("P1", 12.0, 7.0, "A", 1), pad("P2", 12.0, 13.0, "A", 2), pad("P3", 8.0, 10.0, "G", 3), pad("P4", 22.0, 10.0, "G", 4), pad("P5", 25.0, 5.0, "C", 5), pad("P6", 27.0, 5.0, "C", 6)].concat();
    let zone = "\t(zone (net \"G\") (layer \"F.Cu\") (uuid \"55550000-0000-4000-8000-0000000000ff\") (hatch edge 0.5) (connect_pads yes (clearance 0.2)) (min_thickness 0.2) (filled_areas_thickness no) (fill yes (thermal_gap 0.3) (thermal_bridge_width 0.3) (island_removal_mode 1)) (polygon (pts (xy 7 9.4) (xy 23 9.4) (xy 23 10.6) (xy 7 10.6))))\n";
    format!(
        "(kicad_pcb\n\t(version 20260206)\n\t(generator \"pcbnew\")\n\t(generator_version \"10.0\")\n\t(general (thickness 1.6) (legacy_teardrops no))\n\t(paper \"A4\")\n\t(layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user) (1 \"F.Mask\" user) (3 \"B.Mask\" user) (5 \"F.SilkS\" user \"F.Silkscreen\") (13 \"F.Fab\" user))\n\t(setup (pad_to_mask_clearance 0))\n\t(gr_rect (start 0 0) (end 30 20) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\") (uuid \"55550000-0000-4000-8000-0000000000ee\"))\n{parts}{zone})\n"
    )
}

/// Final check N8: a batch route that raises another net's unconnected count
/// (it cuts G's pour) is named alone, and the harmless route in the same
/// batch is kept; before, the whole batch was refused as "A + C".
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_route_that_cuts_another_nets_pour_is_named_and_the_rest_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("m.kicad_pcb");
    std::fs::write(&board, pour_cut_board()).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let a = json!({"net": "A", "paths": [{"layer": "F.Cu", "points": [{"ref": "P1", "pad": "1"}, {"ref": "P2", "pad": "1"}]}]});
    let c = json!({"net": "C", "paths": [{"layer": "F.Cu", "points": [{"ref": "P5", "pad": "1"}, {"ref": "P6", "pad": "1"}]}]});
    // A alone cuts the pour: its trial shows G's new unconnected item (the
    // single-route gate counts, and A's own connection made up for it).
    let (_, alone) = call(&handler, "route_path", json!({"board": board, "dry_run": true, "width": 0.2, "routes": [a.clone()]})).await;
    assert!(alone["drc_trial"]["new_unconnected"].to_string().contains("Zone [G]"), "A alone must cut the pour: {alone}");
    for routes in [json!([a, c]), json!([c, a])] {
        let (err, r) = call(&handler, "route_path", json!({"board": board, "dry_run": true, "independent": true, "width": 0.2, "routes": routes})).await;
        assert!(!err, "{r}");
        let refused: Vec<&str> = r["refused_routes"].as_array().unwrap().iter().map(|x| x["net"].as_str().unwrap()).collect();
        assert_eq!(refused, vec!["A"], "{r}");
        assert!(r["refused_routes"][0].to_string().contains("Zone [G]") || r["refused_routes"][0].to_string().contains("unconnected"), "{r}");
        assert_eq!(r["would_commit"], true, "{r}");
    }
}

/// Final check N5 (MUT_R3): saved_file_hold's Rejected arm. KiCad answers
/// "no PCB editor" to route_path's probe and to its early hold check, then,
/// at the hold check right before the write, refuses (AS_NOT_READY: KiCad
/// starting up). The write is refused as not ready and the file untouched.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_kicad_that_refuses_at_the_write_check_blocks_the_saved_file_write() {
    use konnect_ipc::gen::kiapi;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    let before = std::fs::read_to_string(&board).unwrap();
    let seen = std::sync::Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    let server = crate::test_support::MockIpcServer::spawn("unhandled-then-not-ready", move |request| {
        let asked_documents = request.message.as_ref().is_some_and(|m| m.type_url.ends_with("GetOpenDocuments"));
        let n = if asked_documents { count.fetch_add(1, Ordering::SeqCst) + 1 } else { count.load(Ordering::SeqCst) };
        let (status, text) = if n <= 2 { (kiapi::common::ApiStatusCode::AsUnhandled, "no handler available for request of type kiapi.common.commands.GetOpenDocuments") } else { (kiapi::common::ApiStatusCode::AsNotReady, "KiCad is not ready to reply") };
        kiapi::common::ApiResponse { status: Some(kiapi::common::ApiResponseStatus { status: status as i32, error_message: text.into() }), header: None, message: None }
    });
    let cli = fake_kicad_cli(dir.path(), "");
    let handler = handler_with(cli.to_str().unwrap(), server.address()).await;
    let route = json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}]});
    let (err, refused) = call(&handler, "route_path", route).await;
    assert!(seen.load(Ordering::SeqCst) >= 3, "the write-time check asked KiCad: {refused}");
    assert!(err && refused["error"]["kind"] == "editor_not_ready" && refused["error"]["original_kind"] == "rejected", "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), before, "the saved file is untouched");
}

/// Final check N5 (R1's sibling): the Specctra export's own probe treats an
/// empty document list as loading, as every write gate does.
#[tokio::test]
async fn the_offline_export_refuses_while_kicad_lists_no_document() {
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    let server = crate::test_support::MockIpcServer::spawn("loading-export", move |request| {
        let command = request.message.unwrap();
        let ok = |message: Option<prost_types::Any>| kiapi::common::ApiResponse { status: Some(kiapi::common::ApiResponseStatus { status: kiapi::common::ApiStatusCode::AsOk as i32, error_message: String::new() }), header: None, message };
        if command.type_url.ends_with("GetOpenDocuments") {
            return ok(Some(prost_types::Any { type_url: "type.googleapis.com/kiapi.common.commands.GetOpenDocumentsResponse".into(), value: kiapi::common::commands::GetOpenDocumentsResponse { documents: vec![] }.encode_to_vec() }));
        }
        ok(None)
    });
    crate::tools::pcb_board::set_startup_window_for_test(&board, 1_000_000);
    let handler = handler_with("kicad-cli", server.address()).await;
    let (err, refused) = call(&handler, "export_specctra_dsn", json!({"board": board, "output": dir.path().join("job.dsn")})).await;
    assert!(err && refused.to_string().contains("lists no board document yet") && refused["error"]["kind"] == "editor_not_ready", "{refused}");
    assert!(!dir.path().join("job.dsn").exists());
}

/// Final check N5 (MUT_M2C, the checker's `indep_pair.py` case on the
/// unrouted module with its intent and rules): a refused pair half takes its
/// partner with it (a half-routed pair fails its own skew rule), and the
/// good route in the batch is kept, in both orders.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_refused_pair_half_takes_its_partner_and_the_good_route_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_from(dir.path(), "pass33_module_before_routing.kicad_pcb");
    for (from, to) in [("pass33_module.intent.json", "m.intent.json"), ("pass33_module.kicad_pro", "m.kicad_pro"), ("pass33_module_before_routing.kicad_dru", "m.kicad_dru")] {
        std::fs::write(dir.path().join(to), fixture(from)).unwrap();
    }
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let g = json!({"net": "/NRST", "paths": [{"layer": "F.Cu", "points": [{"ref": "U1", "pad": "7"}, {"x": 110.25, "y": 118.6}, {"ref": "C12", "pad": "1"}]}]});
    let p = json!({"net": "/USB_D_P", "paths": [{"layer": "B.Cu", "points": [{"ref": "U2", "pad": "6"}, {"x": 111.95, "y": 130.4}]}]});
    let n = json!({"net": "/USB_D_N", "paths": [{"layer": "B.Cu", "points": [{"ref": "U2", "pad": "4"}, {"x": 111.2, "y": 131.3625}]}]});
    // The D_P stub alone is fine; D_N alone runs onto U2.5. Their lengths
    // (0.96 and 1.15 mm) keep the pair's skew rule (1.27 mm) quiet, so no
    // violation names D_P: only the pair grouping refuses it.
    let (err, alone) = call(&handler, "route_path", json!({"board": board, "dry_run": true, "routes": [p.clone()]})).await;
    assert!(!err && alone["would_commit"] == true, "{alone}");
    for routes in [json!([g, p, n]), json!([g, n, p])] {
        let (err, r) = call(&handler, "route_path", json!({"board": board, "dry_run": true, "independent": true, "routes": routes})).await;
        assert!(!err, "{r}");
        let mut refused: Vec<String> = r["refused_routes"].as_array().unwrap().iter().map(|x| x["net"].as_str().unwrap().split(' ').next().unwrap().to_string()).collect();
        refused.sort();
        assert_eq!(refused, vec!["/USB_D_N".to_string(), "/USB_D_P".to_string()], "{r}");
        let kept: Vec<&str> = r["routes"].as_array().unwrap().iter().map(|x| x["net"].as_str().unwrap()).collect();
        assert_eq!(kept, vec!["/NRST"], "{r}");
    }
}

/// Final check N5 (MUT_L1A, MUT_L1B): the per-net check runs before the DRC
/// trial (L1A) and again after it (L1B). The eth board's /PROBE_LED_A (cut
/// from the current board): its two edits at one via each lower their
/// chain's score but together not the net's, so they are dropped before the
/// trial and no retrial is needed.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn edits_that_do_not_improve_their_net_are_dropped_before_the_drc_trial() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_from(dir.path(), "pass33_eth_probe_led_cut.kicad_pcb");
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let (err, dry) = call(&handler, "tidy_routes", json!({"board": board, "nets": ["/PROBE_LED_A"]})).await;
    assert!(!err, "{dry}");
    let rejected = dry["rejected"].as_array().unwrap();
    assert_eq!(rejected.len(), 2, "{dry}");
    assert!(rejected.iter().all(|r| r["why"].as_str().unwrap().contains("whole-board defect score would not fall")), "{dry}");
    assert_eq!(dry["retrial_after_net_check"], false, "dropped before the trial, so no retrial: {dry}");
    assert_eq!(dry["drc_trials"], 0, "nothing left to trial: {dry}");
}

/// A stand-in kicad-cli whose DRC reports one clearance error on any track
/// from `a` to `b` (either way, to the micrometre) and is clean otherwise.
#[cfg(target_os = "linux")]
fn kicad_cli_refusing_segment(dir: &Path, a: (f64, f64), b: (f64, f64)) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-kicad-cli-refusing");
    let body = format!(
        r#"#!/usr/bin/env python3
import sys, re, json
args = sys.argv[1:]
out = args[args.index('--output') + 1]
text = open(args[-1]).read()
A, B = {a:?}, {b:?}
close = lambda p, q: abs(p[0] - q[0]) < 1e-3 and abs(p[1] - q[1]) < 1e-3
violations = []
for m in re.finditer(r'\(segment\s*\(start ([-\d.]+) ([-\d.]+)\)\s*\(end ([-\d.]+) ([-\d.]+)\)(.*?)\(uuid "([^"]+)"\)', text, re.S):
    s, e = (float(m.group(1)), float(m.group(2))), (float(m.group(3)), float(m.group(4)))
    if (close(s, A) and close(e, B)) or (close(s, B) and close(e, A)):
        violations.append({{"severity": "error", "type": "clearance", "description": "Clearance violation (stand-in)", "items": [{{"description": "Track on F.Cu", "pos": {{"x": s[0], "y": s[1]}}, "uuid": m.group(6)}}]}})
json.dump({{"violations": violations, "unconnected_items": [], "schematic_parity": []}}, open(out, 'w'))
"#
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// Final check N5 (MUT_L1B): the per-net check runs again after the DRC
/// rounds. On the module board, /PWR_LED's direct edit improves the net, but
/// DRC (a stand-in refusing that one segment) sends it to its octilinear
/// alternative, which does not: the check after the trial drops it, and the
/// set is trialled again. Nothing is planned for writing on /PWR_LED.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_alternative_that_does_not_improve_its_net_is_dropped_after_the_drc_trial() {
    let dir = tempfile::tempdir().unwrap();
    let (board, _) = module_board(dir.path());
    let cli = kicad_cli_refusing_segment(dir.path(), (117.6, 122.2125), (118.9739, 123.2635));
    let handler = handler_with(cli.to_str().unwrap(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let (err, dry) = call(&handler, "tidy_routes", json!({"board": board, "nets": ["/PWR_LED"]})).await;
    assert!(!err, "{dry}");
    assert_eq!(dry["edits_planned"], 1, "{dry}");
    assert!(dry["edits"].as_array().unwrap().is_empty(), "the alternative is not kept: {dry}");
    assert!(dry["rejected"][0]["why"].as_str().unwrap().contains("whole-board defect score would not fall"), "{dry}");
    assert_eq!(dry["retrial_after_net_check"], true, "{dry}");
}

/// Net N from Q1 and from Q2 into P, each with a jog, each ending inside P
/// off its centre; a wider in-pad link joins the two ends inside P. Both
/// tidied chains move their end to P's centre and take the in-pad link with
/// them: two edits share one KIID.
pub(crate) fn shared_tail_board() -> String {
    let pad = |r: &str, x: f64, size: f64, u: u32| format!("(footprint \"T:P\" (layer \"F.Cu\") (uuid \"6666{u:04}-0000-4000-8000-000000000000\") (at {x} 10) (property \"Reference\" \"{r}\" (at 0 -1.5 0) (layer \"F.Fab\") (uuid \"6666{u:04}-0000-4000-8000-000000000001\") (effects (font (size 0.5 0.5) (thickness 0.1)))) (pad \"1\" smd rect (at 0 0) (size {size} {size}) (layers \"F.Cu\" \"F.Mask\") (net \"N\") (uuid \"6666{u:04}-0000-4000-8000-000000000002\")))\n");
    let seg = |a: (f64, f64), b: (f64, f64), w: f64, u: u32| format!("(segment (start {} {}) (end {} {}) (width {w}) (layer \"F.Cu\") (net \"N\") (uuid \"6666{u:04}-0000-4000-8000-0000000000aa\"))\n", a.0, a.1, b.0, b.1);
    let copper = [
        seg((4.0, 10.0), (6.0, 10.0), 0.2, 11), seg((6.0, 10.0), (6.0, 10.3), 0.2, 12), seg((6.0, 10.3), (9.75, 10.3), 0.2, 13),
        seg((16.0, 10.0), (14.0, 10.0), 0.2, 21), seg((14.0, 10.0), (14.0, 9.7), 0.2, 22), seg((14.0, 9.7), (10.25, 9.7), 0.2, 23),
        seg((9.75, 10.3), (10.25, 9.7), 0.3, 31),
    ]
    .concat();
    format!(
        "(kicad_pcb\n(version 20260206)\n(generator \"pcbnew\")\n(generator_version \"10.0\")\n(general (thickness 1.6) (legacy_teardrops no))\n(paper \"A4\")\n(layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user) (1 \"F.Mask\" user) (3 \"B.Mask\" user) (13 \"F.Fab\" user))\n(setup (pad_to_mask_clearance 0))\n(gr_rect (start 0 0) (end 20 20) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\") (uuid \"66660000-0000-4000-8000-0000000000ee\"))\n{}{}{}{copper})\n",
        pad("Q1", 4.0, 0.8, 1),
        pad("P", 10.0, 1.2, 2),
        pad("Q2", 16.0, 0.8, 3)
    )
}

/// Final check N5 (MUT_L2): live, two accepted edits that share an in-pad
/// tail delete it once (KiCad, and Konnect's client, refuse a delete naming
/// one KIID twice). Through tools/call against a mock KiCad holding the board.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_live_tidy_whose_edits_share_a_tail_deletes_it_once() {
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    use std::sync::{Arc, Mutex};
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let text = shared_tail_board();
    std::fs::write(&board, &text).unwrap();
    let tail = "66660031-0000-4000-8000-0000000000aa".to_string();
    // The plan: two edits, both removing the tail.
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let plan = crate::tools::route_quality::tidy_plan_with(&tree, None, &Default::default(), &Default::default()).0;
    assert_eq!(plan.iter().filter(|e| e.remove.contains(&tail)).count(), 2, "{plan:?}");
    let deleted: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = deleted.clone();
    let live = text.clone();
    let server = crate::tools::pcb_board::board_mock::spawn_kicad_holding_board(&board, move |command| {
        use konnect_ipc::builders::pack_any as pack;
        let name = command.type_url.rsplit('.').next().unwrap();
        match name {
            "SaveDocumentToString" => Some(pack(&kiapi::common::commands::SavedDocumentResponse { contents: live.clone(), document: None }, "kiapi.common.commands.SavedDocumentResponse")),
            "GetNets" => Some(pack(&kiapi::board::commands::NetsResponse { nets: vec![konnect_ipc::builders::net("N", 1)] }, "kiapi.board.commands.NetsResponse")),
            "BeginCommit" => Some(pack(&kiapi::common::commands::BeginCommitResponse { id: Some(kiapi::common::types::Kiid { value: "commit-1".into() }) }, "kiapi.common.commands.BeginCommitResponse")),
            "EndCommit" => Some(pack(&kiapi::common::commands::EndCommitResponse {}, "kiapi.common.commands.EndCommitResponse")),
            "DeleteItems" => {
                let request = kiapi::common::commands::DeleteItems::decode(command.value.as_slice()).unwrap();
                seen.lock().unwrap().extend(request.item_ids.into_iter().map(|k| k.value));
                Some(pack(&kiapi::common::commands::DeleteItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, deleted_items: vec![] }, "kiapi.common.commands.DeleteItemsResponse"))
            }
            "CreateItems" => {
                let request = kiapi::common::commands::CreateItems::decode(command.value.as_slice()).unwrap();
                let created = request.items.into_iter().map(|item| kiapi::common::commands::ItemCreationResult { status: Some(kiapi::common::commands::ItemStatus { code: kiapi::common::commands::ItemStatusCode::IscOk as i32, error_message: String::new() }), item: Some(item) }).collect();
                Some(pack(&kiapi::common::commands::CreateItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, created_items: created }, "kiapi.common.commands.CreateItemsResponse"))
            }
            _ => None,
        }
    });
    let cli = fake_kicad_cli(dir.path(), "");
    let handler = handler_with(cli.to_str().unwrap(), server.address()).await;
    let (err, done) = call(&handler, "tidy_routes", json!({"board": board, "dry_run": false})).await;
    assert!(!err, "{done}");
    assert_eq!(done["basis"], "live", "{done}");
    assert_eq!(done["edits"].as_array().unwrap().len(), 2, "{done}");
    let ids = deleted.lock().unwrap().clone();
    assert_eq!(ids.iter().filter(|k| **k == tail).count(), 1, "{ids:?}");
}

/// Final check N5 (MUT_M1B): the advice names tidy_routes only for nets
/// with a defect class tidy re-lays. A net whose only defect is a layer hop
/// (two vias joined on B.Cu where F.Cu could link them) is reported, not
/// advised, even with no tidy memory at all.
#[test]
fn a_net_with_only_a_layer_hop_is_reported_not_advised() {
    let pad = |r: &str, x: f64, u: u32| format!("(footprint \"T:P\" (layer \"F.Cu\") (uuid \"8888{u:04}-0000-4000-8000-000000000000\") (at {x} 10) (property \"Reference\" \"{r}\" (at 0 -1.5 0)) (pad \"1\" smd rect (at 0 0) (size 0.8 0.8) (layers \"F.Cu\") (net \"X\") (uuid \"8888{u:04}-0000-4000-8000-000000000002\")))");
    let seg = |a: f64, b: f64, layer: &str, u: u32| format!("(segment (start {a} 10) (end {b} 10) (width 0.2) (layer \"{layer}\") (net \"X\") (uuid \"8888{u:04}-0000-4000-8000-0000000000aa\"))");
    let via = |x: f64, u: u32| format!("(via (at {x} 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"X\") (uuid \"8888{u:04}-0000-4000-8000-0000000000bb\"))");
    let board = format!("(kicad_pcb {} {} {} {} {} {} {} {})", pad("A", 0.0, 1), pad("B", 12.0, 2), seg(0.0, 5.0, "F.Cu", 11), via(5.0, 21), seg(5.0, 7.0, "B.Cu", 12), via(7.0, 22), seg(7.0, 12.0, "F.Cu", 13), "");
    let tree = konnect_sexp::parse_sexp(&board).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let advice = crate::tools::design_intent::routing_quality_advice(&tree, &dir.path().join("t.kicad_pcb"), "sha", None);
    assert_eq!(advice["layer_hops"], 1, "{advice}");
    assert_eq!(advice["needs_action"], json!([]), "{advice}");
    assert!(advice["note"].as_str().is_some_and(|n| n.contains("reported only")), "{advice}");
}

/// A net whose only defect is an acute joint at a via (two straight chains
/// meeting there at about 11°): no chain re-lay changes it.
fn acute_at_via_board() -> String {
    let pad = |r: &str, x: f64, y: f64, u: u32| format!("(footprint \"T:P\" (layer \"F.Cu\") (uuid \"9999{u:04}-0000-4000-8000-000000000000\") (at {x} {y}) (property \"Reference\" \"{r}\" (at 0 -1.5 0)) (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"X\") (uuid \"9999{u:04}-0000-4000-8000-000000000002\")))");
    let seg = |a: (f64, f64), b: (f64, f64), u: u32| format!("(segment (start {} {}) (end {} {}) (width 0.2) (layer \"F.Cu\") (net \"X\") (uuid \"9999{u:04}-0000-4000-8000-0000000000aa\"))", a.0, a.1, b.0, b.1);
    format!(
        "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)) {} {} {} {} (via (at 6 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"X\") (uuid \"99990031-0000-4000-8000-0000000000bb\")))",
        pad("A", 0.0, 10.0, 1),
        pad("B", 0.0, 11.2, 2),
        seg((0.0, 10.0), (6.0, 10.0), 11),
        seg((6.0, 10.0), (0.0, 11.2), 12)
    )
}

/// Final check N5 (MUT_M1D): a net with a re-layable defect class that no
/// edit can reach (an acute joint at a via) is named by tidy_routes and
/// remembered, so the advice followed once stops (served).
#[tokio::test]
async fn a_defect_no_edit_can_reach_is_named_and_the_advice_stops() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let text = acute_at_via_board();
    std::fs::write(&board, &text).unwrap();
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let sha = crate::tools::route_log::sha256_hex(&text);
    let advice = crate::tools::design_intent::routing_quality_advice(&tree, &board, &sha, None);
    assert_eq!(advice["needs_action"][0]["args"]["nets"], json!(["X"]), "{advice}");
    let handler = handler_with("kicad-cli", "ipc:///nonexistent/konnect-pass33.sock").await;
    let (err, done) = call(&handler, "tidy_routes", json!({"board": board, "nets": ["X"], "dry_run": false})).await;
    assert!(!err, "{done}");
    assert!(done["edits"].as_array().unwrap().is_empty(), "{done}");
    assert!(done["skipped"].as_array().unwrap().iter().any(|s| s["net"] == "X" && s["why"].as_str().unwrap().contains("no edit for it")), "{done}");
    let advice = crate::tools::design_intent::routing_quality_advice(&tree, &board, &sha, None);
    assert_eq!(advice["needs_action"], json!([]), "the advice stops: {advice}");
}

/// The single-route gate compares unconnected items per net (as the batch
/// does): a route that completes its own net (A: 1 → 0) while cutting
/// another net's pour (G: 0 → 1) leaves the total level but is refused,
/// in a dry run and in a write (the file stays as it was).
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_single_route_that_cuts_another_nets_pour_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("m.kicad_pcb");
    std::fs::write(&board, pour_cut_board()).unwrap();
    let before = std::fs::read_to_string(&board).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass33.sock").await;
    let a = json!({"net": "A", "paths": [{"layer": "F.Cu", "points": [{"ref": "P1", "pad": "1"}, {"ref": "P2", "pad": "1"}]}]});
    for dry_run in [true, false] {
        let (err, r) = call(&handler, "route_path", json!({"board": board, "dry_run": dry_run, "width": 0.2, "routes": [a.clone()]})).await;
        assert!(err, "dry_run {dry_run}: a route that cuts G's pour must be refused: {r}");
        assert_eq!(r["drc_trial"]["unconnected_before"], r["drc_trial"]["unconnected_after"], "the totals are level: {r}");
        assert_eq!(r["drc_trial"]["nets_with_more_unconnected"], json!(["G"]), "{r}");
        assert!(r["message"].as_str().unwrap().contains("G"), "{r}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), before, "nothing written");
    }
    // The harmless route still passes.
    let c = json!({"net": "C", "paths": [{"layer": "F.Cu", "points": [{"ref": "P5", "pad": "1"}, {"ref": "P6", "pad": "1"}]}]});
    let (err, r) = call(&handler, "route_path", json!({"board": board, "dry_run": true, "width": 0.2, "routes": [c]})).await;
    assert!(!err && r["would_commit"] == true, "{r}");
}

/// A stand-in kicad-cli for the gates on KiCad's board: one unconnected item
/// on net A, or, on a board text holding `GATE_MARKER` (what the mock KiCad
/// below serves after a commit), one on net G instead. The totals stay
/// level; per net, G opens.
#[cfg(target_os = "linux")]
fn kicad_cli_opening_g_after_commit(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-kicad-cli-gate");
    std::fs::write(&script, r#"#!/usr/bin/env python3
import sys, json
args = sys.argv[1:]
out = args[args.index('--output') + 1]
net = 'G' if 'GATE_MARKER' in open(args[-1]).read() else 'A'
item = lambda: {"description": "Pad 1 [%s] of P on F.Cu" % net, "pos": {"x": 1.0, "y": 1.0}, "uuid": "u-" + net}
json.dump({"violations": [], "unconnected_items": [{"type": "unconnected_items", "severity": "error", "description": "Missing connection between items", "items": [item(), item()]}], "schematic_parity": []}, open(out, 'w'))
"#).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A mock KiCad holding `board`: after a CreateItems commit it serves the
/// board text with `GATE_MARKER` added; a DeleteItems puts the text back.
#[cfg(target_os = "linux")]
fn kicad_marking_commits(board: &Path, text: String, net_names: Vec<&'static str>) -> crate::test_support::MockIpcServer {
    use konnect_ipc::builders::pack_any as pack;
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    let live = std::sync::Arc::new(std::sync::Mutex::new(text.clone()));
    let marked = text.trim_end().trim_end_matches(')').to_string() + "\n(gr_text \"GATE_MARKER\" (at 1 1) (layer \"F.SilkS\") (uuid \"77770000-0000-4000-8000-0000000000cc\") (effects (font (size 1 1) (thickness 0.15)))))\n";
    crate::tools::pcb_board::board_mock::spawn_kicad_holding_board(board, move |command| {
        let name = command.type_url.rsplit('.').next().unwrap();
        match name {
            "SaveDocumentToString" => Some(pack(&kiapi::common::commands::SavedDocumentResponse { contents: live.lock().unwrap().clone(), document: None }, "kiapi.common.commands.SavedDocumentResponse")),
            "GetNets" => Some(pack(&kiapi::board::commands::NetsResponse { nets: net_names.iter().enumerate().map(|(i, n)| konnect_ipc::builders::net(n, i as i32 + 1)).collect() }, "kiapi.board.commands.NetsResponse")),
            "BeginCommit" => Some(pack(&kiapi::common::commands::BeginCommitResponse { id: Some(kiapi::common::types::Kiid { value: "commit-1".into() }) }, "kiapi.common.commands.BeginCommitResponse")),
            "EndCommit" => Some(pack(&kiapi::common::commands::EndCommitResponse {}, "kiapi.common.commands.EndCommitResponse")),
            "DeleteItems" => {
                *live.lock().unwrap() = text.clone();
                Some(pack(&kiapi::common::commands::DeleteItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, deleted_items: vec![] }, "kiapi.common.commands.DeleteItemsResponse"))
            }
            "CreateItems" => {
                let request = kiapi::common::commands::CreateItems::decode(command.value.as_slice()).unwrap();
                *live.lock().unwrap() = marked.clone();
                let created = request.items.into_iter().enumerate().map(|(k, mut item)| {
                    if let Ok(mut track) = kiapi::board::types::Track::decode(item.value.as_slice()) {
                        track.id = Some(kiapi::common::types::Kiid { value: format!("77770000-0000-4000-8000-0000000001{k:02}") });
                        item = pack(&track, "kiapi.board.types.Track");
                    }
                    kiapi::common::commands::ItemCreationResult { status: Some(kiapi::common::commands::ItemStatus { code: kiapi::common::commands::ItemStatusCode::IscOk as i32, error_message: String::new() }), item: Some(item) }
                }).collect();
                Some(pack(&kiapi::common::commands::CreateItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, created_items: created }, "kiapi.common.commands.CreateItemsResponse"))
            }
            _ => None,
        }
    })
}

/// Per-net gate on KiCad's board, route_path's commit: KiCad's board after
/// the commit closes A and opens G (totals level). The gate refuses, names G
/// and takes the route back out.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn route_paths_live_gate_refuses_a_net_that_opens_while_another_closes() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let text = crate::tools::pass31_tests::two_part_board();
    std::fs::write(&board, &text).unwrap();
    let server = kicad_marking_commits(&board, text, vec!["A", "B", "C"]);
    let cli = kicad_cli_opening_g_after_commit(dir.path());
    let handler = handler_with(cli.to_str().unwrap(), server.address()).await;
    let route = json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}]});
    let (err, r) = call(&handler, "route_path", route).await;
    assert!(err, "the gate must refuse: {r}");
    assert!(r.to_string().contains("more unconnected items on G 0 -> 1"), "{r}");
}

/// Per-net gate on KiCad's board, tidy_routes' live commit: the same.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tidy_routes_live_gate_refuses_a_net_that_opens_while_another_closes() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let text = shared_tail_board();
    std::fs::write(&board, &text).unwrap();
    let server = kicad_marking_commits(&board, text, vec!["N"]);
    let cli = kicad_cli_opening_g_after_commit(dir.path());
    let handler = handler_with(cli.to_str().unwrap(), server.address()).await;
    let (err, r) = call(&handler, "tidy_routes", json!({"board": board, "dry_run": false})).await;
    assert!(err, "the gate must refuse: {r}");
    assert_eq!(r["drc_gate"]["nets_with_more_unconnected"], json!(["G"]), "{r}");
    assert_eq!(r["drc_gate"]["unconnected_before"], r["drc_gate"]["unconnected_after"], "{r}");
}
