//! Review H (Fable final review) round 3 fixes, chunk 1: regression tests.
//!
//! H-M1: a live writer behind `attempt_ipc_write` whose closure fails after
//! KiCad took its change says so (`committed`, or `unknown`), never
//! "not_committed" / "Nothing was done; retry". The first two tests are the
//! reviewer's probe (`H-fable-final-artefacts/probe/`), turned into
//! assertions: both failed at 6b3de53.

use crate::test_support::FaultAfterCommit;
use crate::tools::commit_outcome_tests::FakeBoard;
use crate::tools::pass31_tests::{call, handler_with};
use konnect_ipc::builders::pack_any;
use konnect_ipc::gen::kiapi;
use prost::Message;
use serde_json::{json, Value};

const NOT_READY: kiapi::common::ApiStatusCode = kiapi::common::ApiStatusCode::AsNotReady;

fn zones(fake: &FakeBoard) -> usize {
    fake.items.lock().unwrap().iter().filter(|i| i.type_url.ends_with(".Zone")).count()
}

/// A committed change and a failed later step, as every generic writer must say it.
fn assert_committed_after(body: &Value, failed_step: &str) {
    assert_eq!(body["error"]["kind"], "failed_after_commit", "{body}");
    assert_eq!(body["commit_outcome"], "committed", "{body}");
    assert_eq!(body["committed"], json!(true), "{body}");
    assert_eq!(body["failed_step"], failed_step, "{body}");
    assert_eq!(body["error"]["retry_safe"], json!(false), "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(!message.contains("Nothing was done") && !message.contains("not modified"), "{message}");
    assert!(message.contains("Do not repeat this call"), "{message}");
}

fn board_file(dir: &std::path::Path) -> (std::path::PathBuf, String) {
    let board = dir.join("t.kicad_pcb");
    let text = crate::tools::pass31_tests::two_part_board();
    std::fs::write(&board, &text).unwrap();
    (board, text)
}

/// add_zone: CreateItems (KiCad commits it), then RefillZones answers
/// AS_NOT_READY once. At 6b3de53 the reply said "Nothing was done; retry"
/// and the advised retry left two zones.
#[tokio::test]
async fn add_zone_whose_refill_fails_says_committed_not_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let fake = FakeBoard::new(&text, &["GND"], vec![]);
    let kicad = FaultAfterCommit::wrap_first(fake.serve(&board), &["RefillZones"], NOT_READY, 1);
    let h = handler_with("", kicad.address()).await;
    let args = json!({"board": board, "net_name": "GND", "layer": "F.Cu", "points": [{"x": 0, "y": 0}, {"x": 10, "y": 0}, {"x": 10, "y": 10}]});
    let (err, body) = call(&h, "add_zone", args).await;
    assert!(err, "{body}");
    assert_eq!(zones(&fake), 1, "KiCad holds the zone");
    assert_committed_after(&body, "RefillZones");
    assert_eq!(body["acknowledged_command"], "CreateItems", "{body}");
    assert_eq!(body["error"]["operation"], "zone", "{body}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "the saved file is untouched");
}

/// set_component_placements: the commit goes through, the read-back
/// GetItems answers AS_NOT_READY.
#[tokio::test]
async fn set_component_placements_whose_read_back_fails_says_committed() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let mut fp = kiapi::board::types::FootprintInstance::default();
    fp.id = Some(kiapi::common::types::Kiid { value: "fp-1".into() });
    fp.position = Some(konnect_ipc::builders::vec2(10.0, 10.0));
    let mut field = kiapi::board::types::Field::default();
    let mut board_text = kiapi::board::types::BoardText::default();
    board_text.text = Some(kiapi::common::types::Text { text: "R1".into(), ..Default::default() });
    field.text = Some(board_text);
    fp.reference_field = Some(field);
    let fake = FakeBoard::new(&text, &["A"], vec![pack_any(&fp, "kiapi.board.types.FootprintInstance")]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["GetItems"], NOT_READY);
    let h = handler_with("", kicad.address()).await;
    let (err, body) = call(&h, "set_component_placements", json!({"board": board, "placements": [{"reference": "R1", "x": 20.0, "y": 21.0, "rotation": 0.0}]})).await;
    assert!(err, "{body}");
    assert!(kicad.committed(), "the mock saw the commit");
    let held = kiapi::board::types::FootprintInstance::decode(fake.items.lock().unwrap()[0].value.as_slice()).unwrap().position.unwrap();
    assert_eq!(held.x_nm, 20_000_000, "the part is at its new place");
    assert_committed_after(&body, "GetItems");
}

mod helper {
    use super::*;
    use crate::tools::pcb_board::board_mock::ctx_talking_to;
    use crate::tools::pcb_board::{attempt_ipc_write, BoardWrite};

    fn body_of(write: BoardWrite<()>) -> Value {
        match write {
            BoardWrite::Refused(result) => crate::tools::commit_outcome::body_of(&result),
            BoardWrite::Ipc(_) => panic!("the closure failed; expected a refusal"),
            BoardWrite::File(_) => panic!("a live board must never fall back to the file"),
        }
    }

    fn footprint() -> prost_types::Any {
        let fp = kiapi::board::types::FootprintInstance { id: Some(kiapi::common::types::Kiid { value: "fp-1".into() }), ..Default::default() };
        pack_any(&fp, "kiapi.board.types.FootprintInstance")
    }

    /// The legacy footprint repair's shape (`pcb_components.rs`): one commit
    /// of UpdateItems, then a read-back that finds a mismatch and bails.
    #[tokio::test]
    async fn a_commit_then_a_failed_check_is_committed() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![footprint()]);
        let server = fake.serve(&board);
        let ctx = ctx_talking_to(server.address().to_string());
        let target = board.clone();
        let write = attempt_ipc_write(&ctx, &board, "legacy footprint repair", move |client| {
            let document = client.find_open_board(&target)?;
            client.run_commit("Repair legacy-corrupted footprint graphics", |c| c.update_items_in(document.clone(), vec![footprint()]))?;
            anyhow::bail!("KiCad accepted the repair for R1 but read-back found 1 phantom pads")
        })
        .await
        .unwrap();
        let body = body_of(write);
        assert_committed_after(&body, "after_commit");
        assert_eq!(fake.commits.lock().unwrap().len(), 1);
        assert!(body["message"].as_str().unwrap().contains("phantom pads"), "{body}");
    }

    /// Review H-M1 (mutation M1-h): KiCad takes a change, then stops
    /// answering, on a board this session saw live. The refusal is the
    /// #240 one (no file fallback), with the outcome unknown, never
    /// "nothing was changed".
    #[tokio::test]
    async fn a_board_lost_after_a_change_is_unknown_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![]);
        let server = fake.serve(&board);
        let ctx = ctx_talking_to(server.address().to_string());
        let target = board.clone();
        let write = attempt_ipc_write(&ctx, &board, "test write", move |client| {
            let document = client.find_open_board(&target)?;
            client.create_items_in(document, vec![footprint()])?;
            drop(server);
            client.get_open_documents()?;
            Ok(())
        })
        .await
        .unwrap();
        let body = body_of(write);
        assert_eq!(body["commit_outcome"], "unknown", "{body}");
        assert_eq!(body["committed"], Value::Null, "{body}");
        assert_eq!(fake.items.lock().unwrap().len(), 1, "KiCad took the item");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "never the file");
    }

    /// Review R3-L5 (Fable mutants X2, X3): KiCad takes a change, then the
    /// call ends in a board-target failure that is not a loss (the catch-all
    /// arm). The reply is the change's (outcome unknown: the board went out
    /// of reach), never a file edit nor a refusal that hides the change.
    #[tokio::test]
    async fn a_target_failure_after_a_change_is_the_changes_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![]);
        let server = fake.serve(&board);
        let ctx = ctx_talking_to(server.address().to_string());
        let target = board.clone();
        let write = attempt_ipc_write(&ctx, &board, "test write", move |client| {
            let document = client.find_open_board(&target)?;
            client.create_items_in(document, vec![footprint()])?;
            Err(anyhow::Error::new(konnect_ipc::client::BoardTargetError::AmbiguousDocument {
                requested: target.display().to_string(),
                candidates: vec!["a".into(), "b".into()],
            }))
        })
        .await
        .unwrap();
        let body = body_of(write);
        assert_eq!(body["commit_outcome"], "unknown", "{body}");
        assert_eq!(body["error"]["operation"], "test write", "{body}");
        assert!(body["message"].as_str().unwrap().contains("KiCad acknowledged CreateItems, then stopped serving this board"), "{body}");
        assert_eq!(fake.items.lock().unwrap().len(), 1, "KiCad took the item");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "never the file");
    }

    /// Review R3-L4: a read that failed (and was tolerated) before the
    /// change is not the failed step of a failure after it.
    #[tokio::test]
    async fn the_failed_step_is_the_one_after_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![]);
        let server = FaultAfterCommit::wrap_from_start(fake.serve(&board), &["GetNets"], kiapi::common::ApiStatusCode::AsBadRequest);
        let ctx = ctx_talking_to(server.address().to_string());
        let target = board.clone();
        let write = attempt_ipc_write(&ctx, &board, "test write", move |client| {
            let document = client.find_open_board(&target)?;
            let _tolerated = client.get_nets_in(document.clone());
            client.create_items_in(document, vec![footprint()])?;
            anyhow::bail!("the tool's own check after the change failed")
        })
        .await
        .unwrap();
        let body = body_of(write);
        assert_committed_after(&body, "after_commit");
    }

    /// Review R3-L3: a change staged in a commit the closure never ended:
    /// Konnect drops the commit (the staged change is discarded, the next
    /// commit is not blocked) and says so: not committed.
    #[tokio::test]
    async fn a_commit_left_open_is_dropped_and_the_reply_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![]);
        let server = fake.serve(&board);
        let ctx = ctx_talking_to(server.address().to_string());
        let target = board.clone();
        let write = attempt_ipc_write(&ctx, &board, "test write", move |client| {
            let document = client.find_open_board(&target)?;
            client.begin_commit()?;
            client.create_items_in(document, vec![footprint()])?;
            anyhow::bail!("a step inside the commit failed")
        })
        .await
        .unwrap();
        let body = body_of(write);
        assert_eq!(body["commit_outcome"], "not_committed", "{body}");
        assert!(body["dropped_open_commit"].is_string(), "{body}");
        assert!(body["message"].as_str().unwrap().contains("Konnect dropped it"), "{body}");
        assert_eq!(fake.commits.lock().unwrap().len(), 0, "nothing published");
    }

    /// A change staged in a commit the closure never ended, and the drop
    /// fails too: unknown, and the reply says what that means (R3-L3).
    #[tokio::test]
    async fn a_change_in_an_open_commit_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![]);
        let server = FaultAfterCommit::wrap_from_start(fake.serve(&board), &["EndCommit"], kiapi::common::ApiStatusCode::AsBadRequest);
        let ctx = ctx_talking_to(server.address().to_string());
        let target = board.clone();
        let write = attempt_ipc_write(&ctx, &board, "test write", move |client| {
            let document = client.find_open_board(&target)?;
            client.begin_commit()?;
            client.create_items_in(document, vec![footprint()])?;
            anyhow::bail!("a step inside the commit failed")
        })
        .await
        .unwrap();
        let body = body_of(write);
        assert_eq!(body["commit_outcome"], "unknown", "{body}");
        assert_eq!(body["committed"], Value::Null, "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(!message.contains("Nothing was done"), "{body}");
        assert!(message.contains("not on the board until that commit ends") && message.contains("refuses further commits"), "{body}");
        assert!(body.get("dropped_open_commit").is_none(), "{body}");
    }

    /// A failure before any change keeps the `not_committed` refusal, and a
    /// dropped commit counts as no change.
    #[tokio::test]
    async fn a_failure_before_any_change_or_after_a_drop_is_not_committed() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![]);
        let server = fake.serve(&board);
        let ctx = ctx_talking_to(server.address().to_string());
        let target = board.clone();
        let write = attempt_ipc_write(&ctx, &board, "test write", move |client| {
            let document = client.find_open_board(&target)?;
            let _: anyhow::Result<()> = client.run_commit("x", |c| {
                c.create_items_in(document.clone(), vec![footprint()])?;
                anyhow::bail!("refused inside the batch")
            });
            anyhow::bail!("the batch was dropped")
        })
        .await
        .unwrap();
        let body = body_of(write);
        assert_eq!(body["commit_outcome"], "not_committed", "{body}");
        assert_eq!(body["committed"], json!(false), "{body}");
        assert!(fake.items.lock().unwrap().is_empty(), "the dropped batch left nothing");
    }

    /// KiCad created part of a CreateItems request outside a commit: the
    /// created part is on the board (committed); a request KiCad created
    /// nothing of changed nothing (not_committed).
    #[tokio::test]
    async fn a_partly_created_request_is_committed_and_an_empty_one_is_not() {
        for (sent, committed) in [(2usize, true), (1, false)] {
            let dir = tempfile::tempdir().unwrap();
            let (board, text) = board_file(dir.path());
            let mut fake = FakeBoard::new(&text, &["A"], vec![]);
            fake.short = 1;
            let server = fake.serve(&board);
            let ctx = ctx_talking_to(server.address().to_string());
            let target = board.clone();
            let write = attempt_ipc_write(&ctx, &board, "board text", move |client| {
                let document = client.find_open_board(&target)?;
                client.create_items_in(document, (0..sent).map(|_| footprint()).collect())
            })
            .await
            .unwrap();
            let body = body_of(write);
            assert_eq!(body["committed"], json!(committed), "{sent} sent: {body}");
            assert_eq!(fake.items.lock().unwrap().len(), sent - 1);
        }
    }
}
