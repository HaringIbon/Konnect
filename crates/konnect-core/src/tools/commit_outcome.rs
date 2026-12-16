//! One reply shape for what a live change did (review F-COMMIT1, A-1, C-M1,
//! Pass 37 L-R1, round 2a L1).
//!
//! Every live writer reports its typed [`CommitOutcome`] on an error:
//! - an `Err` out of its IPC closure (before or at the commit):
//!   [`live_failure_reply`], `commit_outcome: not_committed`, or `unknown`
//!   for an uncertain push;
//! - a failure after a successful commit ([`AfterCommitFailure`]):
//!   [`after_commit_reply`], kind `failed_after_commit`, `committed: true`
//!   (or `null` when unknown), the failed step, never "refused" and never a
//!   file fallback.
//!
//! `mcp::error::normalize_editor_not_ready` reads the same field to decide
//! whether "Nothing was done; retry" may be said.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::{CallToolResult, ToolContent};
pub(crate) use konnect_ipc::{AfterCommitFailure, CommitOutcome};
use serde_json::{json, Value};

/// The reply after `operation`'s change was committed and a later step
/// failed. `change` names what was committed, e.g. "one KiCad undo step
/// ('Route path')". `extra` is merged into the body (tool-specific facts:
/// counts, checkpoint, route log note).
pub(crate) fn after_commit_reply(operation: &str, change: &str, failure: &AfterCommitFailure, extra: Value) -> CallToolResult {
    let outcome = failure.outcome;
    let state = match outcome {
        CommitOutcome::Committed => format!("{operation} committed its change in KiCad ({change})"),
        CommitOutcome::Unknown => format!("{operation} committed its change in KiCad ({change}), and whether it is still on the board is unknown"),
        // A checkpoint restored after the failure (tidy_routes): the board
        // is as before the call.
        CommitOutcome::NotCommitted => format!("{operation} committed its change in KiCad ({change}) and it was taken back"),
    };
    let rollback = failure.rollback.as_deref().map(|r| format!(" Rollback: {r}.")).unwrap_or_default();
    let next_step = match outcome {
        CommitOutcome::Committed => "Do not repeat this call: the change is on KiCad's board (unsaved; a KiCad that exits without saving loses it). Read the board back (or look in KiCad) and decide from what it holds; KiCad's undo removes the change.",
        // Review 2b2 N-1: the text follows the outcome.
        CommitOutcome::NotCommitted => "The board is back as it was before this call (see the rollback). Find why the step failed before calling again.",
        CommitOutcome::Unknown => "Do not repeat this call before reading the board back (or looking in KiCad): the change may or may not be on it.",
    };
    let message = format!("{state}, then the step '{}' failed: {}.{rollback} {next_step}", failure.step, failure.error);
    let mut body = json!({
        "message": message,
        "error": ToolErrorKind::FailedAfterCommit {
            operation: operation.to_string(),
            failed_step: failure.step.clone(),
            commit_outcome: outcome,
            retry_safe: false,
            reason: failure.error.clone(),
        },
        "committed": outcome.committed_flag(),
        "commit_outcome": outcome,
        "failed_step": failure.step,
        "undo": change,
        "rollback": failure.rollback,
        "next_step": next_step,
    });
    if let (Value::Object(m), Value::Object(e)) = (&mut body, extra) {
        m.extend(e);
    }
    CallToolResult { content: vec![ToolContent::Text { text: body.to_string() }], is_error: true }
}

/// Review F-COMMIT1 sweep (round 3): a saved-file writer that wrote its file
/// and then failed (a read-back, a later item of a batch). Kind
/// `failed_after_commit`, `commit_outcome: committed`: the file holds the
/// change; never a refusal that reads as "nothing was written".
pub(crate) fn file_written_then_failed(operation: &str, path: &std::path::Path, step: &str, error: &str, extra: Value) -> CallToolResult {
    let mut body = json!({
        "message": format!("{operation} wrote {}, then the step '{step}' failed: {error}. Do not repeat this call: the file holds the change. Read it back and decide from what it holds.", path.display()),
        "error": ToolErrorKind::FailedAfterCommit {
            operation: operation.to_string(),
            failed_step: step.to_string(),
            commit_outcome: CommitOutcome::Committed,
            retry_safe: false,
            reason: error.to_string(),
        },
        "committed": true,
        "commit_outcome": CommitOutcome::Committed,
        "failed_step": step,
        "written": path.display().to_string(),
    });
    if let (Value::Object(m), Value::Object(e)) = (&mut body, extra) {
        m.extend(e);
    }
    CallToolResult { content: vec![ToolContent::Text { text: body.to_string() }], is_error: true }
}

/// The reply of a live writer whose IPC closure failed with an `Err` after
/// KiCad had acknowledged a change to this call's client (review H-M1):
/// the closure cannot say what it did, the client's ledger can. `what`
/// names the write ("zone", "component placement batch"); `message` is the
/// closure's error. `None` when the ledger shows no change, so the caller's
/// own `not_committed` refusal stands. `board_lost`: KiCad no longer
/// serves the board, so a committed change may be gone with it (`unknown`).
pub(crate) fn acknowledged_change_reply(what: &str, ledger: &konnect_ipc::MutationLedger, message: &str, board_lost: bool) -> Option<CallToolResult> {
    let outcome = match ledger.outcome() {
        CommitOutcome::NotCommitted => return None,
        _ if board_lost => CommitOutcome::Unknown,
        outcome => outcome,
    };
    let acknowledged = ledger.last_acknowledged.as_deref().unwrap_or("a change");
    let change = match outcome {
        // Review R3-L3: what an open commit means on KiCad 10.0.8.
        CommitOutcome::Unknown if ledger.staged_in_open_commit => format!(
            "KiCad acknowledged {acknowledged} inside a commit this call did not end, and Konnect could not drop it: the staged item is not on the board until that commit ends, and KiCad refuses further commits from this Konnect process until it is ended (restart the Konnect server, or close and reopen the board in KiCad, to clear it)"
        ),
        CommitOutcome::Unknown => format!("KiCad acknowledged {acknowledged}, then stopped serving this board"),
        _ => format!("KiCad acknowledged {acknowledged}"),
    };
    // Review R3-L4: the step that failed after the change, not an earlier
    // tolerated failure.
    let step = ledger.failed_after_change.clone().unwrap_or_else(|| "after_commit".to_string());
    let failure = AfterCommitFailure::new(&step, message).with_outcome(outcome);
    let mut result = after_commit_reply(&format!("The {what}"), &change, &failure, json!({"acknowledged_command": ledger.last_acknowledged}));
    let mut body = body_of(&result);
    body["error"]["operation"] = json!(what);
    result.content = vec![ToolContent::Text { text: body.to_string() }];
    Some(result)
}

/// Review F-COMMIT1 sweep (round 3): the reply of the `ipc!` tools (the
/// one-call writers of `pcb_routing.rs` and `pcb_components.rs`) for a
/// failed call, read with what KiCad acknowledged to the call's client, as
/// `attempt_ipc_write` does: a failure after KiCad took a change is that
/// change's reply (`failed_after_commit`, committed or unknown), never "KiCAD
/// must be running" nor a plain refusal.
pub(crate) fn ipc_tool_failure_reply(failure: konnect_ipc::IpcFailure, ledger: &konnect_ipc::MutationLedger) -> CallToolResult {
    use konnect_ipc::IpcFailure;
    let lost = matches!(failure, IpcFailure::Unreachable(_) | IpcFailure::Target { .. });
    if !matches!(failure, IpcFailure::Uncertain(_)) {
        if let Some(reply) = acknowledged_change_reply("board change", ledger, &failure.message(), lost) {
            return reply;
        }
    }
    match failure {
        IpcFailure::Unreachable(message) => CallToolResult::error(format!("KiCAD must be running with the board loaded (IPC error: {message})")),
        IpcFailure::Target { error, .. } => crate::tools::ipc_target_error_result(&error),
        IpcFailure::Rejected(message) => CallToolResult::error(message),
        IpcFailure::Recovered(message) => crate::tools::ipc_recovered_result(&message),
        IpcFailure::Uncertain(message) => crate::tools::ipc_uncertain_result(&message),
    }
}

/// The reply when a live writer's IPC closure failed before or at its
/// commit: `commit_outcome: not_committed`, or `unknown` (and kind
/// `ipc_outcome_unknown`) when the push's outcome is unknown. `verb` is the
/// word the message uses ("refused", "failed").
pub(crate) fn live_failure_reply(operation: &str, verb: &str, failure: &konnect_ipc::IpcFailure) -> CallToolResult {
    use konnect_ipc::IpcFailure;
    match failure {
        IpcFailure::Uncertain(message) => crate::tools::ipc_uncertain_result(&format!("{operation}: {message}")),
        IpcFailure::Recovered(message) => crate::tools::ipc_recovered_result(&format!("{operation}: {message}")),
        IpcFailure::Target { error, .. } => with_outcome(crate::tools::ipc_target_error_result(error), CommitOutcome::NotCommitted),
        IpcFailure::Rejected(message) | IpcFailure::Unreachable(message) => {
            let body = json!({
                "message": format!("{operation} {verb}: {message}. Nothing was committed."),
                "error": ToolErrorKind::HandlerError { reason: message.clone() },
                "committed": false,
                "commit_outcome": CommitOutcome::NotCommitted,
            });
            CallToolResult { content: vec![ToolContent::Text { text: body.to_string() }], is_error: true }
        }
    }
}

/// The JSON body of a result; a plain-text body becomes `{message}`.
pub(crate) fn body_of(result: &CallToolResult) -> Value {
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ToolContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Value::Object(m),
        _ => json!({"message": text}),
    }
}

/// `result` with `commit_outcome` (and the `committed` flag) added to its
/// JSON body; a plain-text body becomes `{message, commit_outcome}`.
pub(crate) fn with_outcome(result: CallToolResult, outcome: CommitOutcome) -> CallToolResult {
    let mut body = body_of(&result);
    body["commit_outcome"] = json!(outcome);
    body["committed"] = json!(outcome.committed_flag());
    CallToolResult { content: vec![ToolContent::Text { text: body.to_string() }], is_error: result.is_error }
}

/// Whether a refused live write must be passed on as it is (sync, footprint update): its outcome is
/// uncertain, recovered or after the commit, or it states (Review H-M1) that
/// the change may be on KiCad's board. Only a refusal that changed nothing
/// is rewritten into a preflight conflict.
pub(crate) fn refusal_may_have_changed_the_board(result: &CallToolResult) -> bool {
    if matches!(
        crate::mcp::error::extract_error_kind(result).as_deref(),
        Some("ipc_outcome_unknown" | "ipc_batch_recovered" | "failed_after_commit")
    ) {
        return true;
    }
    let stated = crate::mcp::error::commit_outcome_of(&body_of(result));
    stated.is_some_and(|o| o != konnect_ipc::CommitOutcome::NotCommitted)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn body(result: &CallToolResult) -> Value {
        body_of(result)
    }

    #[test]
    fn an_after_commit_failure_says_committed_with_the_step_and_never_refused() {
        let failure = AfterCommitFailure::new("read_back", "socket closed");
        let r = after_commit_reply("lock_routing", "one KiCad undo step ('Lock routing')", &failure, json!({"changed": 3}));
        assert!(r.is_error);
        let b = body(&r);
        assert_eq!(b["committed"], json!(true));
        assert_eq!(b["commit_outcome"], "committed");
        assert_eq!(b["failed_step"], "read_back");
        assert_eq!(b["error"]["kind"], "failed_after_commit");
        assert_eq!(b["error"]["retry_safe"], json!(false));
        assert_eq!(b["changed"], 3);
        let m = b["message"].as_str().unwrap();
        assert!(m.starts_with("lock_routing committed its change"), "{m}");
        assert!(!m.contains("refused") && !m.contains("not modified"), "{m}");
    }

    #[test]
    fn an_unknown_after_commit_outcome_has_a_null_committed_flag() {
        let failure = AfterCommitFailure::new("rollback", "timeout").with_outcome(CommitOutcome::Unknown).with_rollback("the deletion's outcome is unknown");
        let b = body(&after_commit_reply("route_path", "one KiCad undo step ('Route path')", &failure, json!({})));
        assert_eq!(b["committed"], Value::Null);
        assert_eq!(b["commit_outcome"], "unknown");
        assert_eq!(b["rollback"], "the deletion's outcome is unknown");
    }

    #[test]
    fn a_failure_before_the_commit_says_not_committed_and_an_uncertain_push_unknown() {
        use konnect_ipc::IpcFailure;
        let refused = body(&live_failure_reply("delete_vias", "refused", &IpcFailure::Rejected("bad request".into())));
        assert_eq!(refused["commit_outcome"], "not_committed");
        assert_eq!(refused["committed"], json!(false));
        let unknown = body(&live_failure_reply("delete_vias", "refused", &IpcFailure::Uncertain("EndCommit timed out".into())));
        assert_eq!(unknown["commit_outcome"], "unknown");
        assert_eq!(unknown["error"]["kind"], "ipc_outcome_unknown");
        assert!(!unknown["message"].as_str().unwrap().contains("refused"), "{unknown}");
    }

    /// Round 2a L1: the normaliser reads the typed outcome. A not-ready
    /// failure after a commit keeps its kind; one before any commit becomes
    /// `editor_not_ready`.
    #[test]
    fn the_not_ready_normaliser_reads_the_typed_outcome() {
        use crate::mcp::error::{extract_error_kind, normalize_editor_not_ready};
        let after = after_commit_reply("rip_up_nets", "one KiCad undo step ('Rip up nets')", &AfterCommitFailure::new("read_back", "KiCad is not ready to reply (AS_NOT_READY)"), json!({}));
        assert_eq!(extract_error_kind(&normalize_editor_not_ready(after)).as_deref(), Some("failed_after_commit"));
        // A refusal kind carrying a committed outcome is not rewritten either.
        let mut b = body(&live_failure_reply("x", "failed", &konnect_ipc::IpcFailure::Rejected("AS_NOT_READY".into())));
        b["commit_outcome"] = json!("committed");
        let committed = CallToolResult { content: vec![ToolContent::Text { text: b.to_string() }], is_error: true };
        assert_eq!(extract_error_kind(&normalize_editor_not_ready(committed)).as_deref(), Some("handler_error"));
        let before = live_failure_reply("delete_vias", "refused", &konnect_ipc::IpcFailure::Rejected("KiCad is not ready to reply (AS_NOT_READY)".into()));
        assert_eq!(extract_error_kind(&normalize_editor_not_ready(before)).as_deref(), Some("editor_not_ready"));
    }
}
