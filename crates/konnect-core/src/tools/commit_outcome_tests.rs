//! Review F-COMMIT1 / A-1 / C-M1, Pass 37 L-R1, round 2a L1: each live
//! writer, through the served tool (schema, dispatch and the not-ready
//! normaliser), with a mock KiCad whose step after the commit fails. The
//! reply must say the change was committed and name the failed step; it is
//! never "refused", never "editor_not_ready / Nothing was done", and the
//! saved file is never written.

use crate::test_support::{FaultAfterCommit, MockIpcServer};
use crate::tools::pass31_tests::{call, handler_with};
use konnect_ipc::builders::pack_any;
use konnect_ipc::gen::kiapi;
use prost::Message;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

const NOT_READY: kiapi::common::ApiStatusCode = kiapi::common::ApiStatusCode::AsNotReady;

/// The type of a board item, as `GetItems` filters it.
fn item_type(item: &prost_types::Any) -> kiapi::common::types::KiCadObjectType {
    use kiapi::common::types::KiCadObjectType as T;
    let url = item.type_url.as_str();
    if url.ends_with(".Track") {
        T::KotPcbTrace
    } else if url.ends_with(".Arc") {
        T::KotPcbArc
    } else if url.ends_with(".Via") {
        T::KotPcbVia
    } else if url.ends_with(".FootprintInstance") {
        T::KotPcbFootprint
    } else if url.ends_with(".Zone") {
        T::KotPcbZone
    } else {
        T::KotUnknown
    }
}

/// `item` with KiCad's KIID `id`.
fn with_id(item: &prost_types::Any, id: &str) -> prost_types::Any {
    let kiid = Some(kiapi::common::types::Kiid { value: id.to_string() });
    macro_rules! set {
        ($ty:ty, $url:literal) => {{
            let mut v = <$ty>::decode(item.value.as_slice()).unwrap();
            v.id = kiid;
            pack_any(&v, $url)
        }};
    }
    match item_type(item) {
        kiapi::common::types::KiCadObjectType::KotPcbTrace => set!(kiapi::board::types::Track, "kiapi.board.types.Track"),
        kiapi::common::types::KiCadObjectType::KotPcbArc => set!(kiapi::board::types::Arc, "kiapi.board.types.Arc"),
        kiapi::common::types::KiCadObjectType::KotPcbVia => set!(kiapi::board::types::Via, "kiapi.board.types.Via"),
        kiapi::common::types::KiCadObjectType::KotPcbFootprint => set!(kiapi::board::types::FootprintInstance, "kiapi.board.types.FootprintInstance"),
        kiapi::common::types::KiCadObjectType::KotPcbZone => set!(kiapi::board::types::Zone, "kiapi.board.types.Zone"),
        _ => item.clone(),
    }
}

fn id_of(item: &prost_types::Any) -> String {
    let take = |id: Option<kiapi::common::types::Kiid>| id.map(|i| i.value).unwrap_or_default();
    match item_type(item) {
        kiapi::common::types::KiCadObjectType::KotPcbTrace => take(kiapi::board::types::Track::decode(item.value.as_slice()).unwrap().id),
        kiapi::common::types::KiCadObjectType::KotPcbArc => take(kiapi::board::types::Arc::decode(item.value.as_slice()).unwrap().id),
        kiapi::common::types::KiCadObjectType::KotPcbVia => take(kiapi::board::types::Via::decode(item.value.as_slice()).unwrap().id),
        kiapi::common::types::KiCadObjectType::KotPcbFootprint => take(kiapi::board::types::FootprintInstance::decode(item.value.as_slice()).unwrap().id),
        kiapi::common::types::KiCadObjectType::KotPcbZone => take(kiapi::board::types::Zone::decode(item.value.as_slice()).unwrap().id),
        _ => String::new(),
    }
}

/// An in-memory KiCad board behind the IPC protocol: the saved text, the
/// nets, and the items (tracks, arcs, vias, footprints, zones) that
/// `CreateItems`, `DeleteItems` and `UpdateItems` change. A `CreateItems`
/// creates all but the last `short` items it is sent (a count mismatch).
#[derive(Clone)]
pub(crate) struct FakeBoard {
    pub text: Arc<Mutex<String>>,
    pub nets: Vec<String>,
    pub items: Arc<Mutex<Vec<prost_types::Any>>>,
    pub short: usize,
    pub commits: Arc<Mutex<Vec<String>>>,
    /// `SaveDocumentToString` serves the text with a `segment` per track
    /// item (by its KIID), so KiCad's board text follows its items.
    pub render_items: bool,
}

impl FakeBoard {
    pub(crate) fn new(text: &str, nets: &[&str], items: Vec<prost_types::Any>) -> Self {
        Self {
            text: Arc::new(Mutex::new(text.to_string())),
            nets: nets.iter().map(|n| n.to_string()).collect(),
            items: Arc::new(Mutex::new(items)),
            short: 0,
            commits: Arc::default(),
            render_items: false,
        }
    }

    fn render(&self) -> String {
        let text = self.text.lock().unwrap().clone();
        let items = self.items.lock().unwrap();
        let tracks: Vec<String> = items
            .iter()
            .filter(|i| self.render_items && item_type(i) == kiapi::common::types::KiCadObjectType::KotPcbTrace)
            .map(|i| {
                let t = kiapi::board::types::Track::decode(i.value.as_slice()).unwrap();
                let (a, b) = (t.start.unwrap(), t.end.unwrap());
                let mm = |v: i64| v as f64 / 1e6;
                format!("\t(segment (start {} {}) (end {} {}) (width 0.2) (layer \"F.Cu\") (net \"{}\") (uuid \"{}\"))\n", mm(a.x_nm), mm(a.y_nm), mm(b.x_nm), mm(b.y_nm), t.net.map(|n| n.name).unwrap_or_default(), id_of(i))
            })
            .collect();
        if tracks.is_empty() {
            return text;
        }
        format!("{}\n{})\n", text.trim_end().trim_end_matches(')'), tracks.concat())
    }

    pub(crate) fn serve(&self, board: &Path) -> MockIpcServer {
        let me = self.clone();
        let next = Arc::new(Mutex::new(0u32));
        let open: Arc<Mutex<Option<Vec<prost_types::Any>>>> = Arc::default();
        crate::tools::pcb_board::board_mock::spawn_kicad_holding_board(board, move |command| {
            let name = command.type_url.rsplit('.').next().unwrap();
            match name {
                "SaveDocumentToString" => Some(pack_any(&kiapi::common::commands::SavedDocumentResponse { contents: me.render(), document: None }, "kiapi.common.commands.SavedDocumentResponse")),
                "GetNets" => Some(pack_any(&kiapi::board::commands::NetsResponse { nets: me.nets.iter().enumerate().map(|(i, n)| konnect_ipc::builders::net(n, i as i32 + 1)).collect() }, "kiapi.board.commands.NetsResponse")),
                "GetItems" => {
                    let request = kiapi::common::commands::GetItems::decode(command.value.as_slice()).unwrap();
                    let items = me.items.lock().unwrap().iter().filter(|i| request.types.contains(&(item_type(i) as i32))).cloned().collect();
                    Some(pack_any(&kiapi::common::commands::GetItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, items }, "kiapi.common.commands.GetItemsResponse"))
                }
                "BeginCommit" => {
                    *open.lock().unwrap() = Some(me.items.lock().unwrap().clone());
                    Some(pack_any(&kiapi::common::commands::BeginCommitResponse { id: Some(kiapi::common::types::Kiid { value: "commit-1".into() }) }, "kiapi.common.commands.BeginCommitResponse"))
                }
                "EndCommit" => {
                    let request = kiapi::common::commands::EndCommit::decode(command.value.as_slice()).unwrap();
                    let snapshot = open.lock().unwrap().take();
                    if request.action == kiapi::common::commands::CommitAction::CmaCommit as i32 {
                        me.commits.lock().unwrap().push(request.message.clone());
                    } else if let Some(items) = snapshot {
                        // A dropped commit leaves the board as it was.
                        *me.items.lock().unwrap() = items;
                    }
                    Some(pack_any(&kiapi::common::commands::EndCommitResponse {}, "kiapi.common.commands.EndCommitResponse"))
                }
                "CreateItems" => {
                    let request = kiapi::common::commands::CreateItems::decode(command.value.as_slice()).unwrap();
                    let keep = request.items.len().saturating_sub(me.short);
                    let mut created = Vec::new();
                    for item in request.items.into_iter().take(keep) {
                        let mut n = next.lock().unwrap();
                        *n += 1;
                        let item = with_id(&item, &format!("77770000-0000-4000-8000-{:012}", *n));
                        me.items.lock().unwrap().push(item.clone());
                        created.push(kiapi::common::commands::ItemCreationResult { status: Some(kiapi::common::commands::ItemStatus { code: kiapi::common::commands::ItemStatusCode::IscOk as i32, error_message: String::new() }), item: Some(item) });
                    }
                    Some(pack_any(&kiapi::common::commands::CreateItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, created_items: created }, "kiapi.common.commands.CreateItemsResponse"))
                }
                "DeleteItems" => {
                    let request = kiapi::common::commands::DeleteItems::decode(command.value.as_slice()).unwrap();
                    let ids: Vec<String> = request.item_ids.iter().map(|k| k.value.clone()).collect();
                    me.items.lock().unwrap().retain(|i| !ids.contains(&id_of(i)));
                    Some(pack_any(&kiapi::common::commands::DeleteItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, deleted_items: vec![] }, "kiapi.common.commands.DeleteItemsResponse"))
                }
                "UpdateItems" => {
                    let request = kiapi::common::commands::UpdateItems::decode(command.value.as_slice()).unwrap();
                    let mut items = me.items.lock().unwrap();
                    let mut updated = Vec::new();
                    for u in request.items {
                        let id = id_of(&u);
                        if let Some(slot) = items.iter_mut().find(|i| id_of(i) == id) {
                            *slot = u.clone();
                        }
                        updated.push(kiapi::common::commands::ItemUpdateResult { status: Some(kiapi::common::commands::ItemStatus { code: kiapi::common::commands::ItemStatusCode::IscOk as i32, error_message: String::new() }), item: Some(u) });
                    }
                    Some(pack_any(&kiapi::common::commands::UpdateItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, updated_items: updated }, "kiapi.common.commands.UpdateItemsResponse"))
                }
                _ => None,
            }
        })
    }
}

fn track(net: &str, code: i32, id: &str, a: (f64, f64), b: (f64, f64)) -> prost_types::Any {
    let mut t = konnect_ipc::builders::build_track(net, code, "F.Cu", 0.2, a.0, a.1, b.0, b.1);
    t.id = Some(kiapi::common::types::Kiid { value: id.into() });
    pack_any(&t, "kiapi.board.types.Track")
}

fn via(net: &str, code: i32, id: &str, x: f64, y: f64) -> prost_types::Any {
    let mut v = konnect_ipc::builders::build_via(net, code, x, y, 0.3, 0.6);
    v.id = Some(kiapi::common::types::Kiid { value: id.into() });
    pack_any(&v, "kiapi.board.types.Via")
}

/// What every after-commit reply must say, whatever the tool.
pub(crate) fn assert_committed_then_failed(tool: &str, is_error: bool, body: &Value, step: &str) {
    assert!(is_error, "{tool}: {body}");
    assert_eq!(body["error"]["kind"], "failed_after_commit", "{tool}: not typed (normalised or refused): {body}");
    assert_eq!(body["committed"], json!(true), "{tool}: {body}");
    assert_eq!(body["commit_outcome"], "committed", "{tool}: {body}");
    assert_eq!(body["failed_step"], step, "{tool}: {body}");
    assert_eq!(body["error"]["retry_safe"], json!(false), "{tool}: {body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(message.starts_with(&format!("{tool} committed its change")), "{tool}: {message}");
    assert!(!message.contains("Nothing was done") && !message.contains(" refused"), "{tool}: {message}");
}

fn board_file(dir: &Path) -> (std::path::PathBuf, String) {
    let board = dir.join("t.kicad_pcb");
    let text = crate::tools::pass31_tests::two_part_board();
    std::fs::write(&board, &text).unwrap();
    (board, text)
}

#[tokio::test]
async fn lock_routing_says_committed_when_the_read_back_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let fake = FakeBoard::new(&text, &["A"], vec![track("A", 1, "t-1", (9.2, 10.0), (19.2, 10.0))]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["GetItems"], NOT_READY);
    let h = handler_with("", kicad.address()).await;
    let (err, body) = call(&h, "lock_routing", json!({"board": board, "locked": true})).await;
    assert!(kicad.committed(), "the mock saw the commit");
    assert_committed_then_failed("lock_routing", err, &body, "read_back");
    assert_eq!(body["undo"], "one KiCad undo step ('Lock routing')");
}

#[tokio::test]
async fn delete_vias_says_committed_when_the_read_back_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let fake = FakeBoard::new(&text, &["A"], vec![via("A", 1, "v-1", 15.0, 12.0)]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["GetItems"], NOT_READY);
    let h = handler_with("", kicad.address()).await;
    let (err, body) = call(&h, "delete_vias", json!({"board": board, "uuids": ["v-1"], "dry_run": false})).await;
    assert_committed_then_failed("delete_vias", err, &body, "read_back");
    assert!(fake.items.lock().unwrap().is_empty(), "the via is gone from the board");
}

#[tokio::test]
async fn add_keepout_area_says_committed_when_the_refill_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let fake = FakeBoard::new(&text, &["A"], vec![]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["RefillZones"], NOT_READY);
    let h = handler_with("", kicad.address()).await;
    let points = json!([{"x": 1.0, "y": 1.0}, {"x": 5.0, "y": 1.0}, {"x": 5.0, "y": 5.0}]);
    let (err, body) = call(&h, "add_keepout_area", json!({"board": board, "name": "KO", "points": points})).await;
    assert_committed_then_failed("add_keepout_area", err, &body, "refill");
    assert_eq!(fake.items.lock().unwrap().len(), 1, "one keep-out is on the board, not two");
}

/// Chained across tools: a rip-up whose read-back fails is still a rip-up
/// in the route log, so check_routability (which reads the log) sees it,
/// and the reply says committed.
#[tokio::test]
async fn rip_up_nets_says_committed_and_logs_the_rip_up_when_the_read_back_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let fake = FakeBoard::new(&text, &["A", "B"], vec![track("A", 1, "t-a", (9.2, 10.0), (19.2, 10.0)), track("B", 2, "t-b", (10.8, 10.0), (10.8, 14.0))]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["GetItems"], NOT_READY);
    let h = handler_with("", kicad.address()).await;
    let (err, body) = call(&h, "rip_up_nets", json!({"board": board, "nets": ["A"], "dry_run": false})).await;
    assert_committed_then_failed("rip_up_nets", err, &body, "read_back");
    assert_eq!(body["nets_ripped"], json!(["A"]), "{body}");
    assert!(body["route_log_note"].as_str().unwrap().contains("in the route log"), "{body}");
    let items = fake.items.lock().unwrap().clone();
    assert_eq!(items.len(), 1, "only B's track is left");
    let events = crate::tools::route_log::read(&board);
    let last = events.last().expect("a route log event");
    assert_eq!(last.kind, "rip_up");
    assert_eq!(last.nets, vec!["A".to_string()]);
    assert_eq!(last.undo_last_entry.as_deref(), Some("Rip up nets"));
}

/// KiCad creates fewer items than sent: the client's own count check
/// inside the commit drops it, so nothing is on the board and the reply
/// says not committed (the count check after the commit is a second line).
#[tokio::test]
async fn route_path_without_the_gate_says_not_committed_when_kicad_creates_fewer_items() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let mut fake = FakeBoard::new(&text, &["A", "B", "C"], vec![]);
    fake.short = 1;
    let kicad = fake.serve(&board);
    let h = handler_with("", kicad.address()).await;
    let route = json!({"board": board, "net": "A", "width": 0.2, "drc_gate": false, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}, {"x": 19.2, "y": 12.0}]}]});
    let (err, body) = call(&h, "route_path", route).await;
    assert!(err, "{body}");
    assert_eq!(body["commit_outcome"], "not_committed", "{body}");
    assert!(fake.commits.lock().unwrap().is_empty(), "the commit was dropped");
    assert!(fake.items.lock().unwrap().is_empty(), "nothing is on the board");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "the saved file is never written after a live call");
}

/// fanout_to_plane with the gate: KiCad stops answering right after the
/// fan-out commit. The reply says committed with the step and the failed
/// rollback; never "fanout_to_plane failed" or "KiCad is not reachable".
#[cfg(target_os = "linux")]
#[tokio::test]
async fn fanout_to_plane_with_the_gate_says_committed_when_kicad_stops_answering_after_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let board = crate::tools::pass32_tests::module(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let mut nets: Vec<String> = Vec::new();
    for part in text.split("(net \"").skip(1) {
        let name = part.split('"').next().unwrap().to_string();
        if !nets.contains(&name) {
            nets.push(name);
        }
    }
    let names: Vec<&str> = nets.iter().map(String::as_str).collect();
    let fake = FakeBoard::new(&text, &names, vec![]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["SaveDocumentToString", "BeginCommit"], NOT_READY);
    let cli = clean_kicad_cli(dir.path());
    let h = handler_with(cli.to_str().unwrap(), kicad.address()).await;
    let (err, body) = call(&h, "fanout_to_plane", json!({"board": board, "nets": ["GND"], "dry_run": false, "via_size": 0.6, "via_drill": 0.3})).await;
    assert!(kicad.committed(), "{body}");
    assert_committed_then_failed("fanout_to_plane", err, &body, "read_back");
    assert!(!fake.items.lock().unwrap().is_empty(), "the fan-out is on KiCad's board");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
}

/// A fake kicad-cli whose DRC is always clean (no violations, no
/// unconnected items).
pub(crate) fn clean_kicad_cli(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-kicad-cli-clean");
    std::fs::write(&script, "#!/usr/bin/env python3\nimport sys, json\nargs = sys.argv[1:]\nout = args[args.index('--output') + 1]\njson.dump({\"violations\": [], \"unconnected_items\": [], \"schematic_parity\": []}, open(out, 'w'))\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// C-M1: route_path with the DRC gate, KiCad not ready right after the
/// commit: the read-back fails, the rollback cannot reach KiCad either.
/// The reply says committed (rollback failed), and route_path never falls
/// back to the saved file.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn route_path_with_the_gate_says_committed_when_kicad_stops_answering_after_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let fake = FakeBoard::new(&text, &["A", "B", "C"], vec![]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["SaveDocumentToString", "BeginCommit"], NOT_READY);
    let cli = clean_kicad_cli(dir.path());
    let h = handler_with(cli.to_str().unwrap(), kicad.address()).await;
    let route = json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}]});
    let (err, body) = call(&h, "route_path", route).await;
    assert_committed_then_failed("route_path", err, &body, "read_back");
    assert!(body["rollback"].as_str().unwrap().contains("the compensating deletion failed"), "{body}");
    assert!(body["rollback"].as_str().unwrap().contains("still on the board"), "{body}");
    assert_eq!(fake.items.lock().unwrap().len(), 1, "the route is on KiCad's board once");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "the saved file is never written after a live commit");
}

/// The gate's DRC fails after the commit and the rollback succeeds: the
/// board is as before, and the reply says not committed (a refusal that
/// names the rollback), never committed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn route_path_with_a_proven_rollback_says_not_committed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let mut fake = FakeBoard::new(&text, &["A", "B", "C"], vec![]);
    fake.render_items = true;
    let kicad = fake.serve(&board);
    // Clean for the offline trial (its candidate has no KIID KiCad gave),
    // failing for KiCad's board after the commit (its track carries 7777…).
    let cli = dir.path().join("fake-kicad-cli-after");
    std::fs::write(&cli, "#!/usr/bin/env python3\nimport sys, json\nargs = sys.argv[1:]\nout = args[args.index('--output') + 1]\nif '77770000' in open(args[-1]).read():\n    sys.exit(3)\njson.dump({\"violations\": [], \"unconnected_items\": [], \"schematic_parity\": []}, open(out, 'w'))\n").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = handler_with(cli.to_str().unwrap(), kicad.address()).await;
    let route = json!({"board": board, "net": "A", "width": 0.2, "paths": [{"layer": "F.Cu", "points": [{"x": 9.2, "y": 10.0}, {"x": 9.2, "y": 12.0}]}]});
    let (err, body) = call(&h, "route_path", route).await;
    assert!(err, "{body}");
    assert_eq!(body["commit_outcome"], "not_committed", "{body}");
    assert_eq!(body["committed"], json!(false), "{body}");
    assert!(body["message"].as_str().unwrap().contains("rolled back: the board is exactly as before"), "{body}");
    assert!(fake.items.lock().unwrap().is_empty(), "the rollback deleted the route");
    assert_eq!(fake.commits.lock().unwrap().len(), 2, "the route and its rollback");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
}

/// Unit: the shared rollback types its failures.
mod compensate {
    use super::*;
    use konnect_ipc::CommitOutcome;

    fn run(fake: &FakeBoard, kicad_address: &str, board: &Path, before: &str) -> konnect_ipc::AfterCommit<()> {
        let client = konnect_ipc::KiCadIpcClient::new(kicad_address);
        let document = client.find_open_board(board).unwrap();
        let _ = fake;
        crate::tools::pcb_routing::compensate(&client, &document, "Undo Route path", &["t-1".to_string()], before, "drc_gate", &anyhow::anyhow!("the change adds DRC errors"), " (note)")
    }

    #[test]
    fn a_rollback_kicad_refuses_leaves_the_change_committed() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![track("A", 1, "t-1", (9.2, 10.0), (19.2, 10.0))]);
        let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["BeginCommit"], kiapi::common::ApiStatusCode::AsBadRequest);
        // Make the proxy see a commit first.
        let client = konnect_ipc::KiCadIpcClient::new(kicad.address());
        client.run_commit("x", |_| Ok(())).unwrap();
        let failed = run(&fake, kicad.address(), &board, &text).unwrap_err();
        assert_eq!(failed.outcome, CommitOutcome::Committed);
        assert_eq!(failed.step, "drc_gate");
        assert!(failed.rollback.unwrap().contains("still on the board"));
    }

    #[test]
    fn a_rollback_whose_proof_cannot_be_read_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![track("A", 1, "t-1", (9.2, 10.0), (19.2, 10.0))]);
        let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["SaveDocumentToString"], NOT_READY);
        let failed = run(&fake, kicad.address(), &board, &text).unwrap_err();
        assert_eq!(failed.outcome, CommitOutcome::Unknown);
        assert!(failed.rollback.as_deref().unwrap().contains("could not be read to prove"), "{failed:?}");
        assert!(fake.items.lock().unwrap().is_empty(), "the deletion ran");
    }

    #[test]
    fn a_rollback_that_does_not_restore_the_text_is_unknown_and_one_that_does_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![track("A", 1, "t-1", (9.2, 10.0), (19.2, 10.0))]);
        let kicad = fake.serve(&board);
        let failed = run(&fake, kicad.address(), &board, "something else").unwrap_err();
        assert_eq!(failed.outcome, CommitOutcome::Unknown);
        assert!(failed.rollback.as_deref().unwrap().contains("does not serialise exactly as before"));
        assert!(run(&fake, kicad.address(), &board, &text).is_ok());
    }

    #[test]
    fn a_rollback_that_cannot_reach_kicad_leaves_the_outcome_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (board, text) = board_file(dir.path());
        let fake = FakeBoard::new(&text, &["A"], vec![]);
        let kicad = fake.serve(&board);
        let client = konnect_ipc::KiCadIpcClient::new(kicad.address());
        let document = client.find_open_board(&board).unwrap();
        drop(kicad);
        // The endpoint is gone: every dial fails as unreachable.
        let gone = konnect_ipc::KiCadIpcClient::new("inproc://konnect-nothing-here");
        let failed = crate::tools::pcb_routing::compensate(&gone, &document, "Undo Route path", &["t-1".to_string()], &text, "read_back", &anyhow::anyhow!("x"), "").unwrap_err();
        // Review 2b2 L-2 (was Committed): KiCad gone, the state is unknown.
        assert_eq!(failed.outcome, CommitOutcome::Unknown);
    }
}

/// tidy_routes: KiCad stops answering after the tidy commit: the gate
/// cannot run, the checkpoint restore cannot reach KiCad either; the reply
/// says committed, not rolled back, with the restore as needed action.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tidy_routes_says_committed_when_the_gate_cannot_read_kicads_board() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let text = crate::tools::pass33_tests::shared_tail_board();
    std::fs::write(&board, &text).unwrap();
    let fake = FakeBoard::new(&text, &["N"], vec![]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["SaveDocumentToString", "RevertDocument", "GetOpenDocuments"], NOT_READY);
    let cli = clean_kicad_cli(dir.path());
    let h = handler_with(cli.to_str().unwrap(), kicad.address()).await;
    let (err, body) = call(&h, "tidy_routes", json!({"board": board, "dry_run": false})).await;
    assert!(kicad.committed(), "{body}");
    assert_committed_then_failed("tidy_routes", err, &body, "read_back");
    assert_eq!(body["rolled_back"], json!(false), "{body}");
    assert_eq!(body["needs_action"][0]["tool"], "restore_checkpoint", "{body}");
}

/// Review 2b2 L-5 (kills R-M5): the gate's read fails once after the
/// tidy commit, then KiCad answers again and the checkpoint is restored:
/// the reply says not committed, rolled back, with the restore named.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tidy_routes_says_not_committed_when_the_checkpoint_is_restored() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let text = crate::tools::pass33_tests::shared_tail_board();
    std::fs::write(&board, &text).unwrap();
    let fake = FakeBoard::new(&text, &["N"], vec![]);
    let kicad = FaultAfterCommit::wrap_first(fake.serve(&board), &["SaveDocumentToString"], NOT_READY, 1);
    let cli = clean_kicad_cli(dir.path());
    let h = handler_with(cli.to_str().unwrap(), kicad.address()).await;
    let (err, body) = call(&h, "tidy_routes", json!({"board": board, "dry_run": false})).await;
    assert!(kicad.committed(), "{body}");
    assert!(err, "{body}");
    assert_eq!(body["commit_outcome"], "not_committed", "{body}");
    assert_eq!(body["committed"], json!(false), "{body}");
    assert!(body["rollback"].as_str().unwrap_or_default().contains("was restored"), "{body}");
    // Review 2b2 N-1: the text follows the outcome.
    assert!(body["next_step"].as_str().unwrap_or_default().contains("back as it was"), "{body}");
    assert!(!body["message"].as_str().unwrap_or_default().contains("may or may not be on it"), "{body}");
}

/// Pass 37 L-R1: a replay whose push has no confirmed outcome is unknown,
/// never "nothing was committed".
#[test]
fn an_uncertain_replay_push_is_unknown() {
    // Review 2b2 L-5 (kills R-M3): through replay_route_lock's own reply.
    let reply = |failure: konnect_ipc::IpcFailure| crate::tools::commit_outcome::body_of(&crate::tools::route_lock::push_failure_reply(&failure, Path::new("b.kicad_pcb"), "cp-1"));
    let b = reply(konnect_ipc::IpcFailure::Uncertain("KiCad IPC outcome unknown for EndCommit".into()));
    assert_eq!(b["commit_outcome"], "unknown", "{b}");
    assert_eq!(b["committed"], Value::Null);
    assert!(!b["message"].as_str().unwrap().contains("nothing was committed"), "{b}");
    assert_eq!(b["needs_action"][0]["tool"], "restore_checkpoint", "{b}");
    assert_eq!(b["checkpoint_before"], "cp-1");
    let refused = reply(konnect_ipc::IpcFailure::Rejected("bad request".into()));
    assert_eq!(refused["commit_outcome"], "not_committed", "{refused}");
}

/// fit_3d_model's live step: KiCad applied the model edit, then the board
/// read failed. Typed as after the commit (the handler replies
/// `failed_after_commit`), never as "KiCAD rejected the 3D model update".
#[test]
fn fit_3d_models_live_edit_is_committed_when_the_read_after_it_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let source = konnect_ipc::KiCadIpcClient::build_footprint_item("T:R", "R1", "10k", &[], &[], &konnect_ipc::IpcFieldPlacement::default(), 10.0, 10.0, 0.0, "F.Cu").unwrap();
    let source = with_id(&source, "r1-kiid");
    let fake = FakeBoard::new(&text, &[], vec![source]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["SaveDocumentToString"], NOT_READY);
    let client = konnect_ipc::KiCadIpcClient::new(kicad.address());
    let model = konnect_ipc::IpcFootprint3DModel {
        filename: "${KIPRJMOD}/m.step".into(),
        offset_mm: konnect_ipc::IpcVector3 { x: 0.0, y: 0.0, z: 0.0 },
        rotation_degrees: konnect_ipc::IpcVector3 { x: 0.0, y: 0.0, z: 90.0 },
        scale: konnect_ipc::IpcVector3 { x: 1.0, y: 1.0, z: 1.0 },
        visible: true,
        opacity: 1.0,
    };
    let out = crate::tools::model_fit::live_model_edit(&client, &board, "R1", model, false, 0).expect("not an error before the commit");
    let failed = out.expect_err("the read after the commit failed");
    assert_eq!(failed.step, "read_back");
    assert_eq!(failed.outcome, konnect_ipc::CommitOutcome::Committed);
    assert!(kicad.committed());
    let reply = crate::tools::commit_outcome::after_commit_reply("fit_3d_model", "the 3D model of R1", &failed, json!({}));
    assert_committed_then_failed("fit_3d_model", true, &crate::tools::commit_outcome::body_of(&reply), "read_back");
}

/// Review 2b2 L-2: the rollback cannot reach KiCad at all (it died after
/// the commit). The outcome is unknown and the rollback text says where the
/// items are now is unknown, never "still on the board".
#[test]
fn a_dead_kicad_rollback_says_where_the_items_are_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let client = konnect_ipc::client::KiCadIpcClient::new(&format!("ipc://{}", dir.path().join("dead.sock").display()));
    let document = kiapi::common::types::DocumentSpecifier::default();
    let failure = crate::tools::pcb_routing::compensate(&client, &document, "Undo route", &["t-1".into()], "", "drc_gate", &anyhow::anyhow!("DRC failed"), "")
        .unwrap_err();
    assert_eq!(failure.outcome, konnect_ipc::CommitOutcome::Unknown, "{failure:?}");
    let note = failure.rollback.unwrap();
    assert!(note.contains("could not be reached") && note.contains("where they are now is unknown") && note.contains("only if KiCad saved"), "{note}");
    assert!(!note.contains("the created items are still on the board"), "{note}");
}

/// Review 2b2 L-1: delete_trace's read-back after KiCad accepted the
/// delete fails: failed_after_commit (committed), not a plain error.
#[tokio::test]
async fn delete_trace_says_committed_when_the_read_back_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let fake = FakeBoard::new(&text, &["A"], vec![track("A", 1, "t-1", (9.2, 10.0), (19.2, 10.0))]);
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["GetItems"], NOT_READY);
    let h = handler_with("", kicad.address()).await;
    let (err, body) = call(&h, "delete_trace", json!({"board": board, "uuid": "t-1"})).await;
    assert!(kicad.committed(), "{body}");
    assert_committed_then_failed("delete_trace", err, &body, "read_back");
    assert!(fake.items.lock().unwrap().is_empty(), "the trace is gone from KiCad's board");
}

/// Review 2b2 L-1: delete_zones, set_footprint_text and align_components
/// whose commit KiCad refuses: typed `commit_outcome: not_committed`, not
/// a bare message.
#[tokio::test]
async fn writers_whose_commit_kicad_refuses_say_not_committed() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let zone = "\t(zone (net 1) (net_name \"A\") (layer \"F.Cu\") (uuid \"z-1\") (name \"Z\") (hatch edge 0.5) (connect_pads (clearance 0.2)) (min_thickness 0.2) (fill (thermal_gap 0.5) (thermal_bridge_width 0.5)) (polygon (pts (xy 0 0) (xy 5 0) (xy 5 5) (xy 0 5))))\n";
    let text = format!("{}{zone})\n", text.trim_end().trim_end_matches(')'));
    std::fs::write(&board, &text).unwrap();
    let zone_item = pack_any(&kiapi::board::types::Zone { id: Some(kiapi::common::types::Kiid { value: "z-1".into() }), ..Default::default() }, "kiapi.board.types.Zone");
    let footprint = kiapi::board::types::FootprintInstance {
        id: Some(kiapi::common::types::Kiid { value: "f-1".into() }),
        position: Some(konnect_ipc::builders::vec2(10.0, 10.0)),
        layer: kiapi::board::types::BoardLayer::BlFCu as i32,
        reference_field: Some(kiapi::board::types::Field {
            text: Some(kiapi::board::types::BoardText { text: Some(kiapi::common::types::Text { text: "R1".into(), ..Default::default() }), ..Default::default() }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let fp_item = pack_any(&footprint, "kiapi.board.types.FootprintInstance");
    let fake = FakeBoard::new(&text, &["A", "B", "C"], vec![zone_item, fp_item]);
    // A first commit goes through; every later BeginCommit is refused, so
    // nothing more is committed.
    let kicad = FaultAfterCommit::wrap(fake.serve(&board), &["BeginCommit"], kiapi::common::ApiStatusCode::AsBadRequest);
    konnect_ipc::KiCadIpcClient::new(kicad.address()).run_commit("x", |_| Ok(())).unwrap();
    let h = handler_with("", kicad.address()).await;
    for (tool, args) in [
        ("delete_zones", json!({"board": board, "names": ["Z"], "dry_run": false})),
        ("set_footprint_text", json!({"board": board, "references": ["R1"], "visible": false})),
        ("align_components", json!({"board": board, "references": ["R1"], "axis": "x", "value": 12.0})),
    ] {
        let (err, body) = call(&h, tool, args).await;
        assert!(err, "{tool}: {body}");
        assert_eq!(body["commit_outcome"], "not_committed", "{tool}: {body}");
        assert_eq!(body["committed"], json!(false), "{tool}: {body}");
        assert!(body["message"].as_str().unwrap().starts_with(tool), "{tool}: {body}");
    }
}

/// Review F-COMMIT1 sweep (round 3): modify_trace deletes and re-adds in one
/// commit, so an add that fails leaves the old track on the board.
#[tokio::test]
async fn modify_trace_whose_add_fails_keeps_the_old_track() {
    let dir = tempfile::tempdir().unwrap();
    let (board, text) = board_file(dir.path());
    let mut fake = FakeBoard::new(&text, &["A"], vec![track("A", 1, "t-1", (9.2, 10.0), (19.2, 10.0))]);
    fake.short = 1;
    let server = fake.serve(&board);
    let h = handler_with("", server.address()).await;
    let args = json!({"board": board, "uuid": "t-1", "net_name": "A", "layer": "F.Cu", "x1": 9.2, "y1": 11.0, "x2": 19.2, "y2": 11.0});
    let (err, body) = call(&h, "modify_trace", args).await;
    assert!(err, "{body}");
    let ids: Vec<String> = fake.items.lock().unwrap().iter().map(id_of).collect();
    assert_eq!(ids, vec!["t-1".to_string()], "the old track is still there: {body}");
    assert!(fake.commits.lock().unwrap().is_empty(), "nothing published");
}

/// Review F-COMMIT1 sweep (round 3): the `ipc!` tools' failure reply reads
/// what KiCad acknowledged.
#[test]
fn an_ipc_tool_failure_after_a_change_is_the_changes_reply() {
    use konnect_ipc::IpcFailure;
    let reply = |failure: IpcFailure, changed: bool| {
        let mut ledger = konnect_ipc::MutationLedger::default();
        if changed {
            ledger.committed = true;
            ledger.last_acknowledged = Some("CreateItems".into());
        }
        let result = crate::tools::commit_outcome::ipc_tool_failure_reply(failure, &ledger);
        (result.is_error, crate::tools::commit_outcome::body_of(&result))
    };
    let (err, body) = reply(IpcFailure::Rejected("the second step failed".into()), true);
    assert!(err);
    assert_eq!((body["error"]["kind"].as_str(), body["commit_outcome"].as_str()), (Some("failed_after_commit"), Some("committed")), "{body}");
    let (_, body) = reply(IpcFailure::Unreachable("gone".into()), true);
    assert_eq!(body["commit_outcome"], "unknown", "lost after a change: {body}");
    let (_, body) = reply(IpcFailure::Uncertain("no answer".into()), true);
    assert_eq!(body["commit_outcome"], "unknown", "{body}");
    let (_, body) = reply(IpcFailure::Rejected("a polygon needs at least 3 points".into()), false);
    assert_eq!(body["message"], "a polygon needs at least 3 points", "a refusal on its merits is its own message: {body}");
    let (_, body) = reply(IpcFailure::Unreachable("connection refused".into()), false);
    assert!(body["message"].as_str().unwrap().starts_with("KiCAD must be running"), "{body}");
}

/// Review G-L1: a via grid inside a large pad is the caller's choice
/// (`vias_in_large_pads`), and the reply says what was done.
#[tokio::test]
async fn vias_in_large_pads_is_the_callers_choice_and_is_echoed() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("e.kicad_pcb");
    let text = "(kicad_pcb (version 20241229) (generator \"pcbnew\")
  (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))
  (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\"))
  (footprint \"QFN\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"U1\")
    (pad \"33\" smd rect (at 0 0) (size 3.45 3.45) (layers \"F.Cu\") (net \"GND\")))
  (zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20)))
    (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 20 0) (xy 20 20) (xy 0 20)))))\n";

    std::fs::write(&board, text).unwrap();
    let fake = FakeBoard::new(text, &["GND"], vec![]);
    let server = fake.serve(&board);
    let h = handler_with("", server.address()).await;
    let run = |extra: Value| {
        let mut args = json!({"board": board, "nets": ["GND"], "dry_run": true, "drc_gate": false});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let h = &h;
        async move { call(h, "fanout_to_plane", args).await }
    };
    let (err, body) = run(json!({})).await;
    assert!(!err, "{body}");
    assert_eq!(body["large_pads"]["vias_in_large_pads"], "grid", "{body}");
    assert_eq!(body["large_pads"]["via_grid_pads"][0]["pad"], "U1.33", "{body}");
    let (err, body) = run(json!({"vias_in_large_pads": "never"})).await;
    assert!(!err, "{body}");
    assert_eq!(body["large_pads"]["vias_in_large_pads"], "never", "{body}");
    assert_eq!(body["large_pads"]["via_grid_pads"], json!([]), "{body}");
    let (err, body) = run(json!({"vias_in_large_pads": "sometimes"})).await;
    assert!(err, "{body}");
}
