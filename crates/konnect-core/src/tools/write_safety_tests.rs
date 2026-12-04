//! Write-safety tests from the whole-fork review (chunk A): uncertain
//! outcomes keep their kind, `rename_project` honours KiCad's project lock,
//! and revision-checked writers follow a file symlink to the real document.
use crate::mcp::error::{extract_error_kind, normalize_editor_not_ready, ToolErrorKind};
use crate::mcp::protocol::{CallToolResult, ToolContent};
use serde_json::json;

fn text(r: &CallToolResult) -> String {
    r.content
        .iter()
        .filter_map(|c| match c {
            ToolContent::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A-6: an uncertain mutation whose reason quotes KiCad's AS_NOT_READY is
/// not rewritten to "Nothing was done; retry".
#[test]
fn an_uncertain_outcome_mentioning_not_ready_keeps_its_kind() {
    let uncertain = CallToolResult::error_kind(
        ToolErrorKind::MutationOutcomeUncertain {
            operation: "restore_checkpoint".into(),
            path: "/x/board.kicad_pcb".into(),
            reason: "Checkpoint 'c' was not restored: KiCad did not reload the board (KiCad is not ready to reply). Writing the previous board file back failed (...); the board file holds neither its previous bytes nor the checkpoint".into(),
        },
        "Checkpoint 'c' was not restored: KiCad did not reload the board (KiCad is not ready to reply). Writing the previous board file back failed",
    );
    let out = normalize_editor_not_ready(uncertain);
    let t = text(&out);
    assert_eq!(extract_error_kind(&out).as_deref(), Some("mutation_outcome_uncertain"), "rewritten: {t}");
    assert!(!t.contains("Nothing was done"), "{t}");
}

#[test]
fn an_unknown_ipc_outcome_mentioning_not_ready_keeps_its_kind() {
    let unknown = CallToolResult::error_kind(
        ToolErrorKind::IpcOutcomeUnknown {
            board_state: "unknown".into(),
            retry_safe: false,
            reason: "EndCommit: KiCad is not ready to reply".into(),
        },
        "KiCad IPC outcome unknown for EndCommit: KiCad is not ready to reply. Do not retry the mutation",
    );
    let out = normalize_editor_not_ready(unknown);
    let t = text(&out);
    assert_eq!(extract_error_kind(&out).as_deref(), Some("ipc_outcome_unknown"), "rewritten: {t}");
}

/// A-6: no kind other than a plain refusal is normalised, and a refusal-kind
/// result whose body says the change was committed is left alone too.
#[test]
fn only_plain_refusals_become_editor_not_ready() {
    let kinds = [
        ToolErrorKind::IpcBatchRecovered { board_state: "x".into(), drop_confirmed: false, retry_safe: false, reason: "AS_NOT_READY".into() },
        ToolErrorKind::Conflict { paths: vec!["/x".into()] },
        ToolErrorKind::ReadbackMismatch { operation: "x".into(), requested_kiids: vec![], before_kiids: vec![], after_kiids: vec![] },
        ToolErrorKind::HandlerPanicked { tool: "t".into(), reason: "AS_NOT_READY".into() },
    ];
    for kind in kinds {
        let raw = CallToolResult::error_kind(kind, "the call failed: KiCad is not ready to reply (AS_NOT_READY)");
        let before = extract_error_kind(&raw);
        let out = normalize_editor_not_ready(raw);
        assert_eq!(extract_error_kind(&out), before, "{}", text(&out));
    }
    // A refusal kind whose body says a write was committed.
    let body = json!({
        "message": "Board committed; the read-back failed: AS_NOT_READY",
        "committed": true,
        "error": {"kind": "handler_error", "reason": "AS_NOT_READY"},
    });
    let committed = CallToolResult { content: vec![ToolContent::Text { text: body.to_string() }], is_error: true };
    let out = normalize_editor_not_ready(committed);
    assert_eq!(extract_error_kind(&out).as_deref(), Some("handler_error"), "{}", text(&out));
    // Plain refusals still are.
    for raw in [
        CallToolResult::error("KiCad IPC error: KiCad is not ready to reply (AS_NOT_READY)"),
        CallToolResult::error_kind(
            ToolErrorKind::EditorUnavailable { editor: "pcbnew".into(), reason: "AS_NOT_READY".into() },
            "pcbnew: AS_NOT_READY",
        ),
    ] {
        let out = normalize_editor_not_ready(raw);
        assert_eq!(extract_error_kind(&out).as_deref(), Some("editor_not_ready"));
    }
}

async fn handler(ipc: &str) -> crate::mcp::handler::McpHandler {
    crate::mcp::handler::McpHandler::new(crate::tools::ServerConfig {
        kicad_cli: String::new(),
        kicad_binary: String::new(),
        ipc_address: ipc.into(),
        project_dir: None,
        jlcpcb_db_path: None,
        auto_load_toolsets: true,
        eager_toolsets: true,
    })
    .await
    .unwrap()
}

async fn call(h: &crate::mcp::handler::McpHandler, name: &str, args: serde_json::Value) -> CallToolResult {
    let response = h
        .handle_message(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .await
        .unwrap();
    serde_json::from_value(response.result.unwrap()).unwrap()
}

fn mixer_project(d: &std::path::Path) -> std::path::PathBuf {
    std::fs::write(d.join("multichannel_mixer.kicad_sch"), include_str!("../../tests/fixtures/multichannel_mixer.kicad_sch")).unwrap();
    std::fs::write(
        d.join("multichannel_channel_strip.kicad_sch"),
        include_str!("../../tests/fixtures/multichannel_channel_strip.kicad_sch"),
    )
    .unwrap();
    let pro = d.join("multichannel_mixer.kicad_pro");
    std::fs::write(&pro, include_str!("../../tests/fixtures/multichannel_mixer.kicad_pro")).unwrap();
    pro
}

/// A-2: rename_project refuses while KiCad's project manager holds the
/// project (only `~<name>.kicad_pro.lck` present), on dry run as well.
#[tokio::test]
async fn rename_refuses_while_kicad_holds_the_project() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pro = mixer_project(d);
    std::fs::write(d.join("~multichannel_mixer.kicad_pro.lck"), "{\"hostname\":\"h\",\"username\":\"u\"}").unwrap();
    let before: Vec<_> = ["multichannel_mixer.kicad_sch", "multichannel_channel_strip.kicad_sch", "multichannel_mixer.kicad_pro"]
        .iter()
        .map(|f| std::fs::read(d.join(f)).unwrap())
        .collect();
    let h = handler("").await;
    for dry_run in [true, false] {
        let result = call(&h, "rename_project", json!({"project": pro, "new_name": "mixer", "dry_run": dry_run})).await;
        let t = text(&result);
        assert!(result.is_error, "dry_run {dry_run}: renamed while KiCad holds the project: {t}");
        assert!(t.contains("kicad_project_lock_present"), "{t}");
    }
    assert!(pro.exists());
    assert!(!d.join("mixer.kicad_pro").exists());
    let after: Vec<_> = ["multichannel_mixer.kicad_sch", "multichannel_channel_strip.kicad_sch", "multichannel_mixer.kicad_pro"]
        .iter()
        .map(|f| std::fs::read(d.join(f)).unwrap())
        .collect();
    assert_eq!(before, after, "nothing rewritten");
    // Without the lock the rename goes ahead.
    std::fs::remove_file(d.join("~multichannel_mixer.kicad_pro.lck")).unwrap();
    let result = call(&h, "rename_project", json!({"project": pro, "new_name": "mixer"})).await;
    assert!(!result.is_error, "{}", text(&result));
    assert!(d.join("mixer.kicad_pro").exists());
}

/// A-7: a revision-checked board write through a file symlink edits the real
/// board and keeps the link.
#[cfg(unix)]
#[tokio::test]
async fn a_board_write_through_a_symlink_edits_the_real_board() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("real")).unwrap();
    std::fs::create_dir_all(dir.path().join("link")).unwrap();
    let real = dir.path().join("real/b.kicad_pcb");
    let link = dir.path().join("link/ln.kicad_pcb");
    std::fs::write(&real, include_str!("../../tests/fixtures/specctra_two_resistors.kicad_pcb")).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let h = handler("ipc:///nonexistent/review-fixes-2a.sock").await;
    let result = call(&h, "add_board_text", json!({"board": link, "text": "REVIEW", "x": 1.0, "y": 1.0})).await;
    assert!(!result.is_error, "{}", text(&result));
    let still_link = std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink();
    let real_has = std::fs::read_to_string(&real).unwrap().contains("REVIEW");
    assert!(still_link && real_has, "link still a symlink: {still_link}; real board has the text: {real_has}");
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("link")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
}

/// A-7: the project-file writer follows a symlinked project file as well.
#[cfg(unix)]
#[test]
fn a_project_write_through_a_symlink_edits_the_real_project() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("real")).unwrap();
    std::fs::create_dir_all(dir.path().join("link")).unwrap();
    let real = dir.path().join("real/p.kicad_pro");
    let link = dir.path().join("link/q.kicad_pro");
    std::fs::write(&real, "{}").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let refused = crate::tools::pcb_board::write_project_if_unchanged(&link, "test", "{}".into(), "{\"a\":1}".into()).unwrap();
    assert!(refused.is_none(), "{:?}", refused.map(|r| text(&r)));
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "{\"a\":1}");
}
