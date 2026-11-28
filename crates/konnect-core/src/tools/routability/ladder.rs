//! Pass 34 review fixes (M1, M2; agreed decision 2026-11-28 row 2): the
//! tiebreak ladder's memory, per rung and keyed by the rung's own basis.
//!
//! A **rung** is one grouped job: its kind (`plain`, `neighbours`), its net
//! group (what `export_specctra_dsn` gets) and its rip set. It is **tried**
//! when a logged import had the group's nets in its job and left them open
//! (for a rung whose rip set had copper, only after a logged rip-up of that
//! set: a rip-up that deleted nothing is not a try, review M3).
//!
//! What decides a rung's outcome is its **basis**: the copper and pad
//! places of the group's nets (and, for `neighbours`, of the rip set's
//! nets). Other nets' copper is left out on purpose, as for the rip-up
//! memory (`routability::tried_basis`, Pass 28 M3). The basis is recorded
//! where the rung started (the offering pre-check) and where its import
//! left the board (the first pre-check that sees the import's board), and
//! the tried record holds while the board matches either: the end basis
//! going forward, the start basis after a restore. So the record survives
//! repeated pre-checks, unrelated edits (logged or not) and restores; it is
//! released, with the reason, when the basis changes by anything else (a
//! moved part of those nets, a pin swap, a hand route on them).
//!
//! The memory is derived from the whole route log at every pre-check, not
//! carried in the rip-up state, so a rewind or a stale log does not lose it
//! (review M1: a restore after a failed rung brought the tried plain pass
//! back), and an edit that is not an import does not end the ladder
//! (review M2: an unrelated edit, or the rung's own rip-up, made it
//! "exhausted" with the neighbours rung never run).
//!
//! Each rung runs once per basis; there is no plain retry (Freerouting is
//! deterministic for one job, board-run 2026-11-27 N2; Pass 33's canonical
//! DSN makes "one board, one job" literal).

use super::BoardModel;
use crate::tools::route_log::{Event, RungRecord};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The key of a rung: kind, group and rip set.
pub(crate) fn key(kind: &str, nets: &[String], rip: &[String]) -> String {
    format!("{kind}|{}|{}", nets.join(","), rip.join(","))
}

/// The nets a rung's basis covers: the group, plus the rip set for
/// `neighbours`.
pub(crate) fn basis_nets(kind: &str, nets: &[String], rip: &[String]) -> BTreeSet<String> {
    let mut s: BTreeSet<String> = nets.iter().cloned().collect();
    if kind == "neighbours" {
        s.extend(rip.iter().cloned());
    }
    s
}

/// The basis of a set of nets on this board: their copper (tracks and vias,
/// ends ordered) and their pads' places, as one digest.
pub(crate) fn basis(model: &BoardModel, nets: &BTreeSet<String>) -> String {
    use sha2::{Digest, Sha256};
    let none = BTreeSet::new();
    let map = super::tried_basis(model, nets, &none, &none);
    let text: Vec<String> = map.into_iter().filter(|(k, _)| k != "open" && k != "blocked").map(|(k, v)| format!("{k}={v}")).collect();
    let digest = Sha256::digest(text.join("\n").as_bytes());
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// A rung the pre-check can offer now, with its record.
pub(crate) fn record(model: &BoardModel, kind: &str, nets: &[String], rip: &[String]) -> RungRecord {
    let bn = basis_nets(kind, nets, rip);
    let rip_needed = kind == "neighbours" && rip.iter().any(|n| model.tracks.iter().any(|t| t.seg.net.as_deref() == Some(n.as_str())) || model.vias.iter().any(|v| v.net.as_deref() == Some(n.as_str())));
    RungRecord { kind: kind.to_string(), nets: nets.to_vec(), rip: rip.to_vec(), basis: basis(model, &bn), rip_needed }
}

/// A tried rung and whether its record holds on this board.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tried {
    pub rung: RungRecord,
    pub end_basis: Option<String>,
    pub held: bool,
}

/// An offered rung that has not run yet (or is half way: its rip-up done,
/// its import not).
#[derive(Debug, Clone, Default)]
pub(crate) struct Offered {
    pub rung: RungRecord,
    pub in_progress: bool,
}

/// The ladder memory on this board.
#[derive(Debug, Clone, Default)]
pub(crate) struct Memory {
    pub tried: Vec<Tried>,
    pub offered: Vec<Offered>,
    /// Why a tried record was released (its basis changed).
    pub released: Vec<String>,
}

impl Memory {
    /// A held tried record of `kind` whose group covers `nets` and whose
    /// rip set covers `rip`.
    pub(crate) fn tried_covering(&self, kind: &str, nets: &BTreeSet<String>, rip: &BTreeSet<String>) -> Option<&Tried> {
        self.tried.iter().find(|t| {
            t.held && t.rung.kind == kind && nets.iter().all(|n| t.rung.nets.contains(n)) && rip.iter().all(|n| t.rung.rip.contains(n))
        })
    }

    /// `neighbours:<net>` for every net of a held tried neighbours rung (the
    /// lone advice sends those nets to hand routing).
    pub(crate) fn tried_neighbour_nets(&self) -> BTreeSet<String> {
        self.tried.iter().filter(|t| t.held && t.rung.kind == "neighbours").flat_map(|t| t.rung.nets.iter().map(|n| format!("neighbours:{n}"))).collect()
    }

    pub(crate) fn json(&self) -> Value {
        json!({
            "tried": self.tried.iter().filter(|t| t.held).map(|t| json!({"kind": t.rung.kind, "nets": t.rung.nets, "rip": t.rung.rip})).collect::<Vec<_>>(),
            "offered_not_run": self.offered.iter().map(|o| json!({"kind": o.rung.kind, "nets": o.rung.nets, "rip": o.rung.rip, "in_progress": o.in_progress})).collect::<Vec<_>>(),
            "released": self.released,
        })
    }
}

/// Whether import `imp` ran rung `r`'s job and left it open.
fn ran_and_left_open(r: &RungRecord, imp: &Event) -> bool {
    let job: BTreeSet<&String> = imp.nets.iter().chain(imp.open_nets.iter()).collect();
    r.nets.iter().all(|n| job.contains(n)) && r.nets.iter().any(|n| imp.open_nets.contains(n))
}

/// The ladder memory from the whole route log, judged on `model`.
pub(crate) fn memory(events: &[Event], model: &BoardModel) -> Memory {
    let mut tried: BTreeMap<String, Tried> = BTreeMap::new();
    for (i, e) in events.iter().enumerate() {
        if e.kind != "precheck" {
            continue;
        }
        for r in &e.rungs_offered {
            let k = key(&r.kind, &r.nets, &r.rip);
            // The first import after the offer is the job that ran.
            let Some(ki) = events[i + 1..].iter().position(|x| x.kind == "import").map(|p| i + 1 + p) else { continue };
            let imp = &events[ki];
            if !ran_and_left_open(r, imp) {
                continue;
            }
            // Review M3: a rip set with copper must have been ripped first.
            if r.rip_needed && !events[i + 1..ki].iter().any(|x| x.kind == "rip_up" && x.nets.iter().any(|n| r.rip.contains(n))) {
                continue;
            }
            // The end basis: the first pre-check that saw the import's board.
            let end_basis = events[ki + 1..]
                .iter()
                .find(|x| x.kind == "precheck" && x.board_sha256.is_some() && x.board_sha256 == imp.board_sha256)
                .and_then(|x| x.rung_bases.get(&k).cloned());
            tried.insert(k, Tried { rung: r.clone(), end_basis, held: false });
        }
    }
    let mut released = Vec::new();
    for t in tried.values_mut() {
        let now = basis(model, &basis_nets(&t.rung.kind, &t.rung.nets, &t.rung.rip));
        t.held = now == t.rung.basis || t.end_basis.as_deref() == Some(now.as_str());
        if !t.held {
            released.push(format!(
                "the {} pass of {}{} was run and left them open, but the copper or pad places of {} changed since (a moved part, a pin swap or a hand route on them): the job is another one, so it may run again",
                t.rung.kind,
                t.rung.nets.join(", "),
                if t.rung.rip.is_empty() { String::new() } else { format!(" (rip {})", t.rung.rip.join(", ")) },
                basis_nets(&t.rung.kind, &t.rung.nets, &t.rung.rip).into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    // Offered and not run: the last pre-check that offered rungs.
    let mut offered = Vec::new();
    if let Some(li) = events.iter().rposition(|e| e.kind == "precheck" && !e.rungs_offered.is_empty()) {
        let after = &events[li + 1..];
        let imported_since = after.iter().any(|x| x.kind == "import");
        for r in &events[li].rungs_offered {
            if tried.get(&key(&r.kind, &r.nets, &r.rip)).is_some_and(|t| t.held) {
                continue;
            }
            let in_progress = !imported_since && after.iter().any(|x| x.kind == "rip_up" && x.nets.iter().any(|n| r.rip.contains(n)));
            let now = basis(model, &basis_nets(&r.kind, &r.nets, &r.rip));
            if in_progress || (!imported_since && now == r.basis) {
                offered.push(Offered { rung: r.clone(), in_progress });
            }
        }
    }
    Memory { tried: tried.into_values().collect(), offered, released }
}

/// The nets whose locked copper an import in effect created (review M3b):
/// `lock_routing` locks autorouted copper, so such a lock is not a hand
/// route. A net counts only when the import routed it and either its
/// before-import checkpoint shows the net had no locked copper, or (no
/// checkpoint) the import completed it (it is not among the import's open
/// nets: a net the import left open may carry a hand-route stub). Imports
/// undone by a restore do not count ([`imports_in_effect`]).
pub(crate) fn lock_routing_nets(events: &[Event], board: &std::path::Path, board_sha: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for k in imports_in_effect(events, board_sha) {
        let imp = &events[k];
        let before = imp.checkpoint.as_deref().and_then(|id| crate::tools::board_history::checkpoint_board_text(board, id)).and_then(|t| konnect_sexp::parse_sexp(&t).ok());
        for net in &imp.nets {
            let completed = !imp.open_nets.contains(net);
            let ok = match &before {
                Some(tree) => !crate::tools::pcb_routing::records_from_tree(tree).iter().any(|r| r.locked && &r.net == net),
                None => completed,
            };
            if ok {
                out.insert(net.clone());
            }
        }
    }
    out
}

/// The import events still in effect on the board whose hash is
/// `board_sha`: an import is undone when the board is back in a state the
/// log saw before it (an earlier event's hash, or the import's own
/// `before_sha256`, as Pass 33's `after_import` reads it). When the board's
/// hash is not in the log (an unlogged edit), the last logged state decides.
pub(crate) fn imports_in_effect(events: &[Event], board_sha: &str) -> Vec<usize> {
    let hashed = |h: &str| events.iter().any(|e| e.board_sha256.as_deref() == Some(h) || e.before_sha256.as_deref() == Some(h));
    let current: Option<String> = if hashed(board_sha) { Some(board_sha.to_string()) } else { events.iter().rev().find_map(|e| e.board_sha256.clone()) };
    let Some(h) = current else { return events.iter().enumerate().filter(|(_, e)| e.kind == "import").map(|(i, _)| i).collect() };
    events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == "import")
        .filter(|(k, imp)| {
            // Undone: the board is not the import's own result and is a
            // state from before it.
            let is_result = imp.board_sha256.as_deref() == Some(h.as_str());
            let from_before = events[..*k].iter().any(|e| e.board_sha256.as_deref() == Some(h.as_str())) || imp.before_sha256.as_deref() == Some(h.as_str());
            is_result || !from_before
        })
        .map(|(k, _)| k)
        .collect()
}
