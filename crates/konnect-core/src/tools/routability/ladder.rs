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
//! memory (`routability::tried_basis`, Pass 28 M3). The basis is the copper
//! the router places and removes (tracks, arcs, vias) and the pads' places;
//! zone fills are not in it, so `refill_zones` between an import and the
//! next pre-check (build.py's flow) does not change it. The basis is
//! recorded where the rung started (the first pre-check that offered it for
//! that run; a re-offer half way, after its rip-up, does not replace it:
//! final check N2) and where its import left the board (recorded by
//! `apply_specctra_ses` in the import event itself, `import_end_bases`:
//! final check N1, the first pre-check after the import may see another
//! board hash, or the rip-up and import may have changed the basis). The
//! tried record holds while the board matches any basis of any run of the
//! rung: the end basis going forward, the start basis after a restore. So
//! the record survives repeated pre-checks, unrelated edits (logged or not)
//! and restores; it is released, with the reason, when the basis changes by
//! anything else (a moved part of those nets, a pin swap, a route or a
//! rip-up on them).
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

/// Pass 35: the key of one sample of a rung: [`key`] for the canonical
/// order (seed 0, so logs written before Pass 35 keep their keys), with
/// `|seed=N` for another routing-order sample. A run with seed s is a
/// record of that sample only; it never marks seed t as tried.
pub(crate) fn rung_key(r: &RungRecord) -> String {
    let k = key(&r.kind, &r.nets, &r.rip);
    if r.order_seed == 0 { k } else { format!("{k}|seed={}", r.order_seed) }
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

/// Re-check RN1: the basis of `nets` without the copper of the nets in
/// `rip` (their pads' places are kept). A step's own rip-up changes only
/// that copper; a hand route, a moved part or a pin swap changes the rest.
pub(crate) fn kept_basis(model: &BoardModel, nets: &BTreeSet<String>, rip: &BTreeSet<String>) -> String {
    use sha2::{Digest, Sha256};
    let none = BTreeSet::new();
    let map = super::tried_basis(model, nets, &none, &none);
    let text: Vec<String> = map
        .into_iter()
        .filter(|(k, _)| k != "open" && k != "blocked" && !k.strip_prefix("copper:").is_some_and(|n| rip.contains(n)))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let digest = Sha256::digest(text.join("\n").as_bytes());
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// Pass 35 (chained test `a_resample_that_leaves_other_nets_open_is_not_a_round_to_undo`):
/// the basis of `nets` once the copper of the nets in `rip` is ripped up
/// (their pads stay). A grouped pass of `nets` after that rip-up is the job
/// a tried rung ran when one of its bases is this one: after a plain pass
/// routed /P of {/P, /P2}, ripping /P up to route both again rebuilt the
/// plain rung's own start, and exported the same job a second time.
pub(crate) fn basis_after_rip(model: &BoardModel, nets: &BTreeSet<String>, rip: &BTreeSet<String>) -> String {
    use sha2::{Digest, Sha256};
    let none = BTreeSet::new();
    let empty: String = Sha256::digest(b"").iter().take(8).map(|b| format!("{b:02x}")).collect();
    let map = super::tried_basis(model, nets, &none, &none);
    let text: Vec<String> = map
        .into_iter()
        .filter(|(k, _)| k != "open" && k != "blocked")
        .map(|(k, v)| if k.strip_prefix("copper:").is_some_and(|n| rip.contains(n)) { format!("{k}={empty}") } else { format!("{k}={v}") })
        .collect();
    let digest = Sha256::digest(text.join("\n").as_bytes());
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// Re-check 2 (RN3): per net, its copper items (tracks with their ends in
/// one order, layer and width; vias with place and size; as
/// `routability::tried_basis` writes them), each as a short digest.
pub(crate) fn copper_items(model: &BoardModel, nets: &BTreeSet<String>) -> BTreeMap<String, Vec<String>> {
    use sha2::{Digest, Sha256};
    let q = |v: f64| format!("{:.4}", v);
    let short = |s: String| -> String { Sha256::digest(s.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect() };
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for net in nets {
        let mut items: Vec<String> = model
            .tracks
            .iter()
            .filter(|t| t.seg.net.as_deref() == Some(net.as_str()))
            .map(|t| {
                let (a, b) = ((q(t.seg.a.0), q(t.seg.a.1)), (q(t.seg.b.0), q(t.seg.b.1)));
                let (a, b) = if a <= b { (a, b) } else { (b, a) };
                short(format!("t {} {} {} {} {} {}", t.seg.layer, a.0, a.1, b.0, b.1, q(t.width)))
            })
            .chain(model.vias.iter().filter(|v| v.net.as_deref() == Some(net.as_str())).map(|v| short(format!("v {} {} {}", q(v.at.0), q(v.at.1), q(v.size)))))
            .collect();
        items.sort();
        items.dedup();
        out.insert(net.clone(), items);
    }
    out
}

/// The rip sets a pre-check offers, as one set.
pub(crate) fn rips_of(offered: &[RungRecord]) -> BTreeSet<String> {
    offered.iter().flat_map(|r| r.rip.iter().cloned()).collect()
}

/// Tools that may run inside a ladder step without ending its claim to be
/// "the ladder's own step": they do not touch tracks, vias or pads (the
/// before-import basis check below verifies that anyway).
/// Re-check 2 (RN4): `run_drc` (it may refill zones) and `lock_routing`
/// (lock flags only) belong here too, and the rules and intent writers
/// (they write the project's rules, not board geometry).
const STEP_NEUTRAL_TOOLS: [&str; 9] = ["refill_zones", "save_project", "checkpoint_board", "run_drc", "lock_routing", "apply_design_intent", "apply_fab_rules", "set_design_intent", "add_design_rule"];

/// A rung the pre-check can offer now, with its record.
pub(crate) fn record(model: &BoardModel, kind: &str, nets: &[String], rip: &[String]) -> RungRecord {
    let bn = basis_nets(kind, nets, rip);
    let rip_needed = kind == "neighbours" && rip.iter().any(|n| model.tracks.iter().any(|t| t.seg.net.as_deref() == Some(n.as_str())) || model.vias.iter().any(|v| v.net.as_deref() == Some(n.as_str())));
    RungRecord { kind: kind.to_string(), nets: nets.to_vec(), rip: rip.to_vec(), basis: basis(model, &bn), rip_needed, order_seed: 0 }
}

/// A tried rung and whether its record holds on this board.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tried {
    /// The rung as first offered.
    pub rung: RungRecord,
    /// Every basis the record holds on: each run's start and end basis.
    pub bases: BTreeSet<String>,
    pub held: bool,
    /// Pass 35 review M2: the whole-board sample (its start and
    /// order_seed, [`sample_of`]) the rung ran on; `None` on a board that
    /// descends from no logged whole-board pass.
    pub sample: Option<(String, u64)>,
    /// Review M2: the rest of the job at each run ([`rest_basis`]).
    pub rests: BTreeSet<String>,
    /// The record's own basis holds (`held` also needs the sample, or the
    /// same rest on another sample).
    pub own_held: bool,
}

impl Tried {
    /// Review M2: whether the rung's job on this board, after ripping up
    /// `emptied`, is one this record ran: on its own whole-board sample
    /// (`current`), or on another one with the very same rest of the job.
    pub(crate) fn same_sample_or_rest(&self, model: &BoardModel, current: &Option<(String, u64)>, emptied: &BTreeSet<String>) -> bool {
        self.sample == *current || (!self.rests.is_empty() && self.rests.contains(&rest_basis(model, &basis_nets(&self.rung.kind, &self.rung.nets, &self.rung.rip), emptied)))
    }
}

/// Pass 35 review M2: the whole-board sample the board with hash
/// `board_sha` descends from: the start (`before_sha256`) and order_seed of
/// the last whole-board import still in effect ([`imports_in_effect`]).
/// A grouped rung's job holds every other net's copper as obstacles, and
/// another sample routed those nets otherwise, so a rung run on one sample
/// is another job on the next: its tried record holds only on the sample
/// it ran on (requirement 3: a rung's tried record distinguishes samples).
pub(crate) fn sample_of(events: &[Event], board_sha: &str) -> Option<(String, u64)> {
    imports_in_effect(events, board_sha)
        .into_iter()
        .rev()
        .find(|&k| events[k].job.as_deref() == Some("board") && events[k].before_sha256.is_some())
        .map(|k| (events[k].before_sha256.clone().unwrap_or_default(), events[k].order_seed.unwrap_or(0)))
}

/// Review M2: the rest of a grouped job: the copper (tracks, vias) and pad
/// places of every net not in `own` (the rung's basis nets), with the
/// copper of the nets in `emptied` left out (ripped up first). With the
/// rung's own basis it is the whole job Freerouting sees.
pub(crate) fn rest_basis(model: &BoardModel, own: &BTreeSet<String>, emptied: &BTreeSet<String>) -> String {
    use sha2::{Digest, Sha256};
    let q = |v: f64| format!("{:.4}", v);
    let rest = |n: &Option<String>| n.as_ref().is_none_or(|n| !own.contains(n));
    let copper = |n: &Option<String>| rest(n) && n.as_ref().is_none_or(|n| !emptied.contains(n));
    let mut items: Vec<String> = model
        .tracks
        .iter()
        .filter(|t| copper(&t.seg.net))
        .map(|t| {
            let (a, b) = ((q(t.seg.a.0), q(t.seg.a.1)), (q(t.seg.b.0), q(t.seg.b.1)));
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            format!("t {} {} {} {} {} {} {}", t.seg.net.as_deref().unwrap_or(""), t.seg.layer, a.0, a.1, b.0, b.1, q(t.width))
        })
        .chain(model.vias.iter().filter(|v| copper(&v.net)).map(|v| format!("v {} {} {} {}", v.net.as_deref().unwrap_or(""), q(v.at.0), q(v.at.1), q(v.size))))
        .chain(model.pads.iter().filter(|p| rest(&p.net)).map(|p| format!("p {}.{} {} {} {} {}", p.reference, p.number, q(p.center.0), q(p.center.1), p.layer, p.net.as_deref().unwrap_or(""))))
        .collect();
    items.sort();
    items.dedup();
    let digest = Sha256::digest(items.join("\n").as_bytes());
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// Review M2: for the import event, every rung offered since the previous
/// import, its [`rest_basis`] on `board_before` (the job's own board).
pub(crate) fn import_rest_bases(events: &[Event], board_before: &str) -> BTreeMap<String, String> {
    let window = events.iter().rposition(|e| e.kind == "import").map_or(0, |i| i + 1);
    let rungs: Vec<&RungRecord> = events[window..].iter().filter(|e| e.kind == "precheck").flat_map(|e| e.rungs_offered.iter()).filter(|r| r.kind != "resample").collect();
    if rungs.is_empty() {
        return BTreeMap::new();
    }
    let Ok(tree) = konnect_sexp::parse_sexp(board_before) else { return BTreeMap::new() };
    let model = BoardModel::read_with_intent(&tree, &Default::default());
    let none = BTreeSet::new();
    rungs.into_iter().map(|r| (rung_key(r), rest_basis(&model, &basis_nets(&r.kind, &r.nets, &r.rip), &none))).collect()
}

/// The memory's key of a tried record: the rung's key and its sample.
fn tried_key(r: &RungRecord, sample: &Option<(String, u64)>) -> String {
    match sample {
        Some((start, seed)) => format!("{}@{start}:{seed}", rung_key(r)),
        None => rung_key(r),
    }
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
    /// Pass 35: the whole-board samples this board descends from
    /// ([`board_resample`]); set by the handler, which knows the board.
    pub resample: Option<BoardResample>,
    /// Review M2: the whole-board sample this board is on ([`sample_of`]).
    pub sample: Option<(String, u64)>,
}

/// Pass 35: one whole-board routing-order sample: the seed its job had and
/// the job nets its import left open.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Sample {
    pub order_seed: u64,
    pub open_after: Vec<String>,
}

/// Pass 35: the whole-board passes run from one start state (the board
/// just before their import, `before_sha256`): one job per seed, since
/// Freerouting is deterministic for one job text. A resample is that start
/// again (`checkpoint`, a before-import checkpoint whose board hashes to
/// `start`) with a seed not in `samples`. Its record is the import event
/// itself (job `board`, `before_sha256`, `order_seed`), so a hand edit
/// before the import makes it a sample of another start, never a false
/// "tried" for this one (the RN1–RN4 concern, by construction).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct BoardResample {
    pub start: String,
    pub checkpoint: Option<String>,
    /// Every sample from `start` (the log and its history), in order.
    pub samples: Vec<Sample>,
    /// A resample offered for `start` with this seed whose import has not
    /// run yet, the board being back at `start` (restored).
    pub in_progress: Option<u64>,
    /// The round since the last pre-check was the resample that pre-check
    /// offered (its whole-board import, from `start`, with its seed, and no
    /// import after it). Such a round is a new sample, not a rip-up or
    /// grouped round: comparing its open set with the round before says
    /// nothing (live run 2026-12-03: seed 1 left /ETH_MDIO and /SWCLK open
    /// where the canonical sample plus its plain rung left /PROBE_SWDIO, and
    /// the pre-check advised undoing the sample back to the unrouted start,
    /// then stop_rip_up).
    pub just_sampled: bool,
    /// Review L1: the board is a logged sample start with no resample
    /// offered for it (the caller restored it itself: the build's second
    /// attempt, an AI's own retry). `in_progress` then names the next
    /// unused seed, within the cap (the handler checks it).
    pub at_start: bool,
}

impl BoardResample {
    pub(crate) fn seeds(&self) -> BTreeSet<u64> {
        self.samples.iter().map(|s| s.order_seed).collect()
    }

    /// The smallest seed ≥ 1 no sample from this start has used.
    pub(crate) fn next_seed(&self) -> u64 {
        let used = self.seeds();
        (1..).find(|s| !used.contains(s)).unwrap_or(1)
    }

    /// The sample that left the fewest job nets open (the first on a tie).
    pub(crate) fn best(&self) -> Option<&Sample> {
        self.samples.iter().min_by_key(|s| s.open_after.len())
    }

    pub(crate) fn samples_json(&self) -> Value {
        json!(self.samples.iter().map(|s| json!({"order_seed": s.order_seed, "open_nets_after": s.open_after})).collect::<Vec<_>>())
    }
}

/// Pass 35: the samples of the whole-board start the board descends from,
/// read from the route log (`events`, history included) and judged on the
/// board whose hash is `board_sha`:
/// - **in progress:** the last pre-check offered a `resample` (start, seed)
///   and no import has run since, and the board is that start again (the
///   restore done; `lock_routing` on the restored board changes nothing);
/// - **else:** the last whole-board import still in effect
///   ([`imports_in_effect`]) gives the start; the checkpoint is the newest
///   before-import checkpoint of that start whose board text hashes to it.
///
/// `None` without a whole-board import in effect that logged its start.
pub(crate) fn board_resample(events: &[Event], board_sha: &str, board: &std::path::Path) -> Option<BoardResample> {
    let samples_from = |start: &str| -> Vec<Sample> {
        events
            .iter()
            .filter_map(crate::tools::route_log::sample_history)
            .filter(|h| h.sample_start.as_deref() == Some(start))
            .map(|h| Sample { order_seed: h.order_seed.unwrap_or(0), open_after: h.open_nets })
            .collect()
    };
    // In progress: the offer since the last import, the board at its start.
    let last_import = events.iter().rposition(|e| e.kind == "import");
    let offer = events
        .iter()
        .enumerate()
        .rev()
        .take_while(|(i, _)| last_import.is_none_or(|k| *i > k))
        .find_map(|(_, e)| (e.kind == "precheck").then(|| e.rungs_offered.iter().find(|r| r.kind == "resample")).flatten());
    if let Some(r) = offer.filter(|r| r.basis == board_sha) {
        let samples = samples_from(&r.basis);
        if !samples.iter().any(|s| s.order_seed == r.order_seed) {
            return Some(BoardResample { start: r.basis.clone(), checkpoint: None, samples, in_progress: Some(r.order_seed), just_sampled: false, at_start: false });
        }
    }
    // The newest before-import checkpoint of `start` whose board hashes to it.
    let checkpoint_of = |start: &str| -> Option<String> {
        events
            .iter()
            .rev()
            .filter(|e| e.kind == "import" && e.job.as_deref() == Some("board") && e.before_sha256.as_deref() == Some(start))
            .filter_map(|e| e.checkpoint.clone())
            .find(|id| crate::tools::board_history::checkpoint_board_text(board, id).is_some_and(|text| crate::tools::route_log::sha256_hex(&text) == start))
    };
    // Review L1: back at a sampled start with no offer pending (the
    // caller's own restore): the next unused seed, as in progress, so the
    // advice never leads back to a seed this start has run.
    let here = samples_from(board_sha);
    if !here.is_empty() {
        let mut r = BoardResample { start: board_sha.to_string(), checkpoint: checkpoint_of(board_sha), samples: here, in_progress: None, just_sampled: false, at_start: true };
        r.in_progress = Some(r.next_seed());
        return Some(r);
    }
    let k = imports_in_effect(events, board_sha).into_iter().rev().find(|&k| events[k].job.as_deref() == Some("board") && events[k].before_sha256.is_some())?;
    let start = events[k].before_sha256.clone()?;
    let samples = samples_from(&start);
    let checkpoint = checkpoint_of(&start);
    let last_precheck = events.iter().rposition(|e| e.kind == "precheck");
    let seed = events[k].order_seed.unwrap_or(0);
    let just_sampled = last_precheck.is_some_and(|p| {
        k > p
            && !events[k + 1..].iter().any(|e| e.kind == "import")
            && events[p].rungs_offered.iter().any(|r| r.kind == "resample" && r.basis == start && r.order_seed == seed)
    });
    Some(BoardResample { start, checkpoint, samples, in_progress: None, just_sampled, at_start: false })
}

impl Memory {
    /// A held tried record of `kind` whose group covers `nets` and whose
    /// rip set covers `rip`.
    pub(crate) fn tried_covering(&self, kind: &str, nets: &BTreeSet<String>, rip: &BTreeSet<String>) -> Option<&Tried> {
        self.tried.iter().find(|t| {
            t.held && t.rung.order_seed == 0 && t.rung.kind == kind && nets.iter().all(|n| t.rung.nets.contains(n)) && rip.iter().all(|n| t.rung.rip.contains(n))
        })
    }

    /// Review M2 / agreed row 2 point 6: the ladder is exhausted only on
    /// positive records: there is a plain group and a held record of a
    /// plain rung covering it, and, when the lone group fires, a held
    /// neighbours record covering that rung too. Any other record (another
    /// group's, or one released) does not end it.
    pub(crate) fn exhausted(&self, plain_nets: &BTreeSet<String>, lone_rung: Option<&(BTreeSet<String>, BTreeSet<String>)>) -> bool {
        let plain_tried = !plain_nets.is_empty() && self.tried_covering("plain", plain_nets, &BTreeSet::new()).is_some();
        plain_tried && lone_rung.is_none_or(|(n, r)| self.tried_covering("neighbours", n, r).is_some())
    }

    /// `neighbours:<net>` for every net of a held tried neighbours rung (the
    /// lone advice sends those nets to hand routing).
    pub(crate) fn tried_neighbour_nets(&self) -> BTreeSet<String> {
        self.tried.iter().filter(|t| t.held && t.rung.kind == "neighbours").flat_map(|t| t.rung.nets.iter().map(|n| format!("neighbours:{n}"))).collect()
    }

    pub(crate) fn json(&self) -> Value {
        json!({
            // Final check N4: with `bases`, so a caller without a route
            // log keeps the memory by passing this back (`previous_state`).
            "tried": self.tried.iter().filter(|t| t.held).map(|t| json!({"kind": t.rung.kind, "nets": t.rung.nets, "rip": t.rung.rip, "order_seed": t.rung.order_seed, "bases": t.bases})).collect::<Vec<_>>(),
            "offered_not_run": self.offered.iter().map(|o| json!({"kind": o.rung.kind, "nets": o.rung.nets, "rip": o.rung.rip, "order_seed": o.rung.order_seed, "in_progress": o.in_progress})).collect::<Vec<_>>(),
            "released": self.released,
        })
    }
}

/// Whether import `imp` ran rung `r`'s job and left it open. Pass 35: the
/// job's routing-order sample must be the one the offer named (an import
/// logged before Pass 35 carries none: canonical). A whole-board resample
/// is not a rung run here ([`board_resample`] keeps its record), and
/// neither is any whole-board import (fix round: a grouped rung offered
/// by the pre-check before the whole-board pass was read as run by it,
/// though its job, the group alone, never was).
fn ran_and_left_open(r: &RungRecord, imp: &Event) -> bool {
    let job: BTreeSet<&String> = imp.nets.iter().chain(imp.open_nets.iter()).collect();
    r.kind != "resample" && imp.job.as_deref() != Some("board") && imp.order_seed.unwrap_or(0) == r.order_seed && r.nets.iter().all(|n| job.contains(n)) && r.nets.iter().any(|n| imp.open_nets.contains(n))
}

/// The ladder memory from the whole route log, judged on `model`. With no
/// route log at all (it cannot be written beside the board), from the
/// caller's `previous_state.ladder` instead ([`from_previous`], final check
/// N4); `open` is the board's open nets.
pub(crate) fn memory(events: &[Event], model: &BoardModel, board_sha: &str, previous: Option<&Value>, open: &BTreeSet<String>) -> Memory {
    let mut tried: BTreeMap<String, Tried> = BTreeMap::new();
    // Review M2: the whole-board sample this board is on.
    let current_sample = sample_of(events, board_sha);
    // Each import ends a window: the events since the previous import. An
    // offer in the window is a run of that rung when the import ran its job
    // (the first import after the offer is the job that ran).
    let mut window = 0usize;
    for (ki, imp) in events.iter().enumerate() {
        if imp.kind != "import" {
            continue;
        }
        let earlier: Vec<String> = tried.keys().cloned().collect();
        // Review M2: the whole-board sample this import ran on.
        let sample = sample_of(&events[..=ki], imp.board_sha256.as_deref().unwrap_or(""));
        for i in window..ki {
            for r in events[i].rungs_offered.iter().filter(|_| events[i].kind == "precheck") {
                if !ran_and_left_open(r, imp) {
                    continue;
                }
                // Review M3: a rip set with copper must have been ripped first.
                if r.rip_needed && !events[i + 1..ki].iter().any(|x| x.kind == "rip_up" && x.nets.iter().any(|n| r.rip.contains(n))) {
                    continue;
                }
                let k = rung_key(r);
                // Final check N1: the end basis as the import recorded it on
                // the board it left. An import logged without it (before
                // this fix, or the board after it could not be read): the
                // first pre-check that saw the import's exact board.
                let end_basis = imp.rung_end_bases.get(&k).cloned().or_else(|| {
                    events[ki + 1..]
                        .iter()
                        .find(|x| x.kind == "precheck" && x.board_sha256.is_some() && x.board_sha256 == imp.board_sha256)
                        .and_then(|x| x.rung_bases.get(&k).cloned())
                });
                // Final check N2: every offer of every run adds its basis;
                // none replaces another (a re-offer half way, after the
                // rip-up, saw the ripped board; the run's start must stay).
                let t = tried.entry(tried_key(r, &sample)).or_insert_with(|| Tried { rung: r.clone(), sample: sample.clone(), ..Tried::default() });
                t.bases.insert(r.basis.clone());
                t.bases.extend(end_basis);
                t.rests.extend(imp.rung_rest_bases.get(&k).cloned());
            }
        }
        // Final check N1 (chain f6): a later rung's own run (its rip-up and
        // import) changes the copper of nets an earlier tried rung shares.
        // That is the ladder's own step, not "a moved part, a pin swap or a
        // hand route" (agreed 2026-11-28 row 2 point 4): a record that held
        // where the step started keeps holding on the board it left.
        // Otherwise two rungs sharing nets release each other in turn, and
        // with a router whose result varies per run the ladder never stops.
        // Re-check RN1: only for the step's own changes. Between the offer
        // and the import every logged event must be a pre-check, the step's
        // own rip-up (of its offered rip sets) or a tool that leaves tracks,
        // vias and pads alone; and on the board just before the import the
        // rung's basis, less the rip sets' copper, must equal its value at
        // the offer (an unlogged hand edit shows there). A hand route, a
        // moved part or a pin swap made while the step runs releases the
        // record as it would after the import.
        if let Some(p) = (window..ki).find(|&p| events[p].kind == "precheck" && !events[p].rungs_offered.is_empty()) {
            let rips = rips_of(&events[p].rungs_offered);
            let own_step = events[p + 1..ki].iter().all(|x| match x.kind.as_str() {
                // Pass 35: an export only reads the board.
                "precheck" | "export" => true,
                "rip_up" => x.nets.iter().all(|n| rips.contains(n)),
                "tool" => x.tool.as_deref().is_some_and(|t| STEP_NEUTRAL_TOOLS.contains(&t)),
                _ => false,
            });
            // Re-check 2 (RN3): a rip-up only removes copper, so on the board
            // before the import each rip net's copper must be a subset of
            // its copper at the offer. New copper there (a GUI hand route the
            // rip-up kept) is a hand edit inside the step. Missing records
            // (older logs) count as an edit.
            let grown: BTreeSet<&String> = rips
                .iter()
                .filter(|n| {
                    let at_offer: BTreeSet<&String> = events[p].rip_copper.get(*n).into_iter().flatten().collect();
                    match imp.rip_copper.get(*n) {
                        Some(before) => before.iter().any(|i| !at_offer.contains(i)),
                        None => true,
                    }
                })
                .collect();
            for mk in earlier.iter().filter(|_| own_step) {
                let Some(t) = tried.get_mut(mk).filter(|t| t.sample == sample) else { continue };
                let k = &rung_key(&t.rung);
                let Some(end) = imp.rung_end_bases.get(k) else { continue };
                if basis_nets(&t.rung.kind, &t.rung.nets, &t.rung.rip).iter().any(|n| grown.contains(n)) {
                    continue;
                }
                let untouched = matches!((events[p].rung_kept_bases.get(k), imp.rung_before_bases.get(k)), (Some(a), Some(b)) if a == b);
                if untouched && events[p].rung_bases.get(k).is_some_and(|b| t.bases.contains(b)) {
                    t.bases.insert(end.clone());
                }
            }
        }
        window = ki + 1;
    }
    if events.is_empty() {
        if let Some(prev) = previous {
            from_previous(&mut tried, model, prev, open);
        }
    }
    // A ladder step half way (a rung offered since the last import, its
    // rip-up done, its import not): the same rule, before the import. A
    // record that held where the step started is not released by the
    // step's own rip-up (final check N2: no false "changed" reason).
    let step_start = (window..events.len()).find(|&p| events[p].kind == "precheck" && !events[p].rungs_offered.is_empty()).filter(|&p| {
        let rips: BTreeSet<&String> = events[p..].iter().filter(|e| e.kind == "precheck").flat_map(|e| e.rungs_offered.iter()).flat_map(|r| r.rip.iter()).collect();
        events[p + 1..].iter().any(|x| x.kind == "rip_up" && x.nets.iter().any(|n| rips.contains(n)))
    });
    let mut released = Vec::new();
    let mut other_sample = 0usize;
    for t in tried.values_mut() {
        let k = &rung_key(&t.rung);
        let now = basis(model, &basis_nets(&t.rung.kind, &t.rung.nets, &t.rung.rip));
        // A caller's own record without a basis is taken as given (as
        // `previous_state.tried` without `tried_basis`, Pass 28).
        t.own_held = t.bases.is_empty() || t.bases.contains(&now) || step_start.is_some_and(|p| events[p].rung_bases.get(k).is_some_and(|b| t.bases.contains(b)));
        // Review M2: a record of another whole-board sample is another job,
        // unless the rest of the job is the very same.
        t.held = t.own_held && t.same_sample_or_rest(model, &current_sample, &BTreeSet::new());
        if t.own_held && !t.held {
            other_sample += 1;
            continue;
        }
        if !t.held {
            released.push(format!(
                "the {} pass of {}{} was run and left them open, but the copper or pad places of {} changed since (a moved part, a pin swap, a route or a rip-up on them): the job is another one, so it may run again",
                t.rung.kind,
                t.rung.nets.join(", "),
                if t.rung.rip.is_empty() { String::new() } else { format!(" (rip {})", t.rung.rip.join(", ")) },
                basis_nets(&t.rung.kind, &t.rung.nets, &t.rung.rip).into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if other_sample > 0 {
        released.push(format!(
            "{other_sample} tried record(s) of grouped passes run on another whole-board sample (another start or order_seed) do not hold on this one: every other net's copper differs, so each rung is another job here"
        ));
    }
    // Offered and not run: the last pre-check that offered rungs.
    let mut offered = Vec::new();
    if let Some(li) = events.iter().rposition(|e| e.kind == "precheck" && !e.rungs_offered.is_empty()) {
        let after = &events[li + 1..];
        let imported_since = after.iter().any(|x| x.kind == "import");
        // The run's window: since the last import before that pre-check.
        let window = events[..li].iter().rposition(|x| x.kind == "import").map_or(0, |p| p + 1);
        for r in &events[li].rungs_offered {
            let k = rung_key(r);
            if tried.values().any(|t| t.held && rung_key(&t.rung) == k) {
                continue;
            }
            // Half way: its rip-up ran after the run's first offer (a
            // repeated pre-check after the rip-up keeps it in progress).
            let first = (window..=li).find(|&j| events[j].kind == "precheck" && events[j].rungs_offered.iter().any(|x| rung_key(x) == k)).unwrap_or(li);
            let in_progress = !imported_since && events[first + 1..].iter().any(|x| x.kind == "rip_up" && x.nets.iter().any(|n| r.rip.contains(n)));
            let now = basis(model, &basis_nets(&r.kind, &r.nets, &r.rip));
            if in_progress || (!imported_since && now == r.basis) {
                offered.push(Offered { rung: r.clone(), in_progress });
            }
        }
    }
    Memory { tried: tried.into_values().collect(), offered, released, resample: None, sample: current_sample }
}

/// Final check N4: a caller without a route log keeps the ladder memory by
/// passing the last reply's `rip_up_state` back as `previous_state` (the
/// log-note says so). Its `ladder.tried` (each with the `bases` the reply
/// gave) is kept; its `ladder.offered`, the rungs that call offered with
/// their basis, counts as run only when the caller says it ran it with
/// `rerouted: true` (re-check RN2: the reply carries no `rerouted`, so an
/// unchanged echo after a plain re-check must not mark a rung that never
/// ran as tried; the safe error is one repeated offer, not a false
/// `tiebreak_exhausted`), and when the rung's nets are still open: tried
/// from its basis and ending on this board. Read only when the route log
/// has no event: a log is the record.
fn from_previous(tried: &mut BTreeMap<String, Tried>, model: &BoardModel, prev: &Value, open: &BTreeSet<String>) {
    let strings = |v: &Value| -> Vec<String> {
        let mut out: Vec<String> = v.as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
        out.sort();
        out.dedup();
        out
    };
    let rung = |v: &Value| -> Option<RungRecord> {
        let kind = v["kind"].as_str().filter(|k| matches!(*k, "plain" | "neighbours"))?.to_string();
        let nets = strings(&v["nets"]);
        (!nets.is_empty()).then(|| RungRecord { rip: strings(&v["rip"]), nets, kind, basis: v["basis"].as_str().unwrap_or("").to_string(), rip_needed: false, order_seed: v["order_seed"].as_u64().unwrap_or(0) })
    };
    let ladder = &prev["ladder"];
    for v in ladder["tried"].as_array().into_iter().flatten() {
        let Some(r) = rung(v) else { continue };
        let t = tried.entry(rung_key(&r)).or_insert_with(|| Tried { rung: r.clone(), ..Tried::default() });
        t.bases.extend(strings(&v["bases"]));
    }
    if prev["rerouted"].as_bool() != Some(true) {
        return;
    }
    for v in ladder["offered"].as_array().into_iter().flatten() {
        let Some(r) = rung(v) else { continue };
        if r.basis.is_empty() || !r.nets.iter().any(|n| open.contains(n)) {
            continue;
        }
        let now = basis(model, &basis_nets(&r.kind, &r.nets, &r.rip));
        let t = tried.entry(rung_key(&r)).or_insert_with(|| Tried { rung: r.clone(), ..Tried::default() });
        t.bases.insert(r.basis.clone());
        t.bases.insert(now);
    }
}

/// Final check N1: for the import event, every rung the log knows (each
/// one a pre-check offered; key → basis) on `board_after`, the board the
/// import left. `apply_specctra_ses` records it; only there is the end
/// basis known for sure. The rungs of earlier runs are in it too, so a
/// record can follow the ladder's own later steps (`memory`).
pub(crate) fn import_end_bases(events: &[Event], board_after: &str) -> BTreeMap<String, String> {
    let rungs: Vec<&RungRecord> = events.iter().filter(|e| e.kind == "precheck").flat_map(|e| e.rungs_offered.iter()).filter(|r| r.kind != "resample").collect();
    if rungs.is_empty() {
        return BTreeMap::new();
    }
    let Ok(tree) = konnect_sexp::parse_sexp(board_after) else { return BTreeMap::new() };
    // Tracks, vias and pads do not depend on the design intent (it decides
    // plane exceptions only).
    let model = BoardModel::read_with_intent(&tree, &Default::default());
    rungs.into_iter().map(|r| (rung_key(r), basis(&model, &basis_nets(&r.kind, &r.nets, &r.rip)))).collect()
}

/// Re-check RN1: for the import event, every rung the log knows, its
/// [`kept_basis`] on `board_before` (the board just before the import, as
/// its before-import checkpoint holds it) with the rip sets of the step's
/// offering pre-check (the first one since the previous import that
/// offered rungs). Empty when there is no such pre-check.
/// Re-check 2 (RN3): for the import event, the copper items of the step's
/// rip nets (its offering pre-check's rip sets) on the board before it.
pub(crate) fn import_rip_copper(events: &[Event], board_before: &str) -> BTreeMap<String, Vec<String>> {
    let window = events.iter().rposition(|e| e.kind == "import").map_or(0, |i| i + 1);
    let Some(p) = events[window..].iter().find(|e| e.kind == "precheck" && !e.rungs_offered.is_empty()) else { return BTreeMap::new() };
    let rips = rips_of(&p.rungs_offered);
    let Ok(tree) = konnect_sexp::parse_sexp(board_before) else { return BTreeMap::new() };
    copper_items(&BoardModel::read_with_intent(&tree, &Default::default()), &rips)
}

pub(crate) fn import_before_bases(events: &[Event], board_before: &str) -> BTreeMap<String, String> {
    let window = events.iter().rposition(|e| e.kind == "import").map_or(0, |i| i + 1);
    let Some(p) = events[window..].iter().find(|e| e.kind == "precheck" && !e.rungs_offered.is_empty()) else { return BTreeMap::new() };
    let rips = rips_of(&p.rungs_offered);
    let rungs: Vec<&RungRecord> = events.iter().filter(|e| e.kind == "precheck").flat_map(|e| e.rungs_offered.iter()).filter(|r| r.kind != "resample").collect();
    let Ok(tree) = konnect_sexp::parse_sexp(board_before) else { return BTreeMap::new() };
    let model = BoardModel::read_with_intent(&tree, &Default::default());
    rungs.into_iter().map(|r| (rung_key(r), kept_basis(&model, &basis_nets(&r.kind, &r.nets, &r.rip), &rips))).collect()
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
