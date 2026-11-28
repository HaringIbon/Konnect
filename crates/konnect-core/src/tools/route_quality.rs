//! Routing quality and post-route cleanup (Pass 31, board-run item #18).
//!
//! Freerouting's copper on the finished boards zig-zags: short jogs between
//! turns, back-tracks, acute joints. `route_quality` measures that per net with
//! locations; `tidy_plan` proposes local replacements (a straight or one-45°
//! run) for the defects on unlocked, non-pair copper. Every proposal is
//! checked by KiCad's DRC before anything is written (`tidy_routes`).
//!
//! Sources (docdb): TI SCAA082A §2.5 (`ti-scaa082-hs-layout`): a corner
//! raises capacitance and changes impedance; avoid right-angle bends, use
//! two 45° corners. TI SPRAAR7J §3.11 (`ti-spraar7j`): keep bends looser than
//! 135° on fast signals. An acute joint (interior under 90°) is sharper than
//! the right angle both advise against; KiCad 10 checks the same with its
//! `track_angle` and `track_segment_length` constraints
//! (`kicad-10-doc-pcbnew-advanced`, `kicad-10-0-8-drc-track-angle`). The
//! replacement run is never longer than the jogged one.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

use konnect_sexp::SexpNode;

/// Segments shorter than this between two turns are jogs.
pub(crate) const JOG_MM: f64 = 0.5;

#[derive(Debug, Clone)]
pub(crate) struct Seg {
    pub uuid: String,
    pub net: String,
    pub layer: String,
    pub width: f64,
    pub a: (f64, f64),
    pub b: (f64, f64),
    pub locked: bool,
}

type Node = (String, i64, i64);

fn key(layer: &str, p: (f64, f64)) -> Node {
    (layer.to_string(), (p.0 * 1000.0).round() as i64, (p.1 * 1000.0).round() as i64)
}

fn child<'a>(node: &'a SexpNode, head: &str) -> Option<&'a SexpNode> {
    node.children().and_then(|c| c.iter().find(|n| n.head() == Some(head)))
}

fn atom(node: &SexpNode, i: usize) -> Option<&str> {
    node.children().and_then(|c| c.get(i)).and_then(|v| v.as_str())
}

fn point(node: &SexpNode, head: &str) -> Option<(f64, f64)> {
    let n = child(node, head)?;
    Some((atom(n, 1)?.parse().ok()?, atom(n, 2)?.parse().ok()?))
}

/// Every straight track of the board with its KIID and lock state.
pub(crate) fn segments(tree: &SexpNode) -> Vec<Seg> {
    tree.children()
        .unwrap_or(&[])
        .iter()
        .filter(|n| n.head() == Some("segment"))
        .filter_map(|n| {
            Some(Seg {
                uuid: child(n, "uuid").and_then(|u| atom(u, 1))?.to_string(),
                net: child(n, "net").and_then(|u| atom(u, 1)).unwrap_or("").to_string(),
                layer: child(n, "layer").and_then(|u| atom(u, 1))?.to_string(),
                width: child(n, "width").and_then(|u| atom(u, 1))?.parse().ok()?,
                a: point(n, "start")?,
                b: point(n, "end")?,
                locked: child(n, "locked").is_some_and(|l| atom(l, 1) != Some("no")) || n.children().is_some_and(|c| c.iter().any(|x| x.as_str() == Some("locked"))),
            })
        })
        .collect()
}

/// Nodes where a chain must stop: vias (every copper layer), pads (an end
/// inside a pad outline of the same layer), arcs' ends.
fn pinned_nodes(tree: &SexpNode, segs: &[Seg]) -> BTreeSet<Node> {
    let mut pinned = BTreeSet::new();
    let layers: BTreeSet<&str> = segs.iter().map(|s| s.layer.as_str()).collect();
    for item in tree.children().unwrap_or(&[]) {
        match item.head() {
            Some("via") => {
                if let Some(p) = point(item, "at") {
                    for layer in &layers {
                        pinned.insert(key(layer, p));
                    }
                }
            }
            Some("arc") => {
                let layer = child(item, "layer").and_then(|u| atom(u, 1)).unwrap_or("");
                for head in ["start", "end"] {
                    if let Some(p) = point(item, head) {
                        pinned.insert(key(layer, p));
                    }
                }
            }
            _ => {}
        }
    }
    let pads = crate::tools::fanout::copper_pads(tree);
    for s in segs {
        for p in [s.a, s.b] {
            if pads.iter().any(|pad| (!pad.smd || pad.layer == s.layer) && crate::tools::fanout::point_in_polygon(p, &pad.outline)) {
                pinned.insert(key(&s.layer, p));
            }
        }
    }
    pinned
}

/// A run of segments through unpinned degree-2 nodes, same net, layer and
/// width: its points in order and its segments' KIIDs.
#[derive(Debug, Clone)]
pub(crate) struct Chain {
    pub net: String,
    pub layer: String,
    pub width: f64,
    pub points: Vec<(f64, f64)>,
    pub uuids: Vec<String>,
    pub locked: bool,
}

pub(crate) fn chains(tree: &SexpNode) -> Vec<Chain> {
    let segs = segments(tree);
    let pinned = pinned_nodes(tree, &segs);
    // Node → segments touching it (index, end 0/1).
    let mut at: BTreeMap<(String, Node), Vec<(usize, usize)>> = BTreeMap::new();
    for (i, s) in segs.iter().enumerate() {
        at.entry((s.net.clone(), key(&s.layer, s.a))).or_default().push((i, 0));
        at.entry((s.net.clone(), key(&s.layer, s.b))).or_default().push((i, 1));
    }
    let interior = |net: &str, n: &Node, w: f64, locked: bool| -> Option<[(usize, usize); 2]> {
        if pinned.contains(n) {
            return None;
        }
        let list = at.get(&(net.to_string(), n.clone()))?;
        if list.len() != 2 {
            return None;
        }
        let (s0, s1) = (&segs[list[0].0], &segs[list[1].0]);
        if (s0.width - w).abs() > 1e-6 || (s1.width - w).abs() > 1e-6 || s0.locked != locked || s1.locked != locked || list[0].0 == list[1].0 {
            return None;
        }
        Some([list[0], list[1]])
    };
    let mut used = vec![false; segs.len()];
    let mut out = Vec::new();
    for start in 0..segs.len() {
        if used[start] {
            continue;
        }
        let s = &segs[start];
        // Walk back to a chain end, then forward.
        let (mut idx, mut end) = (start, 0usize);
        let mut guard = 0;
        loop {
            let p = if end == 0 { segs[idx].a } else { segs[idx].b };
            let node = key(&s.layer, p);
            match interior(&s.net, &node, s.width, s.locked) {
                Some(pair) if guard < segs.len() => {
                    let other = if pair[0].0 == idx { pair[1] } else { pair[0] };
                    idx = other.0;
                    end = 1 - other.1;
                    guard += 1;
                    if idx == start {
                        break;
                    }
                }
                _ => break,
            }
        }
        // `idx` with its `end` side is a chain end; walk forward from it.
        let first = if end == 0 { segs[idx].a } else { segs[idx].b };
        let mut points = vec![first];
        let mut uuids = Vec::new();
        let (mut cur, mut from_end) = (idx, end);
        loop {
            if used[cur] {
                break;
            }
            used[cur] = true;
            uuids.push(segs[cur].uuid.clone());
            let next_point = if from_end == 0 { segs[cur].b } else { segs[cur].a };
            points.push(next_point);
            let node = key(&s.layer, next_point);
            match interior(&s.net, &node, s.width, s.locked) {
                Some(pair) => {
                    let other = if pair[0].0 == cur { pair[1] } else { pair[0] };
                    cur = other.0;
                    from_end = other.1;
                }
                None => break,
            }
        }
        out.push(Chain { net: s.net.clone(), layer: s.layer.clone(), width: s.width, points, uuids, locked: s.locked });
    }
    out
}

fn dir(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l = dx.hypot(dy).max(1e-12);
    (dx / l, dy / l)
}

/// The turn at `b` going a → b → c, degrees (0 = straight on, 180 = back).
pub(crate) fn turn(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    let (u, v) = (dir(a, b), dir(b, c));
    (u.0 * v.0 + u.1 * v.1).clamp(-1.0, 1.0).acos().to_degrees()
}

fn len(a: (f64, f64), b: (f64, f64)) -> f64 {
    (b.0 - a.0).hypot(b.1 - a.1)
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Defects of one chain, with locations.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChainDefects {
    pub short_jogs: Vec<(f64, f64)>,
    pub acute: Vec<(f64, f64, f64)>,
    pub back_tracks: Vec<(f64, f64)>,
}

pub(crate) fn defects(c: &Chain) -> ChainDefects {
    let mut d = ChainDefects::default();
    let p = &c.points;
    let turns: Vec<f64> = (1..p.len().saturating_sub(1)).map(|i| turn(p[i - 1], p[i], p[i + 1])).collect();
    for i in 1..p.len().saturating_sub(1) {
        let t = turns[i - 1];
        if t > 150.0 {
            d.back_tracks.push(p[i]);
        } else if t > 90.0 + 1e-6 {
            d.acute.push((p[i].0, p[i].1, r3(180.0 - t)));
        }
    }
    // A short segment with turns of opposite hand at its two ends: a zig-zag
    // or a staircase step (review M2). Two turns of the same hand are a
    // chamfered corner (two 45° bends, TI SCAA082A §2.5), not a jog; a pad
    // escape at a chain end is not one either.
    for i in 0..p.len().saturating_sub(1) {
        if is_jog(p, i) {
            d.short_jogs.push(((p[i].0 + p[i + 1].0) / 2.0, (p[i].1 + p[i + 1].1) / 2.0));
        }
    }
    d
}

/// The signed turn at `b` (positive left, negative right), degrees.
fn signed_turn(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    let (u, v) = (dir(a, b), dir(b, c));
    let t = turn(a, b, c);
    if u.0 * v.1 - u.1 * v.0 < 0.0 { -t } else { t }
}

/// Segment `i` (points i → i+1) is a jog: shorter than JOG_MM, between two
/// interior turns of opposite hand.
pub(crate) fn is_jog(p: &[(f64, f64)], i: usize) -> bool {
    if i == 0 || i + 2 >= p.len() || len(p[i], p[i + 1]) >= JOG_MM {
        return false;
    }
    let (before, after) = (signed_turn(p[i - 1], p[i], p[i + 1]), signed_turn(p[i], p[i + 1], p[i + 2]));
    before.abs() > 1.0 && after.abs() > 1.0 && before.signum() != after.signum()
}

/// The quality report: per net segments, length, jogs, acute joints,
/// back-tracks and the worst detour ratio (chain length over end distance),
/// worst first, each with locations.
/// Turns at nodes where exactly two same-net segments meet but a chain
/// stops (a pad or via there): a reversal into a pad and back is a
/// back-track too, an acute corner on a pad still an acute joint. Report only.
fn pinned_turns(tree: &SexpNode) -> BTreeMap<String, ChainDefects> {
    let segs = segments(tree);
    let mut at: BTreeMap<(String, Node), Vec<(usize, usize)>> = BTreeMap::new();
    for (i, s) in segs.iter().enumerate() {
        at.entry((s.net.clone(), key(&s.layer, s.a))).or_default().push((i, 0));
        at.entry((s.net.clone(), key(&s.layer, s.b))).or_default().push((i, 1));
    }
    let pinned = pinned_nodes(tree, &segs);
    let mut out: BTreeMap<String, ChainDefects> = BTreeMap::new();
    for ((net, node), list) in &at {
        if list.len() != 2 || !pinned.contains(node) || list[0].0 == list[1].0 {
            continue;
        }
        let far = |(i, e): (usize, usize)| if e == 0 { segs[i].b } else { segs[i].a };
        let here = |(i, e): (usize, usize)| if e == 0 { segs[i].a } else { segs[i].b };
        let (a, b, c) = (far(list[0]), here(list[0]), far(list[1]));
        let t = turn(a, b, c);
        let d = out.entry(net.clone()).or_default();
        if t > 150.0 {
            d.back_tracks.push(b);
        } else if t > 90.0 + 1e-6 {
            d.acute.push((b.0, b.1, r3(180.0 - t)));
        }
    }
    out
}

pub(crate) fn route_quality(tree: &SexpNode, limit: usize) -> Value {
    let all = chains(tree);
    let mut pinned = pinned_turns(tree);
    let mut by_net: BTreeMap<String, Vec<&Chain>> = BTreeMap::new();
    for c in &all {
        by_net.entry(c.net.clone()).or_default().push(c);
    }
    let mut rows = Vec::new();
    let (mut jogs, mut acute, mut backs) = (0, 0, 0);
    for (net, cs) in &by_net {
        let mut d = pinned.remove(net).unwrap_or_default();
        let (mut segs, mut length, mut detour, mut locked) = (0usize, 0.0f64, 1.0f64, true);
        for c in cs {
            let x = defects(c);
            d.short_jogs.extend(x.short_jogs);
            d.acute.extend(x.acute);
            d.back_tracks.extend(x.back_tracks);
            segs += c.points.len() - 1;
            let l: f64 = c.points.windows(2).map(|w| len(w[0], w[1])).sum();
            length += l;
            let span = len(c.points[0], *c.points.last().unwrap());
            if span > 0.5 {
                detour = detour.max(l / span);
            }
            locked &= c.locked;
        }
        jogs += d.short_jogs.len();
        acute += d.acute.len();
        backs += d.back_tracks.len();
        let score = d.short_jogs.len() + 2 * d.acute.len() + 2 * d.back_tracks.len();
        rows.push((score, json!({
            "net": net,
            "segments": segs,
            "length_mm": r3(length),
            "short_jogs": d.short_jogs.len(),
            "acute_joints": d.acute.len(),
            "back_tracks": d.back_tracks.len(),
            "worst_detour_ratio": r3(detour),
            "locked": locked,
            "at": {
                "short_jogs": d.short_jogs.iter().take(6).map(|p| json!([r3(p.0), r3(p.1)])).collect::<Vec<_>>(),
                "acute_joints": d.acute.iter().take(6).map(|p| json!({"x": r3(p.0), "y": r3(p.1), "interior_deg": p.2})).collect::<Vec<_>>(),
                "back_tracks": d.back_tracks.iter().take(6).map(|p| json!([r3(p.0), r3(p.1)])).collect::<Vec<_>>(),
            }
        })));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1["net"].as_str().cmp(&b.1["net"].as_str())));
    let flagged: Vec<Value> = rows.iter().filter(|r| r.0 > 0).take(limit).map(|r| r.1.clone()).collect();
    json!({
        "segments": all.iter().map(|c| c.points.len() - 1).sum::<usize>(),
        "short_jogs": jogs,
        "acute_joints": acute,
        "back_tracks": backs,
        "nets_flagged": rows.iter().filter(|r| r.0 > 0).count(),
        "nets": flagged,
        "definitions": format!("short jog: a segment under {JOG_MM} mm between two turns of opposite hand (a zig-zag or staircase step; a chamfered corner, two turns the same way, is not one; a pin escape at a chain end is not one); acute joint: interior angle under 90°; back-track: a turn over 150°; detour ratio: chain length over its end-to-end distance"),
    })
}

fn octilinear(a: (f64, f64), b: (f64, f64)) -> bool {
    let (dx, dy) = ((b.0 - a.0).abs(), (b.1 - a.1).abs());
    dx < 1e-4 || dy < 1e-4 || (dx - dy).abs() < 1e-4
}

/// Paths from `a` to `b`: straight when octilinear, else the two one-bend
/// runs and four two-bend runs of the same length.
fn candidates(a: (f64, f64), b: (f64, f64)) -> Vec<Vec<(f64, f64)>> {
    if octilinear(a, b) {
        return vec![vec![a, b]];
    }
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let m = dx.abs().min(dy.abs());
    let diag = (m * dx.signum(), m * dy.signum());
    let mut out = vec![vec![a, (a.0 + diag.0, a.1 + diag.1), b], vec![a, (b.0 - diag.0, b.1 - diag.1), b]];
    // Two-bend runs of the same octilinear length (review #18 follow-up): the
    // straight leg split round a middle diagonal, or the diagonal split round
    // a middle straight leg, so a route can pass between obstacles the
    // one-bend runs hit.
    let straight = (dx - diag.0, dy - diag.1);
    for t in [0.25, 0.5, 0.75] {
        let p1 = (a.0 + straight.0 * t, a.1 + straight.1 * t);
        let p2 = (p1.0 + diag.0, p1.1 + diag.1);
        out.push(vec![a, p1, p2, b]);
    }
    let half = (diag.0 / 2.0, diag.1 / 2.0);
    let q1 = (a.0 + half.0, a.1 + half.1);
    out.push(vec![a, q1, (q1.0 + straight.0, q1.1 + straight.1), b]);
    out
}

fn path_len(p: &[(f64, f64)]) -> f64 {
    p.windows(2).map(|w| len(w[0], w[1])).sum()
}

/// The defect windows of a chain on its original points, left to right and
/// not overlapping: (start index, end index, replacement paths in order of
/// preference). Each replacement is no longer than the run it replaces and
/// makes no turn over 90° with the neighbouring segments; it has fewer
/// corners, or (for an acute or reversed turn) no more.
pub(crate) fn chain_windows(c: &Chain) -> Vec<(usize, usize, Vec<Vec<(f64, f64)>>)> {
    let p = &c.points;
    let n = p.len();
    let mut out = Vec::new();
    if n < 3 {
        return out;
    }
    let turns: Vec<f64> = (1..n - 1).map(|i| turn(p[i - 1], p[i], p[i + 1])).collect();
    let t_at = |i: usize| if i >= 1 && i + 1 < n { turns[i - 1] } else { 0.0 };
    let mut i = 1;
    while i + 1 < n {
        let bad_turn = t_at(i) > 90.0 + 1e-6;
        let jog = is_jog(p, i);
        if !(bad_turn || jog) {
            i += 1;
            continue;
        }
        let s = i - 1;
        let mut e = if jog { i + 2 } else { i + 1 };
        while e + 1 < n && is_jog(p, e - 1) {
            e += 1;
        }
        let e = e.min(n - 1);
        let old = &p[s..=e];
        let mut cands: Vec<Vec<(f64, f64)>> = candidates(p[s], p[e])
            .into_iter()
            .filter(|cand| path_len(cand) <= path_len(old) + 1e-6 && (cand.len() < old.len() || (bad_turn && cand.len() <= old.len())))
            .filter(|cand| {
                let before_ok = s == 0 || turn(p[s - 1], cand[0], cand[1]) <= 90.0 + 1e-6;
                let after_ok = e + 1 >= n || turn(cand[cand.len() - 2], cand[cand.len() - 1], p[e + 1]) <= 90.0 + 1e-6;
                before_ok && after_ok
            })
            .collect();
        cands.sort_by(|a, b| a.len().cmp(&b.len()).then(path_len(a).partial_cmp(&path_len(b)).unwrap_or(std::cmp::Ordering::Equal)));
        if !cands.is_empty() {
            out.push((s, e, cands));
            i = e + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// The least copper clearance of a path of `width` to other nets' pads and
/// tracks on its layer, sampled every 0.02 mm.
fn pad_clearance(path: &[(f64, f64)], width: f64, layer: &str, net: &str, pads: &[crate::tools::fanout::CopperPad], tracks: &[Seg], vias: &[(String, (f64, f64), f64)]) -> f64 {
    let near: Vec<&crate::tools::fanout::CopperPad> = pads.iter().filter(|p| p.net.as_deref() != Some(net) && (!p.smd || p.layer == layer)).collect();
    let others: Vec<&Seg> = tracks.iter().filter(|t| t.net != net && t.layer == layer).collect();
    let mut best = f64::INFINITY;
    for w in path.windows(2) {
        let l = len(w[0], w[1]);
        let n = ((l / 0.02).ceil() as usize).clamp(1, 5000);
        for k in 0..=n {
            let t = k as f64 / n as f64;
            let q = (w[0].0 + t * (w[1].0 - w[0].0), w[0].1 + t * (w[1].1 - w[0].1));
            for pad in &near {
                if (pad.center.0 - q.0).abs() > 3.0 || (pad.center.1 - q.1).abs() > 3.0 {
                    continue;
                }
                let d = if crate::tools::fanout::point_in_polygon(q, &pad.outline) { 0.0 } else {
                    let m = pad.outline.len();
                    (0..m).map(|i| seg_point_distance(q, pad.outline[i], pad.outline[(i + 1) % m])).fold(f64::INFINITY, f64::min)
                };
                best = best.min(d - width / 2.0);
            }
            for (vnet, at, size) in vias {
                if vnet != net && (at.0 - q.0).abs() < 3.0 && (at.1 - q.1).abs() < 3.0 {
                    best = best.min(len(*at, q) - size / 2.0 - width / 2.0);
                }
            }
            for t in &others {
                if (t.a.0.min(t.b.0) - q.0) > 3.0 || (q.0 - t.a.0.max(t.b.0)) > 3.0 || (t.a.1.min(t.b.1) - q.1) > 3.0 || (q.1 - t.a.1.max(t.b.1)) > 3.0 {
                    continue;
                }
                best = best.min(seg_point_distance(q, t.a, t.b) - t.width / 2.0 - width / 2.0);
            }
        }
    }
    best
}

fn seg_point_distance(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

/// One chain's tidied points, or `None` when nothing improves. A defect
/// window (an acute or reversed turn, or a run of short jogs) is replaced by
/// the straight or one-45° path between its ends when that path is no
/// longer, has fewer corners, and makes no turn over 90° with its neighbours.
#[cfg(test)]
pub(crate) fn tidy_chain(c: &Chain) -> Option<Vec<(f64, f64)>> {
    let mut p = c.points.clone();
    let mut changed = false;
    for _round in 0..4 {
        let mut edited = false;
        let n = p.len();
        if n < 3 {
            break;
        }
        let turns: Vec<f64> = (1..n - 1).map(|i| turn(p[i - 1], p[i], p[i + 1])).collect();
        let t_at = |i: usize| if i >= 1 && i + 1 < n { turns[i - 1] } else { 0.0 };
        // Windows [s, e] over point indices.
        let mut i = 1;
        while i + 1 < n {
            let bad_turn = t_at(i) > 90.0 + 1e-6;
            let jog = is_jog(&p, i);
            if !(bad_turn || jog) {
                i += 1;
                continue;
            }
            let s = i - 1;
            let mut e = if jog { i + 2 } else { i + 1 };
            // Extend over a staircase of further short jogs.
            while e + 1 < n && is_jog(&p, e - 1) {
                e += 1;
            }
            let e = e.min(n - 1);
            let old = &p[s..=e];
            let best = candidates(p[s], p[e])
                .into_iter()
                .filter(|cand| path_len(cand) <= path_len(old) + 1e-6 && (cand.len() < old.len() || (bad_turn && cand.len() <= old.len())))
                .filter(|cand| {
                    let before_ok = s == 0 || turn(p[s - 1], cand[0], cand[1]) <= 90.0 + 1e-6;
                    let after_ok = e + 1 >= n || turn(cand[cand.len() - 2], cand[cand.len() - 1], p[e + 1]) <= 90.0 + 1e-6;
                    before_ok && after_ok
                })
                .min_by(|a, b| a.len().cmp(&b.len()).then(path_len(a).partial_cmp(&path_len(b)).unwrap_or(std::cmp::Ordering::Equal)));
            if let Some(best) = best {
                let mut next = p[..s].to_vec();
                next.extend(best);
                next.extend_from_slice(&p[e + 1..]);
                p = next;
                edited = true;
                changed = true;
                break;
            }
            i += 1;
        }
        // Merge collinear points.
        let mut merged: Vec<(f64, f64)> = Vec::with_capacity(p.len());
        for &q in &p {
            merged.push(q);
            while merged.len() >= 3 {
                let k = merged.len();
                if turn(merged[k - 3], merged[k - 2], merged[k - 1]) < 0.01 || len(merged[k - 3], merged[k - 2]) < 1e-6 {
                    merged.remove(k - 2);
                } else {
                    break;
                }
            }
        }
        if merged.len() != p.len() {
            changed = true;
        }
        p = merged;
        if !edited {
            break;
        }
    }
    let score = |pts: &[(f64, f64)]| {
        let d = defects(&Chain { points: pts.to_vec(), ..c.clone() });
        d.short_jogs.len() + 2 * d.acute.len() + 2 * d.back_tracks.len()
    };
    (changed && (p.len() < c.points.len() || score(&p) < score(&c.points)) && score(&p) <= score(&c.points)).then_some(p)
}

/// Same-net, same-layer collinear segments that overlap: one lies back over
/// the other (a spur into a junction). The one wholly covered by another is
/// redundant copper. Returns (location, redundant KIID or None).
pub(crate) fn overlaps(tree: &SexpNode) -> Vec<(String, (f64, f64), Option<String>, bool)> {
    let segs = segments(tree);
    let mut out = Vec::new();
    let mut by: BTreeMap<(&str, &str), Vec<&Seg>> = BTreeMap::new();
    for s in &segs {
        by.entry((s.net.as_str(), s.layer.as_str())).or_default().push(s);
    }
    for list in by.values() {
        for (i, a) in list.iter().enumerate() {
            for b in list.iter().skip(i + 1) {
                let u = dir(a.a, a.b);
                let la = len(a.a, a.b);
                let cross = |p: (f64, f64)| ((p.0 - a.a.0) * u.1 - (p.1 - a.a.1) * u.0).abs();
                if la < 1e-6 || cross(b.a) > 1e-3 || cross(b.b) > 1e-3 {
                    continue;
                }
                let t = |p: (f64, f64)| (p.0 - a.a.0) * u.0 + (p.1 - a.a.1) * u.1;
                let (b0, b1) = (t(b.a).min(t(b.b)), t(b.a).max(t(b.b)));
                let overlap = b1.min(la) - b0.max(0.0);
                if overlap < 0.005 {
                    continue;
                }
                let mid = b0.max(0.0) + overlap / 2.0;
                let at = (a.a.0 + u.0 * mid, a.a.1 + u.1 * mid);
                let b_inside = b0 >= -1e-4 && b1 <= la + 1e-4;
                let a_inside = b0 <= 1e-4 && b1 >= la - 1e-4;
                let redundant = if b_inside && (a.width >= b.width - 1e-6) {
                    Some((b.uuid.clone(), b.locked))
                } else if a_inside && (b.width >= a.width - 1e-6) {
                    Some((a.uuid.clone(), a.locked))
                } else {
                    None
                };
                out.push((a.net.clone(), at, redundant.as_ref().map(|r| r.0.clone()), redundant.is_some_and(|r| r.1)));
            }
        }
    }
    out
}

/// One proposed cleanup: KIIDs removed and segments added, on one net.
#[derive(Debug, Clone)]
pub(crate) struct TidyEdit {
    pub net: String,
    pub kind: &'static str,
    pub at: (f64, f64),
    pub remove: Vec<String>,
    pub add: Vec<(String, f64, (f64, f64), (f64, f64))>,
    pub length_before: f64,
    pub length_after: f64,
    /// Further replacement paths to try when DRC refuses this one.
    pub alternatives: Vec<Vec<(String, f64, (f64, f64), (f64, f64))>>,
    /// On locked copper: a proposal only, checked but never written.
    pub locked: bool,
}

/// Nets tidy_routes leaves alone: pairs and skew-matched nets (an edit to
/// one half changes the pair), by the intent and by _P/_N, +/- names.
fn protected_nets(intent: Option<&crate::tools::design_intent::DesignIntent>, nets: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(intent) = intent {
        for (name, n) in &intent.nets {
            if n.pair.is_some() || n.max_skew_mm.is_some() || n.role == "diff_pair" {
                out.insert(name.clone());
                if let Some(p) = &n.pair {
                    out.insert(p.clone());
                }
            }
        }
    }
    for net in nets {
        let stem = |suffix: &[&str]| suffix.iter().find_map(|s| net.strip_suffix(s).map(str::to_string));
        if let Some(base) = stem(&["_P", "_N", "+", "-", "_DP", "_DN"]) {
            let partners = ["_P", "_N", "+", "-", "_DP", "_DN"].iter().map(|s| format!("{base}{s}")).filter(|p| p != net && nets.contains(p)).count();
            if partners > 0 {
                out.insert(net.clone());
            }
        }
    }
    out
}

/// The cleanups for a board: chain replacements and redundant overlaps on
/// unlocked copper of eligible nets.
/// The other net whose copper comes nearest a path (and whether that copper
/// is locked): what boxes a window in.
fn nearest_other_net(path: &[(f64, f64)], layer: &str, net: &str, pads: &[crate::tools::fanout::CopperPad], tracks: &[Seg], vias: &[(String, (f64, f64), f64)]) -> Option<(String, bool)> {
    let mut best: Option<(f64, String, bool)> = None;
    let mut consider = |d: f64, n: &str, locked: bool| {
        if !n.is_empty() && n != net && best.as_ref().is_none_or(|b| d < b.0) {
            best = Some((d, n.to_string(), locked));
        }
    };
    for w in path.windows(2) {
        let n = ((len(w[0], w[1]) / 0.05).ceil() as usize).clamp(1, 2000);
        for k in 0..=n {
            let t = k as f64 / n as f64;
            let q = (w[0].0 + t * (w[1].0 - w[0].0), w[0].1 + t * (w[1].1 - w[0].1));
            for t in tracks.iter().filter(|t| t.layer == layer) {
                consider(seg_point_distance(q, t.a, t.b) - t.width / 2.0, &t.net, t.locked);
            }
            for (vnet, at, size) in vias {
                consider(len(*at, q) - size / 2.0, vnet, true);
            }
            for pad in pads.iter().filter(|p| !p.smd || p.layer == layer) {
                if (pad.center.0 - q.0).abs() < 3.0 && (pad.center.1 - q.1).abs() < 3.0 {
                    consider(len(pad.center, q), pad.net.as_deref().unwrap_or(""), true);
                }
            }
        }
    }
    best.map(|b| (b.1, b.2))
}

#[cfg(test)]
pub(crate) fn tidy_plan(tree: &SexpNode, intent: Option<&crate::tools::design_intent::DesignIntent>, only: &BTreeSet<String>) -> (Vec<TidyEdit>, Vec<Value>) {
    let (edits, skipped, _) = tidy_plan_with(tree, intent, only, false);
    (edits, skipped)
}

/// The plan, optionally with proposals on locked copper, and the boxed-in
/// windows' local reroutes (net, neighbour, place).
pub(crate) fn tidy_plan_with(tree: &SexpNode, intent: Option<&crate::tools::design_intent::DesignIntent>, only: &BTreeSet<String>, propose_locked: bool) -> (Vec<TidyEdit>, Vec<Value>, Vec<(String, String, (f64, f64))>) {
    let mut reroutes: Vec<(String, String, (f64, f64))> = Vec::new();
    let all = chains(tree);
    let nets: BTreeSet<String> = all.iter().map(|c| c.net.clone()).collect();
    let protected = protected_nets(intent, &nets);
    let mut skipped = Vec::new();
    let mut edits = Vec::new();
    let mut removed: BTreeSet<String> = BTreeSet::new();
    let pads = crate::tools::fanout::copper_pads(tree);
    let tracks = segments(tree);
    let vias: Vec<(String, (f64, f64), f64)> = tree
        .children()
        .unwrap_or(&[])
        .iter()
        .filter(|n| n.head() == Some("via"))
        .filter_map(|v| Some((child(v, "net").and_then(|n| atom(n, 1)).unwrap_or("").to_string(), point(v, "at")?, child(v, "size").and_then(|n| atom(n, 1))?.parse().ok()?)))
        .collect();
    for c in &all {
        if c.net.is_empty() || (!only.is_empty() && !only.contains(&c.net)) {
            continue;
        }
        let windows = chain_windows(c);
        if windows.is_empty() {
            continue;
        }
        if c.locked && !propose_locked {
            skipped.push(json!({"net": c.net, "at": [r3(c.points[1].0), r3(c.points[1].1)], "why": "locked copper (hand route or fan-out) is never changed; propose_locked: true checks replacements for it without writing them"}));
            continue;
        }
        if protected.contains(&c.net) {
            skipped.push(json!({"net": c.net, "at": [r3(c.points[1].0), r3(c.points[1].1)], "why": "pair or skew-matched net: both halves would have to change together"}));
            continue;
        }
        for (s, e, cands) in windows {
            let all_cands = cands.clone();
            let old = &c.points[s..=e];
            // Not closer to another net's pad or track than the router put
            // it (its copper passed DRC there), unless 0.25 mm clear anyway.
            let floor = pad_clearance(old, c.width, &c.layer, &c.net, &pads, &tracks, &vias).min(0.2) - 1e-6;
            let cands: Vec<Vec<(f64, f64)>> = cands.into_iter().filter(|cand| pad_clearance(cand, c.width, &c.layer, &c.net, &pads, &tracks, &vias) >= floor).collect();
            let Some((first, rest)) = cands.split_first() else {
                let neighbour = all_cands.first().and_then(|cand| nearest_other_net(cand, &c.layer, &c.net, &pads, &tracks, &vias));
                skipped.push(json!({"net": c.net, "at": [r3(c.points[s + 1].0), r3(c.points[s + 1].1)], "why": "boxed in: no straight, one-bend or two-bend octilinear replacement keeps the clearance the router left to neighbouring pads, tracks and vias", "neighbour": neighbour.as_ref().map(|n| &n.0)}));
                if let Some((other, false)) = neighbour {
                    if !c.locked && !protected.contains(&other) {
                        reroutes.push((c.net.clone(), other, c.points[s + 1]));
                    }
                }
                continue;
            };
            let seg_list = |pts: &Vec<(f64, f64)>| pts.windows(2).map(|w| (c.layer.clone(), c.width, w[0], w[1])).collect::<Vec<_>>();
            let kinds: Vec<f64> = (s + 1..e).map(|i| turn(c.points[i - 1], c.points[i], c.points[i + 1])).collect();
            let kind = if kinds.iter().any(|t| *t > 150.0) { "back_track" } else if kinds.iter().any(|t| *t > 90.0 + 1e-6) { "acute_joint" } else { "short_jogs" };
            let uuids: Vec<String> = c.uuids[s..e].to_vec();
            removed.extend(uuids.iter().cloned());
            edits.push(TidyEdit {
                net: c.net.clone(),
                kind,
                at: c.points[s + 1],
                remove: uuids,
                add: seg_list(first),
                length_before: r3(path_len(old)),
                length_after: r3(path_len(first)),
                alternatives: rest.iter().map(seg_list).collect(),
                locked: c.locked,
            });
        }
    }
    let segs = segments(tree);
    for (net, at, redundant, locked) in overlaps(tree) {
        let Some(uuid) = redundant else { continue };
        if (!only.is_empty() && !only.contains(&net)) || removed.contains(&uuid) {
            continue;
        }
        if locked {
            skipped.push(json!({"net": net, "at": [r3(at.0), r3(at.1)], "why": "locked copper (hand route or fan-out) is never changed"}));
            continue;
        }
        if protected.contains(&net) {
            skipped.push(json!({"net": net, "at": [r3(at.0), r3(at.1)], "why": "pair or skew-matched net"}));
            continue;
        }
        let l = segs.iter().find(|s| s.uuid == uuid).map(|s| len(s.a, s.b)).unwrap_or(0.0);
        removed.insert(uuid.clone());
        edits.push(TidyEdit { net, kind: "overlap", at, remove: vec![uuid], add: vec![], length_before: r3(l), length_after: 0.0, alternatives: vec![], locked: false });
    }
    (edits, skipped, reroutes)
}

/// The board text without the forms whose `(uuid "…")` is listed.
pub(crate) fn remove_items(text: &str, ids: &BTreeSet<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut form_start: Option<usize> = None;
    let mut copied = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'(' => {
                depth += 1;
                if depth == 2 {
                    form_start = Some(i);
                }
            }
            b')' => {
                if depth == 2 {
                    if let Some(start) = form_start.take() {
                        let form = &text[start..=i];
                        let drop = ["segment", "arc", "via"].iter().any(|h| form[1..].trim_start().starts_with(h))
                            && ids.iter().any(|id| form.contains(&format!("(uuid \"{id}\")")));
                        if drop {
                            // Drop the form and the indentation before it, and its line end.
                            let line_start = text[copied..start].rfind('\n').map(|n| copied + n + 1).filter(|ls| text[*ls..start].trim().is_empty()).unwrap_or(start);
                            out.push_str(&text[copied..line_start]);
                            let mut end = i + 1;
                            if text[end..].starts_with('\n') {
                                end += 1;
                            }
                            copied = end;
                        }
                    }
                }
                depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    out
}

/// The board text with `edits` applied, and the KIIDs created per edit.
pub(crate) fn apply_edits(text: &str, edits: &[&TidyEdit]) -> anyhow::Result<(String, Vec<Vec<String>>)> {
    let ids: BTreeSet<String> = edits.iter().flat_map(|e| e.remove.iter().cloned()).collect();
    let mut out = remove_items(text, &ids);
    let mut created = Vec::new();
    for e in edits {
        if e.add.is_empty() {
            created.push(Vec::new());
            continue;
        }
        let routed = crate::tools::pcb_routing::RoutedNet { net: e.net.clone(), segments: e.add.clone(), vias: vec![], length: e.length_after };
        let (next, new_ids) = crate::tools::pcb_routing::insert_routes(&out, &[routed], false)?;
        out = next;
        created.push(new_ids);
    }
    Ok((out, created))
}

/// Whether KiCad's board after a tidy commit fails the gate: a new DRC
/// error, or more unconnected items.
pub(crate) fn gate_failed(gate: &Value) -> bool {
    gate["new_drc_errors"].as_u64().unwrap_or(0) > 0 || gate["unconnected_after"].as_u64() > gate["unconnected_before"].as_u64()
}

/// What KiCad's DRC and the design intent say about a set of edits.
struct Verdict {
    trial: crate::tools::pcb_routing::RouteTrial,
    blamed: BTreeSet<usize>,
    intent_worse: Vec<String>,
}

async fn judge(cli: &str, board: &std::path::Path, before: &str, edits: &[&TidyEdit], intent: Option<&crate::tools::design_intent::DesignIntent>, intent_before: &BTreeMap<(String, String), String>) -> anyhow::Result<(Verdict, String)> {
    let (candidate, created) = apply_edits(before, edits)?;
    let all_created: Vec<String> = created.iter().flatten().cloned().collect();
    let trial = crate::tools::pcb_routing::route_trial(cli, board, before, &candidate, &all_created).await?;
    let mut blamed = BTreeSet::new();
    for v in trial.violations.iter().chain(trial.new_unconnected.iter()) {
        for item in v["items"].as_array().into_iter().flatten() {
            if let Some(id) = item["uuid"].as_str() {
                if let Some(k) = created.iter().position(|ids| ids.iter().any(|c| c == id)) {
                    blamed.insert(k);
                }
            }
        }
    }
    let mut intent_worse = Vec::new();
    if let (Some(intent), Ok(tree)) = (intent, konnect_sexp::parse_sexp(&candidate)) {
        let rank = |s: &str| match s { "fail" => 2, "unverified" => 1, _ => 0 };
        for (kind, subject, status) in crate::tools::design_intent::check_statuses(&tree, intent) {
            let was = intent_before.get(&(kind.clone(), subject.clone())).map(String::as_str).unwrap_or("pass");
            if rank(&status) > rank(was) {
                intent_worse.push(format!("{kind} {subject}: {was} -> {status}"));
            }
        }
    }
    Ok((Verdict { trial, blamed, intent_worse }, candidate))
}

/// The edits KiCad's DRC and the intent accept: blamed edits are dropped,
/// an unblamed failure is bisected (each half against the board with the
/// halves already accepted).
async fn accept(cli: &str, board: &std::path::Path, before: &str, edits: Vec<TidyEdit>, intent: Option<&crate::tools::design_intent::DesignIntent>) -> anyhow::Result<(Vec<TidyEdit>, Vec<(TidyEdit, String)>, usize)> {
    let intent_before: BTreeMap<(String, String), String> = match (intent, konnect_sexp::parse_sexp(before)) {
        (Some(intent), Ok(tree)) => crate::tools::design_intent::check_statuses(&tree, intent).into_iter().map(|(k, s, st)| ((k, s), st)).collect(),
        _ => BTreeMap::new(),
    };
    let mut trials = 0usize;
    let mut accepted: Vec<TidyEdit> = Vec::new();
    let mut rejected: Vec<(TidyEdit, String)> = Vec::new();
    let mut queue: Vec<Vec<TidyEdit>> = vec![edits];
    while let Some(mut group) = queue.pop() {
        if group.is_empty() {
            continue;
        }
        loop {
            let mut base: Vec<&TidyEdit> = accepted.iter().collect();
            base.extend(group.iter());
            let (verdict, _) = judge(cli, board, before, &base, intent, &intent_before).await?;
            trials += 1;
            let offset = accepted.len();
            let own: BTreeSet<usize> = verdict.blamed.iter().filter(|k| **k >= offset).map(|k| k - offset).collect();
            // Review L4: a cleanup must not change connectivity at all, not
            // just keep the count (new_unconnected empty).
            if verdict.trial.passes() && verdict.trial.new_unconnected.is_empty() && verdict.intent_worse.is_empty() {
                accepted.extend(group.drain(..));
                break;
            }
            if !own.is_empty() {
                let mut keep = Vec::new();
                for (k, e) in group.drain(..).enumerate() {
                    if own.contains(&k) {
                        let why = verdict.trial.violations.iter().chain(verdict.trial.new_unconnected.iter()).find(|v| v["items"].as_array().into_iter().flatten().any(|i| i["new"] == true)).map(|v| format!("{}: {}", v["rule"].as_str().unwrap_or("?"), v["description"].as_str().unwrap_or(""))).unwrap_or_else(|| "DRC".into());
                        rejected.push((e, why));
                    } else {
                        keep.push(e);
                    }
                }
                group = keep;
                if group.is_empty() {
                    break;
                }
                continue;
            }
            if group.len() == 1 {
                let why = if verdict.intent_worse.is_empty() { "the board fails DRC with it (no item named)".to_string() } else { format!("design intent worse: {}", verdict.intent_worse.join("; ")) };
                rejected.push((group.pop().unwrap(), why));
                break;
            }
            let second = group.split_off(group.len() / 2);
            queue.push(second);
            queue.push(group);
            break;
        }
        if trials > 40 {
            for g in queue.drain(..) {
                for e in g {
                    rejected.push((e, "not checked: the trial budget (40 DRC runs) ran out".into()));
                }
            }
        }
    }
    Ok((accepted, rejected, trials))
}

fn edit_json(e: &TidyEdit) -> Value {
    json!({"net": e.net, "kind": e.kind, "at": [r3(e.at.0), r3(e.at.1)], "segments_removed": e.remove.len(), "segments_added": e.add.len(), "length_before_mm": e.length_before, "length_after_mm": e.length_after, "locked": e.locked})
}

fn quality_summary(q: &Value) -> Value {
    json!({"segments": q["segments"], "short_jogs": q["short_jogs"], "acute_joints": q["acute_joints"], "back_tracks": q["back_tracks"], "nets_flagged": q["nets_flagged"]})
}

/// `tidy_routes`: plan, judge by DRC and the intent, then commit live or
/// write the saved file (KiCad closed).
pub(crate) async fn handle_tidy_routes(args: &Value, ctx: &crate::tools::ToolContext) -> anyhow::Result<crate::mcp::protocol::CallToolResult> {
    use crate::mcp::error::ToolErrorKind;
    use crate::mcp::protocol::CallToolResult;
    use anyhow::Context;
    let board = crate::tools::get_path(args, "board")?;
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let only: BTreeSet<String> = args["nets"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
    let file = board.canonicalize().unwrap_or_else(|_| board.clone());
    let intent = crate::tools::design_intent::intent_for_board(&board).ok().map(|(i, _)| i);
    // The board: KiCad's when it holds it, else the saved file.
    let live = crate::tools::with_bound_board_ipc_classified(ctx, &board, |client, document| client.save_document_to_string_in(document)).await?;
    let (before, basis) = match live {
        Ok(crate::tools::BoardBinding::Bound(text)) => (text, "live"),
        Ok(crate::tools::BoardBinding::Unserved { .. }) | Err(konnect_ipc::IpcFailure::Unreachable(_)) => (konnect_sexp::writer::read_consistent(&file).map_err(|e| anyhow::anyhow!("read {}: {e}", file.display()))?, "saved_file"),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => (konnect_sexp::writer::read_consistent(&file).map_err(|e| anyhow::anyhow!("read {}: {e}", file.display()))?, "saved_file"),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) => return Ok(crate::tools::ipc_target_error_result(&error)),
        Err(failure) => return Ok(CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: failure.message().to_string() }, format!("tidy_routes refused: {}", failure.message()))),
    };
    let tree = konnect_sexp::parse_sexp(&before).context("parse the board")?;
    let quality_before = route_quality(&tree, 20);
    let propose_locked = args["propose_locked"].as_bool().unwrap_or(false);
    if propose_locked && !dry_run {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: "propose_locked".into(), reason: "locked copper is never changed: propose_locked is a dry run".into() },
            "tidy_routes refused: propose_locked checks replacements for locked copper and never writes them; call it with dry_run true",
        ));
    }
    let (edits, skipped, reroutes) = tidy_plan_with(&tree, intent.as_ref(), &only, propose_locked);
    let board_arg = json!(board);
    let reroute_actions: Vec<Value> = {
        let mut seen = BTreeSet::new();
        reroutes
            .into_iter()
            .filter(|(n, k, _)| seen.insert((n.clone().min(k.clone()), n.clone().max(k.clone()))))
            .map(|(net, other, at)| json!({
                "action": "reroute_with_neighbour",
                "nets": [net, other],
                "at": [r3(at.0), r3(at.1)],
                "why": "boxed in by the neighbour's unlocked copper: rip both up and let Freerouting lay them together, every step DRC-gated (locked copper stays)",
                "on_failure": "if the import leaves either net open (unconnected_by_net), restore_checkpoint the checkpoint of step 1: a rip-and-reroute can lose a connection the router cannot remake (seen live on eth: /DBG_UART_RX)",
                "steps": [
                    {"tool": "checkpoint_board", "args": {"board": board_arg, "label": "before-reroute-with-neighbour"}},
                    {"tool": "rip_up_nets", "args": {"board": board_arg, "nets": [net, other], "dry_run": false}},
                    {"tool": "export_specctra_dsn", "args": {"board": board_arg, "nets": [net, other], "output": "<new .dsn path>"}},
                    {"tool": "route_specctra_dsn", "args": {"max_passes": 20}},
                    {"tool": "apply_specctra_ses", "args": {"accept": "per_net"}},
                    {"tool": "tidy_routes", "args": {"board": board_arg, "nets": [net, other]}},
                ],
            }))
            .collect()
    };
    let planned: Vec<Value> = edits.iter().map(edit_json).collect();
    if edits.is_empty() {
        return Ok(CallToolResult::json(&json!({"basis": basis, "dry_run": dry_run, "edits": [], "skipped": skipped, "needs_action": reroute_actions, "quality_before": quality_summary(&quality_before), "next_step": "nothing to tidy on unlocked, non-pair copper"})));
    }
    let (mut accepted, first_rejected, mut trials) = accept(&ctx.config.kicad_cli, &file, &before, edits, intent.as_ref()).await?;
    let _ = &reroute_actions;
    // A refused edit gets its next replacement path, judged on the board
    // with the accepted edits (one more round).
    let mut retry = Vec::new();
    let mut rejected = Vec::new();
    for (mut e, why) in first_rejected {
        if e.alternatives.is_empty() {
            rejected.push((e, why));
        } else {
            e.add = e.alternatives.remove(0);
            e.length_after = r3(e.add.iter().map(|s| len(s.2, s.3)).sum::<f64>());
            retry.push(e);
        }
    }
    if !retry.is_empty() {
        let (base_text, _) = apply_edits(&before, &accepted.iter().collect::<Vec<_>>())?;
        let (more, still, n) = accept(&ctx.config.kicad_cli, &file, &base_text, retry, intent.as_ref()).await?;
        trials += n;
        accepted.extend(more);
        rejected.extend(still);
    }
    // Locked proposals were checked with the rest; they are reported, never applied.
    let (proposals, accepted): (Vec<TidyEdit>, Vec<TidyEdit>) = accepted.into_iter().partition(|e| e.locked);
    let refs: Vec<&TidyEdit> = accepted.iter().collect();
    let (after_text, _) = apply_edits(&before, &refs)?;
    let quality_after = konnect_sexp::parse_sexp(&after_text).map(|t| route_quality(&t, 20)).unwrap_or(Value::Null);
    let mut body = json!({
        "basis": basis,
        "dry_run": dry_run,
        "edits_planned": planned.len(),
        "edits": accepted.iter().map(edit_json).collect::<Vec<_>>(),
        "rejected": rejected.iter().map(|(e, why)| { let mut j = edit_json(e); j["why"] = json!(why); j }).collect::<Vec<_>>(),
        "skipped": skipped,
        "locked_proposals": proposals.iter().map(|e| { let mut j = edit_json(e); j["path"] = json!(e.add.iter().map(|s| json!({"layer": s.0, "width": s.1, "from": [r3(s.2.0), r3(s.2.1)], "to": [r3(s.3.0), r3(s.3.1)]})).collect::<Vec<_>>()); j["replaces_kiids"] = json!(e.remove); j }).collect::<Vec<_>>(),
        "needs_action": reroute_actions,
        "quality_before": quality_summary(&quality_before),
        "quality_after": quality_summary(&quality_after),
        "length_change_mm": r3(accepted.iter().map(|e| e.length_after - e.length_before).sum::<f64>()),
        "drc_trials": trials,
        "method": "each edit replaces a jogged run of unlocked, non-pair copper by the straight or one-45° path between its ends (never longer) or removes a segment lying back over another; accepted only when KiCad's DRC (project rules, zones refilled) adds no error and no unconnected item and no design-intent check gets worse",
    });
    if dry_run || accepted.is_empty() {
        body["next_step"] = json!(if accepted.is_empty() { "no edit passed the checks" } else { "call again with dry_run false to apply the accepted edits" });
        return Ok(CallToolResult::json(&body));
    }
    if basis == "saved_file" {
        if crate::tools::pcb_board::refuse_if_board_open_in_kicad(ctx, &file, "route cleanup").await?.is_some() {
            return Ok(crate::tools::pcb_routing::saved_file_held_refusal("tidy_routes", &file));
        }
        let checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-tidy", "saved file")?;
        match konnect_sexp::writer::write_atomic_if_unchanged(&file, &before, &after_text) {
            Ok(()) => {}
            Err(konnect_sexp::SexpError::Conflict { .. }) => return Ok(CallToolResult::error_kind(ToolErrorKind::Conflict { paths: vec![file.display().to_string()] }, "tidy_routes refused: the board file changed while it was checked; nothing was written")),
            Err(e) => return Err(e.into()),
        }
        body["written"] = json!(file);
        body["checkpoint_before"] = json!(checkpoint);
        body["undo"] = json!(format!("restore_checkpoint '{checkpoint}'"));
        return Ok(CallToolResult::json(&body));
    }
    // Live: one commit deleting the old copper and creating the new, then
    // the DRC gate on KiCad's board.
    let checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-tidy", "live")?;
    let cli = ctx.config.kicad_cli.clone();
    let runtime = tokio::runtime::Handle::current();
    let edits_live = accepted.clone();
    let file_live = file.clone();
    let before_live = before.clone();
    let committed = crate::tools::with_board_ipc_classified(ctx, &board, move |client, document| -> anyhow::Result<Value> {
        use konnect_ipc::gen::kiapi::common::types::LockedState;
        let now = client.save_document_to_string_in(document.clone())?;
        if now != before_live {
            anyhow::bail!("KiCad's board changed since it was checked; call tidy_routes again");
        }
        let remove: Vec<String> = edits_live.iter().flat_map(|e| e.remove.iter().cloned()).collect();
        let mut items = Vec::new();
        for e in &edits_live {
            let code = client.resolve_net_code_in(document.clone(), &e.net)?;
            for (layer, w, a, b) in &e.add {
                let mut t = konnect_ipc::builders::build_track(&e.net, code, layer, *w, a.0, a.1, b.0, b.1);
                t.locked = LockedState::LsUnlocked as i32;
                items.push(konnect_ipc::builders::pack_any(&t, "kiapi.board.types.Track"));
            }
        }
        let expected = items.len();
        client.run_commit("Tidy routes", |client| {
            client.delete_items_in(document.clone(), remove.clone())?;
            let created = client.create_items_in_returning(document.clone(), items)?;
            if created.len() != expected {
                anyhow::bail!("KiCad created {} of {} tracks", created.len(), expected);
            }
            Ok(())
        })?;
        let after = client.save_document_to_string_in(document.clone())?;
        let refill = before_live.contains("(zone");
        let (baseline, _) = runtime.block_on(crate::tools::pcb_routing::drc_with_project_rules(&cli, &file_live, &before_live, refill))?;
        let (report, _) = runtime.block_on(crate::tools::pcb_routing::drc_with_project_rules(&cli, &file_live, &after, refill))?;
        let added = crate::tools::pcb_routing::new_drc_errors(&baseline, &report).len();
        let count = |r: &crate::tools::cli::DrcReport| r.unconnected_items.as_ref().map(Vec::len);
        Ok(json!({"new_drc_errors": added, "unconnected_before": count(&baseline), "unconnected_after": count(&report)}))
    })
    .await?;
    match committed {
        Ok(gate) => {
            let worse = gate_failed(&gate);
            body["drc_gate"] = gate;
            body["checkpoint_before"] = json!(checkpoint);
            body["undo"] = json!(format!("one KiCad undo step ('Tidy routes'), or restore_checkpoint '{checkpoint}'"));
            if worse {
                // Review M1: no copper that fails the gate stays on KiCad's
                // board; the checkpoint taken before the commit goes back.
                let recovery = crate::tools::board_history::restore_for_recovery(ctx, &board, &checkpoint).await;
                return Ok(CallToolResult::error(gate_failure_body(body, &checkpoint, &recovery).to_string()));
            }
            Ok(CallToolResult::json(&body))
        }
        Err(failure) => Ok(CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: failure.message().to_string() }, format!("tidy_routes refused: {}", failure.message()))),
    }
}

/// The response after KiCad's board failed the live gate (review M1), from
/// what the recovery restore really did (Pass 31 final check N1): rolled
/// back only when the restore succeeded; otherwise the failing copper is
/// still on KiCad's board and the checkpoint is the remedy.
pub(crate) fn gate_failure_body(mut body: Value, checkpoint: &str, recovery: &crate::tools::board_history::Recovery) -> Value {
    use crate::mcp::error::ToolErrorKind;
    let message = if recovery.restored {
        format!(
            "tidy_routes rolled back: KiCad's board after the commit failed the DRC gate the offline trial passed ({}); checkpoint '{checkpoint}' was restored: {}",
            body["drc_gate"], recovery.summary
        )
    } else {
        format!(
            "tidy_routes NOT rolled back: KiCad's board after the commit failed the DRC gate the offline trial passed ({}), and restoring checkpoint '{checkpoint}' failed ({}). The failing copper is still on KiCad's board: call restore_checkpoint '{checkpoint}' (or Ctrl-Z once in KiCad, 'Tidy routes') before anything else",
            body["drc_gate"], recovery.summary
        )
    };
    body["rolled_back"] = json!(recovery.restored);
    body["restore"] = json!(recovery.summary);
    if !recovery.restored {
        body["needs_action"] = json!([{"action": "restore_checkpoint", "tool": "restore_checkpoint", "args": {"checkpoint": checkpoint}, "why": "the tidy commit failed the live DRC gate and its automatic rollback failed"}]);
    }
    body["message"] = json!(message.clone());
    body["error"] = json!(ToolErrorKind::HandlerError { reason: message });
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pass 31 final check N1/N6: `rolled_back` follows the restore.
    #[test]
    fn a_failed_gate_is_rolled_back_only_when_the_restore_worked() {
        let gate = json!({"new_drc_errors": 2, "unconnected_before": 0, "unconnected_after": 0});
        assert!(gate_failed(&gate));
        let body = json!({"drc_gate": gate});
        let ok = gate_failure_body(body.clone(), "cp1", &crate::tools::board_history::Recovery { restored: true, summary: "{\"restored\":\"cp1\"}".into() });
        assert_eq!(ok["rolled_back"], true);
        assert!(ok.get("needs_action").is_none());
        let failed = gate_failure_body(body, "cp1", &crate::tools::board_history::Recovery { restored: false, summary: "failed: KiCad is busy".into() });
        assert_eq!(failed["rolled_back"], false, "{failed}");
        assert_eq!(failed["needs_action"][0]["args"]["checkpoint"], "cp1");
        assert!(failed["message"].as_str().unwrap().contains("NOT rolled back"));
    }

    fn chain(points: &[(f64, f64)]) -> Chain {
        Chain { net: "N".into(), layer: "F.Cu".into(), width: 0.2, points: points.to_vec(), uuids: vec![], locked: false }
    }

    #[test]
    fn a_staircase_becomes_one_45_run_and_is_never_longer() {
        // 0.42 mm down / 0.26 mm left in three jogs, as /NRF_SWDCLK by U4.53.
        let c = chain(&[(0.0, 0.0), (2.0, 0.0), (2.0, 0.2), (2.2, 0.2), (2.2, 0.42), (4.0, 0.42)]);
        let d = defects(&c);
        assert!(d.short_jogs.len() >= 2, "{d:?}");
        let tidy = tidy_chain(&c).expect("tidied");
        assert!(tidy.len() < c.points.len(), "{tidy:?}");
        assert!(path_len(&tidy) <= path_len(&c.points) + 1e-9);
        assert_eq!(tidy.first(), c.points.first());
        assert_eq!(tidy.last(), c.points.last());
        let t = chain(&tidy);
        assert!(defects(&t).short_jogs.is_empty() && defects(&t).acute.is_empty(), "{tidy:?}");
    }

    #[test]
    fn a_back_track_and_an_acute_joint_are_found_and_removed() {
        // /NRST at (110.25, 118.388): down to 118.3877 then back up to 118.3056.
        let back = chain(&[(110.25, 117.0), (110.25, 118.3877), (110.25, 118.3056), (112.0, 118.3056)]);
        assert_eq!(defects(&back).back_tracks.len(), 1);
        let t = tidy_chain(&back).expect("tidied");
        assert!(defects(&chain(&t)).back_tracks.is_empty(), "{t:?}");
        let acute = chain(&[(0.0, 0.0), (5.0, 0.0), (4.0, 2.0), (4.0, 5.0)]);
        assert_eq!(defects(&acute).acute.len(), 1);
        let t = tidy_chain(&acute).expect("tidied");
        assert!(defects(&chain(&t)).acute.is_empty(), "{t:?}");
    }

    /// Review M2: a chamfered corner (two 45° turns the same way round a
    /// short segment) is not a jog; a zig-zag is.
    #[test]
    fn a_chamfer_is_not_a_jog_but_a_zig_zag_is() {
        let chamfer = chain(&[(0.0, 0.0), (5.0, 0.0), (5.3, 0.3), (5.3, 5.0)]);
        assert!(defects(&chamfer).short_jogs.is_empty());
        assert!(chain_windows(&chamfer).is_empty());
        let zig = chain(&[(0.0, 0.0), (5.0, 0.0), (5.3, 0.3), (10.0, 0.3)]);
        assert_eq!(defects(&zig).short_jogs.len(), 1);
    }

    /// Review #18 follow-up: two-bend runs are offered when the window is
    /// long enough to save a corner with them.
    #[test]
    fn two_bend_runs_are_candidates() {
        let c = chain(&[(0.0, 0.0), (2.0, 0.0), (2.0, 0.2), (2.2, 0.2), (2.2, 0.4), (2.4, 0.4), (2.4, 0.6), (4.0, 0.6)]);
        let w = chain_windows(&c);
        assert!(!w.is_empty());
        assert!(w.iter().any(|(_, _, cands)| cands.iter().any(|p| p.len() == 4)), "{w:?}");
        for (s, e, cands) in &w {
            for p in cands {
                assert!(path_len(p) <= path_len(&c.points[*s..=*e]) + 1e-9);
            }
        }
    }

    #[test]
    fn clean_copper_is_left_alone() {
        let c = chain(&[(0.0, 0.0), (5.0, 0.0), (6.0, 1.0), (6.0, 5.0)]);
        assert!(tidy_chain(&c).is_none());
        let d = defects(&c);
        assert!(d.short_jogs.is_empty() && d.acute.is_empty() && d.back_tracks.is_empty());
    }
}

#[cfg(test)]
mod finished_boards {
    use super::*;

    /// The finished boards (read only, skipped when absent): the defects the
    /// board run saw are measured, and the planner proposes fixes for them.
    #[test]
    fn the_finished_boards_show_their_jogs() {
        for (path, net) in [
            ("/home/ubuntu/Projects/kicad/boards/stm32_nrf_module/stm32_nrf_module.kicad_pcb", "/NRF_SWDCLK"),
            ("/home/ubuntu/Projects/kicad/boards/eth_board/eth_board.kicad_pcb", "/HUB_3V3"),
        ] {
            let Ok(text) = std::fs::read_to_string(path) else { continue };
            let tree = konnect_sexp::parse_sexp(&text).unwrap();
            let q = route_quality(&tree, 50);
            let all = chains(&tree);
            let tidied = all.iter().filter(|c| !c.locked && !chain_windows(c).is_empty()).count();
            eprintln!("{path}: segments {} jogs {} acute {} back {} nets {} tidyable chains {tidied}", q["segments"], q["short_jogs"], q["acute_joints"], q["back_tracks"], q["nets_flagged"]);
            for n in q["nets"].as_array().unwrap().iter().take(8) {
                eprintln!("   {}", n);
            }
            assert!(q["short_jogs"].as_u64().unwrap() > 0, "{q}");
            let _ = net;
        }
    }
}

#[cfg(test)]
mod debug_windows {
    use super::*;
    #[test]
    #[ignore = "diagnostic"]
    fn print_module_windows() {
        for path in ["/home/ubuntu/Projects/kicad/boards/stm32_nrf_module/stm32_nrf_module.kicad_pcb", "/home/ubuntu/Projects/kicad/boards/eth_board/eth_board.kicad_pcb"] {
            let Ok(text) = std::fs::read_to_string(path) else { continue };
            let tree = konnect_sexp::parse_sexp(&text).unwrap();
            for c in chains(&tree) {
                let d = defects(&c);
                if d.short_jogs.is_empty() && d.acute.is_empty() && d.back_tracks.is_empty() { continue; }
                eprintln!("JOG {path} | {} | locked={} | layer {} w {} | jogs {:?} | acute {:?} | back {:?} | chain {:?}", c.net, c.locked, c.layer, c.width, d.short_jogs.iter().map(|p| (r3(p.0), r3(p.1))).collect::<Vec<_>>(), d.acute, d.back_tracks, c.points.iter().map(|p| (r3(p.0), r3(p.1))).collect::<Vec<_>>());
            }
        }
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn the_live_gate_fails_on_a_new_error_or_more_unconnected() {
        assert!(!gate_failed(&json!({"new_drc_errors": 0, "unconnected_before": 2, "unconnected_after": 2})));
        assert!(gate_failed(&json!({"new_drc_errors": 1, "unconnected_before": 2, "unconnected_after": 2})));
        assert!(gate_failed(&json!({"new_drc_errors": 0, "unconnected_before": 2, "unconnected_after": 3})));
    }
}
