//! What a live change did, as a type (review F-COMMIT1, A-1, C-M1).
//!
//! A tool that commits a change in KiCad and then runs another step (a
//! read-back, a count check, a refill, a DRC gate, a save to string) used to
//! report a failure of that later step as "refused" or "failed", although the
//! change was on the board. An agent then repeated the call and did the change
//! twice. The types here make the difference part of the closure's return
//! type: an `Err` out of an IPC closure means "nothing was committed" (or, for
//! [`crate::IpcFailure::Uncertain`], "unknown"); a step after a successful
//! commit returns `Ok(Err(AfterCommitFailure))` instead.

use serde::{Deserialize, Serialize};

/// Whether a call's change is on the board when the reply is written.
///
/// One vocabulary for every live writer: `committed`, `not_committed`,
/// `unknown` (review G, cross-cutting note: checked / not checked / unknown
/// outcome).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitOutcome {
    /// The change is on the board (KiCad's editor board for a live call). A
    /// KiCad that exits without saving loses it with its other unsaved work.
    Committed,
    /// The board does not hold the change: it was never sent, KiCad refused
    /// it and the commit was dropped, or it was rolled back with proof.
    NotCommitted,
    /// What Konnect saw cannot tell whether the board holds the change.
    Unknown,
}

impl CommitOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::NotCommitted => "not_committed",
            Self::Unknown => "unknown",
        }
    }

    /// The `committed` flag of a reply: `true`, `false`, or `null` when unknown.
    pub fn committed_flag(self) -> Option<bool> {
        match self {
            Self::Committed => Some(true),
            Self::NotCommitted => Some(false),
            Self::Unknown => None,
        }
    }

    /// The outcome of a mutation whose IPC closure returned `Err`: the error
    /// came before the commit or from the commit itself, which drops the
    /// commit unless its outcome is unknown.
    pub fn of_failure(failure: &crate::IpcFailure) -> Self {
        match failure {
            crate::IpcFailure::Uncertain(_) => Self::Unknown,
            crate::IpcFailure::Unreachable(_)
            | crate::IpcFailure::Rejected(_)
            | crate::IpcFailure::Recovered(_)
            | crate::IpcFailure::Target { .. } => Self::NotCommitted,
        }
    }

    /// The outcome of a compensating commit (a rollback) that returned
    /// `error`: unknown when its own outcome is unknown or KiCad could not
    /// be reached (review 2b2 L-2: the change was on a KiCad board that no
    /// longer answers; whether it survives depends on a save nobody saw),
    /// else the change it meant to undo is still committed.
    pub fn of_failed_rollback(error: &anyhow::Error) -> Self {
        if error.chain().any(|cause| cause.is::<crate::client::IpcOutcomeUnknown>()) || crate::client::is_transport_unreachable(error) {
            Self::Unknown
        } else {
            Self::Committed
        }
    }
}

/// A step after a successful commit failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfterCommitFailure {
    /// The step that failed: `read_back`, `count_check`, `refill`,
    /// `drc_gate`, `rollback`, `rollback_proof`, `save_to_string`, …
    pub step: String,
    /// The step's error, with its causes.
    pub error: String,
    /// `Committed`, or `Unknown` when a rollback's own outcome is unknown or
    /// its proof failed. `NotCommitted` is never an after-commit failure:
    /// a proven rollback is reported as the refusal it amounts to.
    pub outcome: CommitOutcome,
    /// What a rollback attempt did, when one was made.
    pub rollback: Option<String>,
}

impl AfterCommitFailure {
    /// The change is committed; `step` failed after it.
    pub fn new(step: &str, error: impl std::fmt::Display) -> Self {
        Self {
            step: step.to_string(),
            error: error.to_string(),
            outcome: CommitOutcome::Committed,
            rollback: None,
        }
    }

    /// From an `anyhow` error, keeping its causes.
    pub fn from_error(step: &str, error: &anyhow::Error) -> Self {
        Self::new(step, format!("{error:#}"))
    }

    pub fn with_outcome(mut self, outcome: CommitOutcome) -> Self {
        self.outcome = outcome;
        self
    }

    pub fn with_rollback(mut self, note: impl Into<String>) -> Self {
        self.rollback = Some(note.into());
        self
    }
}

impl std::fmt::Display for AfterCommitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the change was {} in KiCad, then the step '{}' failed: {}", match self.outcome {
            CommitOutcome::Committed => "committed",
            CommitOutcome::NotCommitted => "not committed",
            CommitOutcome::Unknown => "possibly committed",
        }, self.step, self.error)
    }
}

/// The value of steps run after a commit: `Err` names the failed step.
pub type AfterCommit<T> = std::result::Result<T, AfterCommitFailure>;

/// Inside an IPC closure returning `anyhow::Result<AfterCommit<T>>` (or any
/// `Result<Result<_, AfterCommitFailure>, _>`): evaluate a step that runs
/// after the commit, and turn its error into `Ok(Err(AfterCommitFailure))`
/// naming `step`, never into an `Err` that would read as "not committed".
#[macro_export]
macro_rules! after_commit {
    ($step:expr, $result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => {
                let error: ::anyhow::Error = ::anyhow::Error::from(error);
                return Ok(Err($crate::outcome::AfterCommitFailure::from_error($step, &error)));
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(fail: bool) -> anyhow::Result<AfterCommit<u32>> {
        let read: anyhow::Result<u32> = if fail { Err(anyhow::anyhow!("socket closed")) } else { Ok(3) };
        let value = after_commit!("read_back", read);
        Ok(Ok(value + 1))
    }

    #[test]
    fn a_step_after_the_commit_is_named_and_never_an_err() {
        assert_eq!(steps(false).unwrap(), Ok(4));
        let failed = steps(true).unwrap().unwrap_err();
        assert_eq!(failed.step, "read_back");
        assert_eq!(failed.outcome, CommitOutcome::Committed);
        assert!(failed.error.contains("socket closed"));
        assert!(failed.to_string().starts_with("the change was committed in KiCad, then the step 'read_back' failed"));
    }

    #[test]
    fn failures_before_the_commit_map_to_not_committed_or_unknown() {
        use crate::IpcFailure;
        assert_eq!(CommitOutcome::of_failure(&IpcFailure::Rejected("x".into())), CommitOutcome::NotCommitted);
        assert_eq!(CommitOutcome::of_failure(&IpcFailure::Unreachable("x".into())), CommitOutcome::NotCommitted);
        assert_eq!(CommitOutcome::of_failure(&IpcFailure::Recovered("x".into())), CommitOutcome::NotCommitted);
        assert_eq!(CommitOutcome::of_failure(&IpcFailure::Uncertain("x".into())), CommitOutcome::Unknown);
        assert_eq!(CommitOutcome::Unknown.committed_flag(), None);
        assert_eq!(serde_json::to_value(CommitOutcome::NotCommitted).unwrap(), "not_committed");
    }

    #[test]
    fn a_rollback_with_an_unknown_outcome_leaves_the_change_unknown() {
        let unknown = anyhow::Error::new(crate::client::IpcOutcomeUnknown { command: "EndCommit".into(), reason: "timeout".into() })
            .context("compensating deletion");
        assert_eq!(CommitOutcome::of_failed_rollback(&unknown), CommitOutcome::Unknown);
        assert_eq!(CommitOutcome::of_failed_rollback(&anyhow::anyhow!("KiCad refused the delete")), CommitOutcome::Committed);
        // Review 2b2 L-2: an unreachable KiCad leaves it unknown.
        let dead = anyhow::Error::new(crate::client::TransportUnreachable).context("compensating deletion");
        assert_eq!(CommitOutcome::of_failed_rollback(&dead), CommitOutcome::Unknown);
    }
}
