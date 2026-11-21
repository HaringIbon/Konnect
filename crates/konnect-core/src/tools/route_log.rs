//! The routing record behind `check_routability`'s rip-up memory (Pass 27
//! review P2): what the tools actually did, kept next to the board so it
//! survives restarts and a caller that forgets to echo `previous_state`.
//!
//! `<board>.konnect-route-log.json` holds the last [`MAX_EVENTS`] events:
//! - `precheck`: what `check_routability` saw (open nets, blocked nets, the
//!   rip-up it proposed, its round) and the board text's SHA-256;
//! - `rip_up`: the nets `rip_up_nets` actually deleted copper of;
//! - `import`: the nets `apply_specctra_ses` actually imported, and the nets
//!   still open after it.
//!
//! [`state_since_last_precheck`] turns them into the state the pre-check
//! reads: what was ripped and routed since its last call, and whether a real
//! reroute (an import) happened in between, so two pre-checks with nothing
//! done between them never read as "the last round did not help".

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(crate) const MAX_EVENTS: usize = 50;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Event {
    /// `precheck`, `rip_up` or `import`.
    pub kind: String,
    #[serde(default)]
    pub at_unix: u64,
    /// SHA-256 of the board text the event saw (pre-check) or left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_sha256: Option<String>,
    /// `rip_up`: nets whose copper was deleted. `import`: nets imported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<String>,
    /// `precheck`: open demand nets; `import`: nets still open after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_nets: Vec<String>,
    /// `precheck`: nets whose airwires were blocked on every layer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_nets: Vec<String>,
    /// `precheck`: the rip-up it proposed (not what was done).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposed: Vec<String>,
    /// `precheck`: nets ripped or routed in earlier rounds, carried forward.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<String>,
    #[serde(default)]
    pub round: u64,
}

pub(crate) fn log_path(board: &Path) -> PathBuf {
    board.with_extension("konnect-route-log.json")
}

pub(crate) fn sha256_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub(crate) fn read(board: &Path) -> Vec<Event> {
    std::fs::read_to_string(log_path(board)).ok().and_then(|t| serde_json::from_str::<Vec<Event>>(&t).ok()).unwrap_or_default()
}

/// Append one event (the log keeps the last [`MAX_EVENTS`]). A failure to
/// write is returned, never fatal to the tool that called it.
pub(crate) fn append(board: &Path, mut event: Event) -> anyhow::Result<()> {
    if event.at_unix == 0 {
        event.at_unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    }
    let mut events = read(board);
    events.push(event);
    let start = events.len().saturating_sub(MAX_EVENTS);
    let text = serde_json::to_string_pretty(&events[start..])?;
    konnect_sexp::writer::write_atomic(&log_path(board), &text).map_err(|e| anyhow::anyhow!("write {}: {e}", log_path(board).display()))?;
    Ok(())
}

/// The state the pre-check reads, from the events since its last call: the
/// `previous_state` shape plus `rerouted` (an import happened since) and
/// `source: "route_log"`. `None` when the board has no pre-check yet.
pub(crate) fn state_since_last_precheck(events: &[Event], board_sha256: &str) -> Option<Value> {
    let last = events.iter().rposition(|e| e.kind == "precheck")?;
    let p = &events[last];
    let after = &events[last + 1..];
    let ripped: BTreeSet<String> = after.iter().filter(|e| e.kind == "rip_up").flat_map(|e| e.nets.iter().cloned()).collect();
    let routed: BTreeSet<String> = after.iter().filter(|e| e.kind == "import").flat_map(|e| e.nets.iter().cloned()).collect();
    let rerouted = after.iter().any(|e| e.kind == "import");
    let unchanged = p.board_sha256.as_deref() == Some(board_sha256);
    let mut earlier: BTreeSet<String> = p.earlier.iter().cloned().collect();
    earlier.extend(ripped.iter().cloned());
    Some(json!({
        "source": "route_log",
        "round": if rerouted { p.round + 1 } else { p.round.max(1) },
        "open_nets": p.open_nets,
        "blocked_nets": p.blocked_nets,
        "ripped": earlier,
        "then_route_group": routed,
        "rerouted": rerouted,
        "board_unchanged_since_last_precheck": unchanged,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, nets: &[&str]) -> Event {
        Event { kind: kind.into(), nets: nets.iter().map(|s| s.to_string()).collect(), ..Event::default() }
    }

    #[test]
    fn state_comes_from_what_happened_since_the_last_precheck() {
        assert!(state_since_last_precheck(&[], "x").is_none());
        let mut p = ev("precheck", &[]);
        p.open_nets = vec!["N".into()];
        p.blocked_nets = vec!["N".into()];
        p.proposed = vec!["X".into(), "Y".into()];
        p.round = 1;
        p.board_sha256 = Some("a".into());
        // Nothing done since: not a reroute.
        let s = state_since_last_precheck(&[p.clone()], "a").unwrap();
        assert_eq!((s["rerouted"].as_bool(), s["board_unchanged_since_last_precheck"].as_bool()), (Some(false), Some(true)));
        assert_eq!(s["ripped"], json!([]), "proposed is not ripped");
        // Ripped X only (not Y), then an import of X: a reroute.
        let s = state_since_last_precheck(&[p, ev("rip_up", &["X"]), ev("import", &["X"])], "b").unwrap();
        assert_eq!((s["rerouted"].as_bool(), s["round"].as_u64()), (Some(true), Some(2)));
        assert_eq!(s["ripped"], json!(["X"]));
        assert_eq!(s["then_route_group"], json!(["X"]));
        assert_eq!(s["source"], "route_log");
    }

    #[test]
    fn the_log_appends_and_keeps_the_last_events() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        for i in 0..(MAX_EVENTS + 5) {
            append(&board, ev("rip_up", &[&format!("N{i}")])).unwrap();
        }
        let events = read(&board);
        assert_eq!(events.len(), MAX_EVENTS);
        assert_eq!(events.last().unwrap().nets, vec![format!("N{}", MAX_EVENTS + 4)]);
        assert!(log_path(&board).ends_with("b.konnect-route-log.json"));
    }
}
