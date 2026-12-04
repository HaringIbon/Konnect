//! The pin-assignment optimiser (Pass 29).
//!
//! 1. **Candidates from a cheap proxy**: Huang et al.'s fitness, normalised
//!    airwire length plus airwire crossings (`huang-2026-crossing-aware-pin-assignment`,
//!    eq. 25), with airwires blocked on every layer by existing copper
//!    weighted above both (the pre-check's first routing metric). It is
//!    recomputed only for the nets a move touches. Per `gpio` /
//!    `connector` group: a Hungarian assignment on the separable part (the
//!    wirelength of each net at each pad; `wikipedia-hungarian-algorithm`),
//!    then steepest-descent pairwise swaps on the full proxy (Altium's
//!    iterative optimiser, `altium-pin-pair-part-swapping`), from both the
//!    current and the Hungarian start; the best single swaps too. Per
//!    `peripheral` / `esd_channels` group: every allowed configuration.
//! 2. **Ranking from a re-check**: each shortlisted candidate is applied to
//!    the board model (pad nets, and the copper on swapped pads ripped as
//!    `apply_pin_swaps` would rip it) and `routability::analyse` runs on it
//!    with spanning-tree airwires; the baseline is the same code on the
//!    unchanged model. A candidate is kept only when its verified metrics
//!    are strictly better (see [`Metrics::better_than`]).

use super::groups::{Config, Domain};
use super::PadKey;
use crate::tools::routability::crossings::{airwire_crossings, Airwire};
use crate::tools::routability::geom::{point_segment_distance, proper_intersection};
use crate::tools::routability::{self, BoardModel, NetRules, Options};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Pad → its new net (`None`: free), only pads whose net changes.
pub(crate) type Changes = BTreeMap<PadKey, Option<String>>;

/// Copper connected to a pad on the pad's own net, walked through tracks and
/// vias and stopped at other pads (they keep their copper).
#[derive(Debug, Clone, Default)]
pub(crate) struct Cluster {
    pub tracks: BTreeSet<usize>,
    pub vias: BTreeSet<usize>,
    pub locked: bool,
}

impl Cluster {
    pub(crate) fn is_empty(&self) -> bool {
        self.tracks.is_empty() && self.vias.is_empty()
    }
}

fn pad_index(model: &BoardModel, key: &PadKey) -> Option<usize> {
    model.pads.iter().position(|p| p.reference == key.0 && p.number == key.1)
}

/// The copper attached to pad `pi` (see [`Cluster`]).
pub(crate) fn attached_copper(model: &BoardModel, pi: usize) -> Cluster {
    let pad = &model.pads[pi];
    let mut out = Cluster::default();
    let Some(net) = pad.net.as_deref() else { return out };
    let on_pad = |p: &crate::tools::fanout::CopperPad, layer: &str, at: (f64, f64), reach: f64| {
        (!p.smd || p.layer == layer) && (crate::tools::fanout::point_in_polygon(at, &p.outline) || crate::tools::fanout::polygon_distance(&[at, at, at], &p.outline) <= reach)
    };
    let others: Vec<&crate::tools::fanout::CopperPad> = model.pads.iter().enumerate().filter(|(i, p)| *i != pi && p.net.as_deref() == Some(net)).map(|(_, p)| p).collect();
    // An end inside another pad of the net is not walked through.
    let at_other_pad = |layer: &str, at: (f64, f64)| others.iter().any(|p| on_pad(p, layer, at, 1e-3));
    let tracks: Vec<usize> = (0..model.tracks.len()).filter(|&i| model.tracks[i].seg.net.as_deref() == Some(net)).collect();
    let vias: Vec<usize> = (0..model.vias.len()).filter(|&i| model.vias[i].net.as_deref() == Some(net)).collect();
    let mut frontier: Vec<(bool, usize)> = Vec::new();
    for &t in &tracks {
        let seg = &model.tracks[t].seg;
        if [seg.a, seg.b].iter().any(|&e| on_pad(pad, &seg.layer, e, model.tracks[t].width / 2.0)) {
            out.tracks.insert(t);
            frontier.push((true, t));
        }
    }
    for &v in &vias {
        if crate::tools::fanout::point_in_polygon(model.vias[v].at, &pad.outline) {
            out.vias.insert(v);
            frontier.push((false, v));
        }
    }
    while let Some((is_track, i)) = frontier.pop() {
        if is_track {
            let t = &model.tracks[i];
            let ends: Vec<(f64, f64)> = [t.seg.a, t.seg.b].into_iter().filter(|&e| !at_other_pad(&t.seg.layer, e) && !on_pad(pad, &t.seg.layer, e, t.width / 2.0)).collect();
            for &u in &tracks {
                if out.tracks.contains(&u) {
                    continue;
                }
                let o = &model.tracks[u];
                if o.seg.layer != t.seg.layer {
                    continue;
                }
                let reach = t.width.max(o.width) / 2.0 + 1e-3;
                let touches = ends.iter().any(|&e| point_segment_distance(e, o.seg.a, o.seg.b) <= reach)
                    || [o.seg.a, o.seg.b].iter().any(|&e| !at_other_pad(&o.seg.layer, e) && point_segment_distance(e, t.seg.a, t.seg.b) <= reach);
                if touches {
                    out.tracks.insert(u);
                    frontier.push((true, u));
                }
            }
            for &v in &vias {
                if !out.vias.contains(&v) && ends.iter().any(|&e| (e.0 - model.vias[v].at.0).hypot(e.1 - model.vias[v].at.1) <= model.vias[v].size / 2.0 + 1e-3) {
                    out.vias.insert(v);
                    frontier.push((false, v));
                }
            }
        } else {
            let at = model.vias[i].at;
            let r = model.vias[i].size / 2.0 + 1e-3;
            for &u in &tracks {
                let o = &model.tracks[u];
                if !out.tracks.contains(&u) && [o.seg.a, o.seg.b].iter().any(|&e| (e.0 - at.0).hypot(e.1 - at.1) <= r) {
                    out.tracks.insert(u);
                    frontier.push((true, u));
                }
            }
        }
    }
    out.locked = out.tracks.iter().any(|&t| model.tracks[t].locked) || out.vias.iter().any(|&v| model.vias[v].locked);
    out
}

/// The routing layers the advisory metrics use (as `analyse`).
fn routing_layers(model: &BoardModel) -> Vec<String> {
    let planes = routability::planes(model);
    model
        .copper
        .iter()
        .filter(|(n, k)| (k == "signal" || k == "mixed") && !planes.layers.contains(n) && !planes.ambiguous.contains(n))
        .map(|(n, _)| n.clone())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Score {
    pub blocked: usize,
    /// Nets routed before and open after (ripped copper, a moved pad).
    pub reopened: usize,
    pub crossings: usize,
    pub length: f64,
}

/// The incremental proxy (Huang's eq. 25 plus the blocked count).
pub(crate) struct Proxy<'m> {
    model: &'m BoardModel,
    layers: Vec<String>,
    excluded: BTreeSet<String>,
    base: Vec<Airwire>,
    base_by_net: BTreeMap<String, Vec<usize>>,
    partners: Vec<Vec<usize>>,
    total_cross: usize,
    /// Per base airwire, per layer: the track indices crossing it.
    blockers: Vec<Vec<Vec<usize>>>,
    pub clusters: BTreeMap<PadKey, Cluster>,
    mean_len: f64,
    pub base_score: Score,
    /// Pads may lose their copper (apply's `attached_copper: "rip_up"`).
    pub allow_rip_up: bool,
}

impl<'m> Proxy<'m> {
    pub(crate) fn new(model: &'m BoardModel, pads: &BTreeSet<PadKey>, allow_rip_up: bool) -> Self {
        let layers = routing_layers(model);
        let excluded: BTreeSet<String> = routability::planes(model).nets.keys().cloned().collect();
        let base: Vec<Airwire> = routability::mst_airwires(model).into_iter().filter(|w| !excluded.contains(&w.net)).collect();
        let mut base_by_net: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, w) in base.iter().enumerate() {
            base_by_net.entry(w.net.clone()).or_default().push(i);
        }
        let crossings = airwire_crossings(&base);
        let mut partners = vec![Vec::new(); base.len()];
        for c in &crossings {
            partners[c.i].push(c.j);
            partners[c.j].push(c.i);
        }
        let blockers: Vec<Vec<Vec<usize>>> = base.iter().map(|w| blockers_of(model, &layers, w, &BTreeSet::new())).collect();
        let blocked = blockers.iter().filter(|b| !b.is_empty() && b.iter().all(|l| !l.is_empty())).count();
        let length: f64 = base.iter().map(Airwire::length).sum();
        let mean_len = if base.is_empty() { 1.0 } else { (length / base.len() as f64).max(0.5) };
        let clusters = pads.iter().filter_map(|k| pad_index(model, k).map(|i| (k.clone(), attached_copper(model, i)))).collect();
        let total_cross = crossings.len();
        Self { model, layers, excluded, base, base_by_net, partners, total_cross, blockers, clusters, mean_len, base_score: Score { blocked, reopened: 0, crossings: total_cross, length }, allow_rip_up }
    }

    pub(crate) fn value(&self, s: &Score) -> f64 {
        100.0 * (s.blocked + s.reopened) as f64 + 10.0 * s.crossings as f64 + s.length / self.mean_len
    }

    /// The copper ripped by `changes`, or `None` when a change is impossible
    /// (locked copper, or copper while rip-up is not allowed).
    pub(crate) fn rips(&self, changes: &Changes) -> Option<super::Rips> {
        let mut tracks = BTreeSet::new();
        let mut vias = BTreeSet::new();
        for key in changes.keys() {
            let Some(c) = self.clusters.get(key) else { continue };
            if c.is_empty() {
                continue;
            }
            if c.locked || !self.allow_rip_up {
                return None;
            }
            tracks.extend(c.tracks.iter().copied());
            vias.extend(c.vias.iter().copied());
        }
        Some((tracks, vias))
    }

    /// The proxy score of the board with `changes` applied.
    pub(crate) fn score(&self, changes: &Changes) -> Option<Score> {
        let (rip_t, rip_v) = self.rips(changes)?;
        let m = self.model;
        let mut affected: BTreeSet<String> = BTreeSet::new();
        for (key, new) in changes {
            if let Some(i) = pad_index(m, key) {
                affected.extend(m.pads[i].net.clone());
            }
            affected.extend(new.clone());
        }
        affected.extend(rip_t.iter().filter_map(|&t| m.tracks[t].seg.net.clone()));
        affected.extend(rip_v.iter().filter_map(|&v| m.vias[v].net.clone()));
        affected.retain(|n| !self.excluded.contains(n));
        // New airwires of the affected nets.
        let new_net = |p: &crate::tools::fanout::CopperPad| -> Option<String> {
            match changes.get(&(p.reference.clone(), p.number.clone())) {
                Some(n) => n.clone(),
                None => p.net.clone(),
            }
        };
        let mut fresh: Vec<Airwire> = Vec::new();
        for net in &affected {
            let pads: Vec<&crate::tools::fanout::CopperPad> = m.pads.iter().filter(|p| new_net(p).as_deref() == Some(net.as_str())).collect();
            let tracks: Vec<&routability::TrackItem> = m.tracks.iter().enumerate().filter(|(i, t)| !rip_t.contains(i) && t.seg.net.as_deref() == Some(net.as_str())).map(|(_, t)| t).collect();
            let vias: Vec<&routability::ViaItem> = m.vias.iter().enumerate().filter(|(i, v)| !rip_v.contains(i) && v.net.as_deref() == Some(net.as_str())).map(|(_, v)| v).collect();
            fresh.extend(routability::net_mst_airwires(net, &pads, &tracks, &vias));
        }
        let gone: BTreeSet<usize> = affected.iter().flat_map(|n| self.base_by_net.get(n).cloned().unwrap_or_default()).collect();
        // Crossings: base pairs among the kept airwires, plus pairs with new ones.
        let mut touching = 0usize;
        let mut both = 0usize;
        for &i in &gone {
            for &j in &self.partners[i] {
                touching += 1;
                if gone.contains(&j) {
                    both += 1;
                }
            }
        }
        let removed_pairs = touching - both / 2;
        let mut crossings = self.total_cross - removed_pairs;
        for (a, w) in fresh.iter().enumerate() {
            for (j, o) in self.base.iter().enumerate() {
                if !gone.contains(&j) && o.net != w.net && proper_intersection(w.a.at, w.b.at, o.a.at, o.b.at).is_some() {
                    crossings += 1;
                }
            }
            for o in &fresh[a + 1..] {
                if o.net != w.net && proper_intersection(w.a.at, w.b.at, o.a.at, o.b.at).is_some() {
                    crossings += 1;
                }
            }
        }
        // Blocked on every layer: kept airwires lose ripped blockers.
        let mut blocked = 0usize;
        for (j, b) in self.blockers.iter().enumerate() {
            if !gone.contains(&j) && !b.is_empty() && b.iter().all(|l| l.iter().any(|t| !rip_t.contains(t))) {
                blocked += 1;
            }
        }
        for w in &fresh {
            let b = blockers_of(m, &self.layers, w, &rip_t);
            if !b.is_empty() && b.iter().all(|l| !l.is_empty()) {
                blocked += 1;
            }
        }
        let length = self.base.iter().enumerate().filter(|(j, _)| !gone.contains(j)).map(|(_, w)| w.length()).sum::<f64>() + fresh.iter().map(Airwire::length).sum::<f64>();
        let fresh_nets: BTreeSet<&String> = fresh.iter().map(|w| &w.net).collect();
        let reopened = fresh_nets.iter().filter(|n| !self.base_by_net.contains_key(n.as_str())).count();
        Some(Score { blocked, reopened, crossings, length })
    }
}

fn blockers_of(model: &BoardModel, layers: &[String], w: &Airwire, ripped: &BTreeSet<usize>) -> Vec<Vec<usize>> {
    layers
        .iter()
        .map(|layer| {
            model
                .tracks
                .iter()
                .enumerate()
                .filter(|(i, t)| !ripped.contains(i) && &t.seg.layer == layer && t.seg.net.as_deref() != Some(w.net.as_str()))
                .filter(|(_, t)| proper_intersection(w.a.at, w.b.at, t.seg.a, t.seg.b).is_some())
                .map(|(i, _)| i)
                .collect()
        })
        .collect()
}

// ─── Candidates ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    /// `swap`, `move`, `reassignment`, `remap`, `channels`, `combined`.
    pub kind: String,
    pub changes: Changes,
    /// Pad → the group that allows its change.
    pub group_of: BTreeMap<PadKey, String>,
    pub proxy: f64,
}

/// The changes `config` makes relative to the domain's current state.
fn config_changes(d: &Domain, config: &Config) -> Changes {
    config.iter().filter(|(pad, net)| d.current.get(*pad) != Some(net)).map(|(pad, net)| (d.key(pad), net.clone())).collect()
}

fn candidate(kind: &str, d: &Domain, changes: Changes, proxy: f64) -> Candidate {
    let group_of = changes.keys().map(|k| (k.clone(), d.group.id.clone())).collect();
    Candidate { kind: kind.into(), changes, group_of, proxy }
}

/// The Hungarian method (Kuhn–Munkres, O(n²m)): rows ≤ columns, returns the
/// column of each row minimising the total cost.
pub(crate) fn hungarian(cost: &[Vec<f64>]) -> Vec<usize> {
    let n = cost.len();
    if n == 0 {
        return Vec::new();
    }
    let m = cost[0].len();
    let inf = f64::INFINITY;
    let (mut u, mut v) = (vec![0.0; n + 1], vec![0.0; m + 1]);
    let (mut p, mut way) = (vec![0usize; m + 1], vec![0usize; m + 1]);
    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0;
        let mut minv = vec![inf; m + 1];
        let mut used = vec![false; m + 1];
        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = inf;
            let mut j1 = 0;
            for j in 1..=m {
                if !used[j] {
                    let cur = cost[i0 - 1][j - 1] - u[i0] - v[j];
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }
            for j in 0..=m {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }
        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }
    let mut out = vec![0; n];
    for j in 1..=m {
        if p[j] > 0 {
            out[p[j] - 1] = j - 1;
        }
    }
    out
}

/// The wirelength part of the cost: how far pad `pad` lies from the rest of
/// net `net` (its other pads, and its copper not attached to the group's
/// pads).
fn wire_cost(model: &BoardModel, d: &Domain, proxy: &Proxy, net: &str, pad: &str) -> f64 {
    let Some(pi) = pad_index(model, &d.key(pad)) else { return f64::INFINITY };
    let at = model.pads[pi].center;
    let group_pads: BTreeSet<PadKey> = d.current.keys().map(|p| d.key(p)).collect();
    let ripped: BTreeSet<usize> = group_pads.iter().filter_map(|k| proxy.clusters.get(k)).flat_map(|c| c.tracks.iter().copied()).collect();
    let mut anchors: Vec<(f64, f64)> = model
        .pads
        .iter()
        .filter(|p| p.net.as_deref() == Some(net) && !group_pads.contains(&(p.reference.clone(), p.number.clone())))
        .map(|p| p.center)
        .collect();
    anchors.extend(model.tracks.iter().enumerate().filter(|(i, t)| !ripped.contains(i) && t.seg.net.as_deref() == Some(net)).flat_map(|(_, t)| [t.seg.a, t.seg.b]));
    anchors.iter().map(|a| (a.0 - at.0).hypot(a.1 - at.1)).fold(f64::INFINITY, f64::min).min(1e6)
}

/// Candidates for one `gpio` / `connector` domain.
fn pad_group_candidates(model: &BoardModel, d: &Domain, proxy: &Proxy, out: &mut Vec<Candidate>) {
    let pads: Vec<String> = d.current.keys().cloned().collect();
    let to_changes = |state: &Config| -> Changes { config_changes(d, state) };
    let eval = |state: &Config| -> Option<f64> { proxy.score(&to_changes(state)).map(|s| proxy.value(&s)) };
    let base_value = proxy.value(&proxy.base_score);
    // Single moves: every pair with at least one net.
    let mut singles: Vec<(f64, Config)> = Vec::new();
    for i in 0..pads.len() {
        for j in i + 1..pads.len() {
            let (a, b) = (&d.current[&pads[i]], &d.current[&pads[j]]);
            if a.is_none() && b.is_none() {
                continue;
            }
            let mut s = d.current.clone();
            s.insert(pads[i].clone(), b.clone());
            s.insert(pads[j].clone(), a.clone());
            if !d.admits_config(&s) {
                continue;
            }
            if let Some(v) = eval(&s) {
                singles.push((v, s));
            }
        }
    }
    singles.sort_by(|x, y| x.0.total_cmp(&y.0));
    for (v, s) in singles.iter().filter(|(v, _)| *v < base_value - 1e-9).take(4) {
        let changes = to_changes(s);
        let kind = if changes.values().any(Option::is_none) { "move" } else { "swap" };
        out.push(candidate(kind, d, changes, *v));
    }
    // Steepest descent from the current state and from the Hungarian one.
    let descend = |start: Config| -> (f64, Config) {
        let mut state = start;
        let Some(mut value) = eval(&state) else { return (f64::INFINITY, state) };
        for _ in 0..40 {
            let mut best: Option<(f64, Config)> = None;
            for i in 0..pads.len() {
                for j in i + 1..pads.len() {
                    let (a, b) = (state[&pads[i]].clone(), state[&pads[j]].clone());
                    if a.is_none() && b.is_none() {
                        continue;
                    }
                    let mut s = state.clone();
                    s.insert(pads[i].clone(), b);
                    s.insert(pads[j].clone(), a);
                    if !d.admits_config(&s) {
                        continue;
                    }
                    if let Some(v) = eval(&s) {
                        if v < value - 1e-9 && best.as_ref().is_none_or(|(bv, _)| v < *bv) {
                            best = Some((v, s));
                        }
                    }
                }
            }
            match best {
                Some((v, s)) => {
                    value = v;
                    state = s;
                }
                None => break,
            }
        }
        (value, state)
    };
    let (v, s) = descend(d.current.clone());
    if v < base_value - 1e-9 {
        out.push(candidate("reassignment", d, to_changes(&s), v));
    }
    // Hungarian start on the wirelength part.
    let nets: Vec<String> = d.current.values().flatten().cloned().collect();
    if !nets.is_empty() && pads.len() >= nets.len() {
        let cost: Vec<Vec<f64>> = nets.iter().map(|n| pads.iter().map(|p| if d.admits(n, p) { wire_cost(model, d, proxy, n, p) } else { 1e9 }).collect()).collect();
        let assign = hungarian(&cost);
        let mut start: Config = pads.iter().map(|p| (p.clone(), None)).collect();
        for (n, &col) in nets.iter().zip(&assign) {
            start.insert(pads[col].clone(), Some(n.clone()));
        }
        if d.admits_config(&start) {
            let (v, s) = descend(start);
            if v < base_value - 1e-9 {
                out.push(candidate("reassignment", d, to_changes(&s), v));
            }
        }
    }
}

/// Candidates for a `peripheral` or `esd_channels` domain: every config.
fn config_candidates(d: &Domain, proxy: &Proxy, out: &mut Vec<Candidate>) {
    let base_value = proxy.value(&proxy.base_score);
    let mut scored: Vec<(f64, Changes)> = d
        .configs
        .iter()
        .map(|c| config_changes(d, c))
        .filter(|c| !c.is_empty())
        .filter_map(|c| proxy.score(&c).map(|s| (proxy.value(&s), c)))
        .filter(|(v, _)| *v < base_value - 1e-9)
        .collect();
    scored.sort_by(|a, b| a.0.total_cmp(&b.0));
    let kind = if d.group.kind == "peripheral" { "remap" } else { "channels" };
    for (v, c) in scored.into_iter().take(3) {
        out.push(candidate(kind, d, c, v));
    }
}

/// Whether a candidate repeats a tried swap (review M2, re-review Low): it
/// carries half or more of the moves (`pad = net`) of one swap undone from
/// this state. Measured against the undone swap, the experiment that failed:
/// its J5 half (14 of 28 moves) is half of it and is dropped, a whole small
/// undone swap inside a large candidate is dropped too, and a 2-move swap
/// that shares one move with a 28-move undone swap is a new experiment.
pub(crate) fn repeats_tried(changes: &Changes, tried: &BTreeSet<String>) -> bool {
    let mine: BTreeSet<String> = swap_key(changes).split(';').map(str::to_string).collect();
    tried.iter().any(|t| {
        let theirs: BTreeSet<&str> = t.split(';').filter(|m| !m.is_empty()).collect();
        let shared = mine.iter().filter(|m| theirs.contains(m.as_str())).count();
        shared > 0 && 2 * shared >= theirs.len()
    })
}

/// Every candidate the proxy prefers to the current board, best first,
/// deduplicated, without those that repeat a tried swap (counted); plus the
/// best of each group combined when several groups have one.
pub(crate) fn candidates(model: &BoardModel, domains: &[Domain], proxy: &Proxy, tried: &BTreeSet<String>) -> (Vec<Candidate>, usize) {
    let mut out: Vec<Candidate> = Vec::new();
    for d in domains.iter().filter(|d| d.error.is_none()) {
        match d.group.kind.as_str() {
            "gpio" | "connector" => pad_group_candidates(model, d, proxy, &mut out),
            _ => config_candidates(d, proxy, &mut out),
        }
    }
    // Combined: the best candidate of each group, when their pads are disjoint.
    let mut best_per_group: BTreeMap<String, &Candidate> = BTreeMap::new();
    for c in &out {
        let g = c.group_of.values().next().cloned().unwrap_or_default();
        if best_per_group.get(&g).is_none_or(|b| c.proxy < b.proxy) {
            best_per_group.insert(g, c);
        }
    }
    if best_per_group.len() > 1 {
        let mut changes = Changes::new();
        let mut group_of = BTreeMap::new();
        let mut disjoint = true;
        for c in best_per_group.values() {
            for (k, v) in &c.changes {
                disjoint &= changes.insert(k.clone(), v.clone()).is_none();
            }
            group_of.extend(c.group_of.clone());
        }
        if disjoint {
            if let Some(s) = proxy.score(&changes) {
                out.push(Candidate { kind: "combined".into(), proxy: proxy.value(&s), changes, group_of });
            }
        }
    }
    out.sort_by(|a, b| a.proxy.total_cmp(&b.proxy));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    out.retain(|c| seen.insert(swap_key(&c.changes)));
    let before = out.len();
    out.retain(|c| !repeats_tried(&c.changes, tried));
    let dropped = before - out.len();
    (out, dropped)
}

/// The canonical key of a set of changes (`REF.PAD=net;…`, a free pad as
/// `REF.PAD=`), as the route log remembers applied swaps.
pub(crate) fn swap_key(changes: &Changes) -> String {
    changes.iter().map(|((r, p), n)| format!("{r}.{p}={}", n.as_deref().unwrap_or(""))).collect::<Vec<_>>().join(";")
}

// ─── Verification ───────────────────────────────────────────────────────────

/// The pre-check's own metrics for one board state.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Metrics {
    pub verdict: String,
    pub doomed: usize,
    pub blocked: usize,
    pub blocked_nets: BTreeSet<String>,
    pub escape_reasons: usize,
    pub crossings: usize,
    pub vias: usize,
    pub length_mm: f64,
    pub open_nets: BTreeSet<String>,
    pub airwires: usize,
}

impl Metrics {
    fn from(report: &Value, demand: &[Airwire]) -> Self {
        let reasons = report["reasons"].as_array().cloned().unwrap_or_default();
        let strings = |v: &Value| -> BTreeSet<String> { v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default() };
        Self {
            verdict: report["verdict"].as_str().unwrap_or("").to_string(),
            doomed: reasons.iter().filter(|r| r["level"] == "doomed").count(),
            blocked: report["crossings"]["crossing_existing_copper_on_every_layer"].as_u64().unwrap_or(0) as usize,
            blocked_nets: strings(&report["rip_up_state"]["blocked_nets"]),
            escape_reasons: reasons.iter().filter(|r| r["metric"] == "escape").count(),
            crossings: report["crossings"]["crossings"].as_u64().unwrap_or(0) as usize,
            vias: report["crossings"]["vias_estimate"].as_u64().unwrap_or(0) as usize,
            length_mm: demand.iter().map(Airwire::length).sum(),
            open_nets: strings(&report["airwires"]["demand_net_names"]),
            airwires: report["airwires"]["demand"].as_u64().unwrap_or(0) as usize,
        }
    }

    /// Nets open here that were routed (not open) in `base`: a swap that
    /// rips copper or moves a routed net's pad reopens them, and each must
    /// be routed again, so each weighs as much as a blocked airwire.
    pub(crate) fn reopened(&self, base: &Metrics) -> BTreeSet<String> {
        self.open_nets.difference(&base.open_nets).cloned().collect()
    }

    /// The ranking key against `base`: (doomed reasons, airwires blocked on
    /// every layer + reopened nets, escape reasons, crossings, vias
    /// estimate, airwire length).
    pub(crate) fn key(&self, base: &Metrics) -> (usize, usize, usize, usize, usize, i64) {
        (self.doomed, self.blocked + self.reopened(base).len(), self.escape_reasons, self.crossings, self.vias, (self.length_mm * 10.0).round() as i64)
    }

    /// Lexicographically better on [`Metrics::key`], and not worse on its
    /// first two terms.
    pub(crate) fn better_than(&self, base: &Metrics) -> bool {
        let (mine, theirs) = (self.key(base), base.key(base));
        mine.0 <= theirs.0 && mine.1 <= theirs.1 && mine < theirs
    }

    pub(crate) fn json(&self) -> Value {
        json!({
            "verdict": self.verdict,
            "doomed_reasons": self.doomed,
            "blocked_everywhere": self.blocked,
            "escape_reasons": self.escape_reasons,
            "crossings": self.crossings,
            "vias_estimate": self.vias,
            "airwire_length_mm": (self.length_mm * 10.0).round() / 10.0,
            "open_nets": self.open_nets.len(),
            "airwires": self.airwires,
        })
    }

    /// `{metric: [before, after, delta]}` for the response.
    pub(crate) fn deltas(&self, base: &Metrics) -> Value {
        let row = |a: f64, b: f64| json!([a, b, ((b - a) * 10.0).round() / 10.0]);
        json!({
            "blocked_everywhere": row(base.blocked as f64, self.blocked as f64),
            "crossings": row(base.crossings as f64, self.crossings as f64),
            "vias_estimate": row(base.vias as f64, self.vias as f64),
            "escape_reasons": row(base.escape_reasons as f64, self.escape_reasons as f64),
            "doomed_reasons": row(base.doomed as f64, self.doomed as f64),
            "airwire_length_mm": row((base.length_mm * 10.0).round() / 10.0, (self.length_mm * 10.0).round() / 10.0),
            "open_nets": row(base.open_nets.len() as f64, self.open_nets.len() as f64),
            "reopened_nets": self.reopened(base),
        })
    }
}

/// Run the pre-check's analysis on the model with `changes` applied (pad
/// nets; the ripped copper removed), then put the model back.
pub(crate) fn verify(model: &mut BoardModel, rules: &NetRules, changes: &Changes, rips: &super::Rips, placeholder: &dyn Fn(&PadKey) -> String) -> Result<Metrics, String> {
    let saved_pads: Vec<(usize, Option<String>)> = changes
        .iter()
        .filter_map(|(k, n)| {
            let i = pad_index(model, k)?;
            let old = model.pads[i].net.clone();
            model.pads[i].net = Some(n.clone().unwrap_or_else(|| placeholder(k)));
            Some((i, old))
        })
        .collect();
    let tracks = std::mem::take(&mut model.tracks);
    let vias = std::mem::take(&mut model.vias);
    model.tracks = tracks.iter().enumerate().filter(|(i, _)| !rips.0.contains(i)).map(|(_, t)| t.clone()).collect();
    model.vias = vias.iter().enumerate().filter(|(i, _)| !rips.1.contains(i)).map(|(_, v)| v.clone()).collect();
    let result = metrics_of(model, rules);
    model.tracks = tracks;
    model.vias = vias;
    for (i, old) in saved_pads {
        model.pads[i].net = old;
    }
    result
}

/// The metrics of the model as it is (spanning-tree airwires).
pub(crate) fn metrics_of(model: &BoardModel, rules: &NetRules) -> Result<Metrics, String> {
    let airwires = routability::mst_airwires(model);
    let options = Options { signal_layers: None, cell_mm: 1.0, efficiency: routability::DEFAULT_LAYOUT_EFFICIENCY, efficiency_given: false, kicad_airwires: false, verbose: false, previous: None, power_nets: Default::default(), lock_routing_nets: Default::default(), ladder: Default::default(), replayed: Default::default() };
    let report = routability::analyse(model, rules, &airwires, None, &options)?;
    let planes = routability::planes(model);
    let demand: Vec<Airwire> = airwires.into_iter().filter(|w| !planes.nets.contains_key(&w.net)).collect();
    Ok(Metrics::from(&report, &demand))
}
