#[allow(clippy::all, warnings)]
pub mod gen;

pub mod builders;
pub mod client;
mod endpoint;
pub mod outcome;
pub mod socket;
pub mod transform;
pub mod types;
pub mod wire;

pub use client::{
    is_transport_unreachable, unreachable_reason, ApiStatusError, BoardTargetError,
    IpcDocumentObservationError, IpcFailure, KiCadIpcClient, MutationLedger, PingOutcome, TransportUnreachable,
    UnreachableReason,
};
pub use endpoint::redact_endpoint;
pub use outcome::{AfterCommit, AfterCommitFailure, CommitOutcome};
pub use socket::{candidate_socket_paths, detect_ipc_address};
pub use types::*;
