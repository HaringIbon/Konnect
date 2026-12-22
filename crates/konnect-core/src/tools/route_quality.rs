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
/// Pass 33: a segment from JOG_MM up to this between two turns of opposite
/// hand, each at least STAIR_TURN_DEG, is a stair-step (module /NRF_SWDIO
/// on the 2026-11-27 autorouted board: pad → E 0.60 → S 0.66 → 45°).
pub(crate) const STAIR_MM: f64 = 1.0;
const STAIR_TURN_DEG: f64 = 30.0;
/// Pass 33: a segment shorter than this, not wholly inside a pad of its net
/// (the router's pad snap, N8), is a tiny step (module /NRF_RESET's R10
/// branch joins its via with 0.038 and 0.072 mm steps).
pub(crate) const TINY_MM: f64 = 0.1;
/// Pass 33: a chain end at a via whose last segment is shorter than this and
/// bends 20–90° to reach a via under KINK_OFFSET_MM off the previous
/// segment's line is an off-centre via kink.
const KINK_MM: f64 = 0.5;
const KINK_OFFSET_MM: f64 = 0.3;
/// Pass 33: a via-to-pad stub shorter than this whose entry segment misses
/// the pad's centre by more than STUB_OFFSET_MM is an off-centre stub
/// (/NRF_RESET at J7.3: 0.133 mm).
const STUB_MM: f64 = 2.0;
const STUB_OFFSET_MM: f64 = 0.05;
/// Pass 33: clearance assumed for a via's nearest legal site beside a pad,
/// and for a layer-hop link (the boards' net-class clearance).
pub(crate) const ASSUMED_CLEARANCE_MM: f64 = 0.2;
/// A via return is flagged as an overshoot when its via sits this much
/// beyond the nearest legal site past the pad.
const OVERSHOOT_EXCESS_MM: f64 = 0.15;
/// Pass 33: two vias of a net joined on one layer closer than this are a
/// layer hop even when a straight link on the other layer is not clear.
const HOP_MM: f64 = 3.0;
/// Review M3: a T-stub to a second via is shorter than this.
const T_STUB_MM: f64 = 1.0;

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
    /// Pass 33: 0.5–1 mm steps between opposite turns.
    pub stair_steps: Vec<(f64, f64)>,
    /// Pass 33: segments under TINY_MM (not inside a pad), with length.
    pub tiny_steps: Vec<(f64, f64, f64)>,
    /// Pass 33: off-centre via kinks and stubs: place, offset, kind.
    pub off_centre: Vec<(f64, f64, f64, &'static str)>,
    /// Pass 33: via returns past a pad beyond the nearest legal site:
    /// place, excess over that site.
    pub overshoots: Vec<(f64, f64, f64)>,
    /// Pass 33: two vias where one would do: midpoint.
    pub layer_hops: Vec<(f64, f64)>,
    /// Pass 33, information only: via returns to a pad at the nearest legal
    /// site (a pad that may carry no via and is boxed in on its layer, as
    /// the module's J7.3): place, gap beyond that site.
    pub returns_at_site: Vec<(f64, f64, f64)>,
}

impl ChainDefects {
    fn extend(&mut self, x: ChainDefects) {
        self.short_jogs.extend(x.short_jogs);
        self.acute.extend(x.acute);
        self.back_tracks.extend(x.back_tracks);
        self.stair_steps.extend(x.stair_steps);
        self.tiny_steps.extend(x.tiny_steps);
        self.off_centre.extend(x.off_centre);
        self.overshoots.extend(x.overshoots);
        self.layer_hops.extend(x.layer_hops);
        self.returns_at_site.extend(x.returns_at_site);
    }

    /// The per-net score: one per small defect, two per joint or extra via.
    pub(crate) fn score(&self) -> usize {
        self.short_jogs.len() + self.stair_steps.len() + self.tiny_steps.len() + self.off_centre.len() + 2 * (self.acute.len() + self.back_tracks.len() + self.overshoots.len() + self.layer_hops.len())
    }
}

/// Pass 33 (N8): the tolerance under 90° before a joint counts as acute: 1°,
/// or the angle 2 µm of coordinate rounding makes on the shorter segment.
fn acute_tolerance(a: f64, b: f64) -> f64 {
    let shorter = a.min(b).max(1e-6);
    (0.002f64 / shorter).atan().to_degrees().max(1.0)
}

/// Whether the turn a → b → c is an acute joint (interior under 90° less
/// the rounding tolerance).
fn is_acute(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> bool {
    let t = turn(a, b, c);
    t <= 150.0 && 180.0 - t < 90.0 - acute_tolerance(len(a, b), len(b, c))
}

/// Defects inside one chain, without board context (tests).
#[cfg(test)]
pub(crate) fn defects(c: &Chain) -> ChainDefects {
    defects_in(c, &c.points, &[])
}

/// Defects of a chain whose points may carry virtual pad-exit points at its
/// ends (`p`: the points to measure; segments wholly inside a same-net pad
/// in `in_pad` are not tiny steps).
fn defects_in(c: &Chain, p: &[(f64, f64)], in_pad: &[bool]) -> ChainDefects {
    let _ = c;
    let mut d = ChainDefects::default();
    let n = p.len();
    for i in 1..n.saturating_sub(1) {
        let t = turn(p[i - 1], p[i], p[i + 1]);
        if t > 150.0 {
            d.back_tracks.push(p[i]);
        } else if is_acute(p[i - 1], p[i], p[i + 1]) {
            d.acute.push((p[i].0, p[i].1, r3(180.0 - t)));
        }
    }
    // A short segment with turns of opposite hand at its two ends: a zig-zag
    // or a staircase step (review M2). Two turns of the same hand are a
    // chamfered corner (two 45° bends, TI SCAA082A §2.5), not a jog; a pad
    // escape at a chain end is not one either (unless the pad's own exit
    // direction makes it one, Pass 33).
    for i in 0..n.saturating_sub(1) {
        let l = len(p[i], p[i + 1]);
        let mid = ((p[i].0 + p[i + 1].0) / 2.0, (p[i].1 + p[i + 1].1) / 2.0);
        if l < TINY_MM {
            if !in_pad.get(i).copied().unwrap_or(false) && l > 1e-6 {
                d.tiny_steps.push((mid.0, mid.1, r3(l)));
            }
            continue;
        }
        if is_jog(p, i) {
            d.short_jogs.push(mid);
        } else if is_stair(p, i) {
            d.stair_steps.push(mid);
        }
    }
    d
}

/// Segment `i` is a stair-step (Pass 33): JOG_MM up to STAIR_MM long,
/// between two turns of opposite hand of at least STAIR_TURN_DEG.
pub(crate) fn is_stair(p: &[(f64, f64)], i: usize) -> bool {
    if i == 0 || i + 2 >= p.len() {
        return false;
    }
    let l = len(p[i], p[i + 1]);
    if !(JOG_MM..STAIR_MM).contains(&l) {
        return false;
    }
    let (before, after) = (signed_turn(p[i - 1], p[i], p[i + 1]), signed_turn(p[i], p[i + 1], p[i + 2]));
    before.abs() >= STAIR_TURN_DEG && after.abs() >= STAIR_TURN_DEG && before.signum() != after.signum()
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
    if i == 0 || i + 2 >= p.len() || len(p[i], p[i + 1]) >= JOG_MM || len(p[i], p[i + 1]) < TINY_MM {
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
    let pads = crate::tools::fanout::copper_pads(tree);
    let mut out: BTreeMap<String, ChainDefects> = BTreeMap::new();
    for ((net, node), list) in &at {
        if list.len() != 2 || !pinned.contains(node) || list[0].0 == list[1].0 {
            continue;
        }
        let far = |(i, e): (usize, usize)| if e == 0 { segs[i].b } else { segs[i].a };
        let here = |(i, e): (usize, usize)| if e == 0 { segs[i].a } else { segs[i].b };
        let (a, b, c) = (far(list[0]), here(list[0]), far(list[1]));
        // Pass 33 (N8): a joint inside a pad of its net is in the pad's
        // copper: the router's snap to the pad centre (eth /PHY_XI's 0.05 mm
        // step at C42.1) or two tracks leaving one pad, not a track corner.
        let layer = &segs[list[0].0].layer;
        if pad_at(&pads, net, layer, b).is_some() {
            continue;
        }
        let t = turn(a, b, c);
        let d = out.entry(net.clone()).or_default();
        if t > 150.0 {
            d.back_tracks.push(b);
        } else if is_acute(a, b, c) {
            d.acute.push((b.0, b.1, r3(180.0 - t)));
        }
    }
    out
}

/// A via: net, centre, diameter.
type Via = (String, (f64, f64), f64);

fn board_vias(tree: &SexpNode) -> Vec<Via> {
    tree.children()
        .unwrap_or(&[])
        .iter()
        .filter(|n| n.head() == Some("via"))
        .filter_map(|v| Some((child(v, "net").and_then(|n| atom(n, 1)).unwrap_or("").to_string(), point(v, "at")?, child(v, "size").and_then(|n| atom(n, 1))?.parse().ok()?)))
        .collect()
}

/// Nets that carry a copper pour (planes): their many vias are the fan-out's.
fn zone_nets(tree: &SexpNode) -> BTreeSet<String> {
    tree.children()
        .unwrap_or(&[])
        .iter()
        .filter(|n| n.head() == Some("zone"))
        .filter_map(|z| child(z, "net_name").or_else(|| child(z, "net")).and_then(|n| atom(n, 1)).map(str::to_string))
        .filter(|n| !n.is_empty())
        .collect()
}

fn near(a: (f64, f64), b: (f64, f64)) -> bool {
    len(a, b) < 1e-3
}

/// Distance from `q` to the infinite line through `a` and `b`.
fn line_distance(q: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let u = dir(a, b);
    ((q.0 - a.0) * u.1 - (q.1 - a.1) * u.0).abs()
}

/// The SMD pad of `net` on `layer` containing `p`.
fn pad_at<'a>(pads: &'a [crate::tools::fanout::CopperPad], net: &str, layer: &str, p: (f64, f64)) -> Option<&'a crate::tools::fanout::CopperPad> {
    pads.iter().find(|pad| pad.net.as_deref() == Some(net) && (!pad.smd || pad.layer == layer) && crate::tools::fanout::point_in_polygon(p, &pad.outline))
}

/// Pass 33: an elongated SMD pad's exit direction: its long axis, pointing
/// away from its footprint's centre (KiCad's angle: counter-clockwise on a
/// y-down board). `None` for round or square pads, or a pad at the centre.
fn pad_exit(pad: &crate::tools::fanout::CopperPad) -> Option<(f64, f64)> {
    let (w, h) = pad.size;
    if !pad.smd || w.max(h) < 1.2 * w.min(h) {
        return None;
    }
    let a = pad.angle.to_radians();
    let axis = if w >= h { (a.cos(), -a.sin()) } else { (a.sin(), a.cos()) };
    let out = (pad.center.0 - pad.footprint_center.0, pad.center.1 - pad.footprint_center.1);
    let along = out.0 * axis.0 + out.1 * axis.1;
    if along.abs() < 1e-3 {
        return None;
    }
    Some(if along > 0.0 { axis } else { (-axis.0, -axis.1) })
}

/// Pass 33: the chain's points with a virtual first (last) point along its
/// pad's exit direction when the chain leaves (enters) an elongated SMD pad
/// 30–90° off that direction: a sideways exit is then a turn, so a step
/// after it is a jog or a stair.
fn with_pad_exits(c: &Chain, pads: &[crate::tools::fanout::CopperPad]) -> (Vec<(f64, f64)>, usize) {
    let p = &c.points;
    let mut out = p.clone();
    let mut offset = 0;
    if p.len() < 2 {
        return (out, 0);
    }
    let angle = |u: (f64, f64), v: (f64, f64)| (u.0 * v.0 + u.1 * v.1).clamp(-1.0, 1.0).acos().to_degrees();
    if let Some(exit) = pad_at(pads, &c.net, &c.layer, p[0]).and_then(pad_exit) {
        let a = angle(exit, dir(p[0], p[1]));
        if (30.0..=90.0 + 1e-6).contains(&a) {
            out.insert(0, (p[0].0 - exit.0 * 0.5, p[0].1 - exit.1 * 0.5));
            offset = 1;
        }
    }
    let k = p.len() - 1;
    if let Some(exit) = pad_at(pads, &c.net, &c.layer, p[k]).and_then(pad_exit) {
        let a = angle((-exit.0, -exit.1), dir(p[k - 1], p[k]));
        if (30.0..=90.0 + 1e-6).contains(&a) {
            out.push((p[k].0 - exit.0 * 0.5, p[k].1 - exit.1 * 0.5));
        }
    }
    (out, offset)
}

/// One chain's defects with the board around it: pad exits, in-pad tiny
/// steps, off-centre via kinks and stubs (Pass 33). Used by the metric and
/// by tidy_routes to decide whether an edit removes defects (P31 N4).
pub(crate) fn chain_defects(c: &Chain, pads: &[crate::tools::fanout::CopperPad], vias: &[Via]) -> ChainDefects {
    let via_at = |net: &str, q: (f64, f64)| vias.iter().find(|v| v.0 == net && near(v.1, q));
    let (pts, offset) = with_pad_exits(c, pads);
    let in_pad: Vec<bool> = pts
        .windows(2)
        .enumerate()
        .map(|(i, w)| {
            // Virtual segments are never tiny steps.
            if i < offset || i >= offset + c.points.len() - 1 {
                return true;
            }
            pads.iter().any(|pad| pad.net.as_deref() == Some(c.net.as_str()) && (!pad.smd || pad.layer == c.layer) && crate::tools::fanout::point_in_polygon(w[0], &pad.outline) && crate::tools::fanout::point_in_polygon(w[1], &pad.outline))
        })
        .collect();
    let mut d = defects_in(c, &pts, &in_pad);
    let p = &c.points;
    let n = p.len();
    // (a) A bend just before a via to reach it off the track's line.
    for end in [0usize, 1] {
        let (v, last, prev) = if end == 0 { (p[0], p.get(1), p.get(2)) } else { (p[n - 1], n.checked_sub(2).map(|i| &p[i]), n.checked_sub(3).map(|i| &p[i])) };
        let (Some(&last), Some(&prev)) = (last, prev) else { continue };
        if via_at(&c.net, v).is_none() {
            continue;
        }
        let l = len(last, v);
        let t = turn(prev, last, v);
        let offset = line_distance(v, prev, last);
        if (TINY_MM..KINK_MM).contains(&l) && (20.0..=90.0 + 1e-6).contains(&t) && offset < KINK_OFFSET_MM {
            d.off_centre.push((v.0, v.1, r3(offset), "kink_into_via"));
        }
    }
    // (b) A short via-to-pad stub entering the pad slightly off its centre
    // line (a sloppy via, as J7.3's 0.133 mm). Review M3: not a via inside a
    // pad (an exposed pad's via grid links its own vias), and not a large
    // offset (a fan-out dog-leg turns on purpose: eth U1.74 0.448 mm).
    let length: f64 = p.windows(2).map(|w| len(w[0], w[1])).sum();
    if n >= 2 && length < STUB_MM {
        for (v, e, entry_from) in [(p[0], p[n - 1], p[n - 2]), (p[n - 1], p[0], p[1])] {
            if via_at(&c.net, v).is_none() || pad_at(pads, &c.net, &c.layer, v).is_some() {
                continue;
            }
            if let Some(pad) = pad_at(pads, &c.net, &c.layer, e) {
                let offset = line_distance(pad.center, entry_from, e);
                if offset > STUB_OFFSET_MM && offset < KINK_OFFSET_MM && len(pad.center, e) > 1e-3 {
                    d.off_centre.push((v.0, v.1, r3(offset), "via_stub_off_pad_centre"));
                }
            }
        }
    }
    d
}

/// Pass 33: the defects that need the board: pad exits, in-pad tiny steps,
/// off-centre via kinks and stubs, via overshoots past a pad, layer hops.
/// Per net, merged with each chain's own defects.
pub(crate) fn board_defects(tree: &SexpNode) -> BTreeMap<String, ChainDefects> {
    let all = chains(tree);
    let pads = crate::tools::fanout::copper_pads(tree);
    let vias = board_vias(tree);
    let segs = segments(tree);
    let mut out: BTreeMap<String, ChainDefects> = BTreeMap::new();
    for c in &all {
        let d = chain_defects(c, &pads, &vias);
        out.entry(c.net.clone()).or_default().extend(d);
    }
    // Via returns: one segment per layer at a via, reversing (> 150°), and
    // the returning leg's chain ends in a pad.
    for (net, at, size) in &vias {
        let touching: Vec<&Seg> = segs.iter().filter(|s| &s.net == net && (near(s.a, *at) || near(s.b, *at))).collect();
        if touching.len() != 2 || touching[0].layer == touching[1].layer {
            continue;
        }
        let far = |s: &Seg| if near(s.a, *at) { s.b } else { s.a };
        let (f0, f1) = (far(touching[0]), far(touching[1]));
        if turn(f0, *at, f1) <= 150.0 {
            continue;
        }
        for (arrive, leave) in [(touching[0], touching[1]), (touching[1], touching[0])] {
            let Some(chain) = all.iter().find(|c| c.uuids.contains(&leave.uuid)) else { continue };
            // The return is a short stub back to the pad (a long leg to a
            // far pad is the route itself, not a return past it).
            if chain.points.windows(2).map(|w| len(w[0], w[1])).sum::<f64>() >= STUB_MM {
                continue;
            }
            let end = if near(chain.points[0], *at) { *chain.points.last().unwrap() } else { chain.points[0] };
            let Some(pad) = pad_at(&pads, net, &leave.layer, end) else { continue };
            let arrival = dir(far(arrive), *at);
            let past = (at.0 - pad.center.0) * arrival.0 + (at.1 - pad.center.1) * arrival.1;
            if past <= 0.0 {
                continue;
            }
            let m = pad.outline.len();
            let gap = (0..m).map(|i| seg_point_distance(*at, pad.outline[i], pad.outline[(i + 1) % m])).fold(f64::INFINITY, f64::min) - size / 2.0;
            let excess = gap - ASSUMED_CLEARANCE_MM;
            if excess > OVERSHOOT_EXCESS_MM {
                out.entry(net.clone()).or_default().overshoots.push((at.0, at.1, r3(excess)));
            } else {
                out.entry(net.clone()).or_default().returns_at_site.push((at.0, at.1, r3(excess.max(0.0))));
            }
        }
    }
    // Layer hops: two vias of a pour-less net joined on one layer, both
    // with copper on another, where a straight link on that other layer
    // keeps the clearance: one via could serve both branches.
    let planes = zone_nets(tree);
    let mut by_net: BTreeMap<&str, Vec<&Via>> = BTreeMap::new();
    for v in &vias {
        if !v.0.is_empty() && !planes.contains(&v.0) {
            by_net.entry(v.0.as_str()).or_default().push(v);
        }
    }
    for (net, vs) in by_net {
        if vs.len() < 2 || vs.len() > 12 {
            continue;
        }
        let layers_at = |q: (f64, f64)| -> BTreeSet<&str> { segs.iter().filter(|s| s.net == net && (near(s.a, q) || near(s.b, q))).map(|s| s.layer.as_str()).collect() };
        for i in 0..vs.len() {
            for j in i + 1..vs.len() {
                let (a, b) = (vs[i].1, vs[j].1);
                let (la, lb) = (layers_at(a), layers_at(b));
                let common: Vec<&str> = la.intersection(&lb).copied().collect();
                if common.len() < 2 {
                    continue;
                }
                let joined: Vec<&str> = common.iter().copied().filter(|l| joined_on(&segs, &pads, &vias, net, l, a, b)).collect();
                let Some(&on) = joined.first() else { continue };
                let width = segs.iter().filter(|s| s.net == net).map(|s| s.width).fold(0.0f64, f64::max).max(0.1);
                // Review M3: a via that is a pad's own (inside the pad, or
                // a short stub to it on the other layer) is needed: one via
                // per pad (eth /RP_1V1, one per decoupling cap).
                let own_pad_via = |q: (f64, f64)| pads.iter().any(|p| p.net.as_deref() == Some(net) && crate::tools::fanout::point_in_polygon(q, &p.outline))
                    || all.iter().any(|c| c.net == net && c.layer != on && (near(c.points[0], q) || near(*c.points.last().unwrap(), q)) && c.points.windows(2).map(|w| len(w[0], w[1])).sum::<f64>() < STUB_MM && [c.points[0], *c.points.last().unwrap()].iter().any(|e| pad_at(&pads, net, &c.layer, *e).is_some()));
                if own_pad_via(a) || own_pad_via(b) {
                    continue;
                }
                let clear = common.iter().filter(|l| **l != on && !joined.contains(l)).any(|l| {
                    pad_clearance(&[a, b], width, l, net, &pads, &segs, &vias) >= ASSUMED_CLEARANCE_MM - 1e-6
                });
                // A second via hung off a T on the joining layer by a short
                // stub, this close to the first: one layer change at the
                // branch point serves both (module /NRF_RESET on the
                // 2026-11-27 autorouted board: 2.4 mm apart, a 0.64 mm
                // T-stub), even where a straight link is not clear. Review
                // M3: vias that a bridge joins over or under another net's
                // copper (no T, no clear link) are needed, not flagged.
                let t_stub = |q: (f64, f64)| {
                    let at_q: Vec<&Seg> = segs.iter().filter(|s| s.net == net && s.layer == on && (near(s.a, q) || near(s.b, q))).collect();
                    at_q.len() == 1 && {
                        let s = at_q[0];
                        let t = if near(s.a, q) { s.b } else { s.a };
                        len(s.a, s.b) < T_STUB_MM && segs.iter().filter(|x| x.net == net && x.layer == on && (near(x.a, t) || near(x.b, t))).count() >= 3
                    }
                };
                if clear || (len(a, b) < HOP_MM && (t_stub(a) || t_stub(b))) {
                    out.entry(net.to_string()).or_default().layer_hops.push(((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0));
                }
            }
        }
    }
    out
}

/// Whether two vias of `net` are joined by its copper on `layer` without
/// passing a pad or another via.
fn joined_on(segs: &[Seg], pads: &[crate::tools::fanout::CopperPad], vias: &[Via], net: &str, layer: &str, a: (f64, f64), b: (f64, f64)) -> bool {
    let on: Vec<&Seg> = segs.iter().filter(|s| s.net == net && s.layer == layer).collect();
    let stop = |q: (f64, f64)| vias.iter().any(|v| v.0 == net && near(v.1, q) && !near(q, a)) || pad_at(pads, net, layer, q).is_some();
    let mut seen: Vec<(f64, f64)> = vec![a];
    let mut queue = vec![a];
    while let Some(q) = queue.pop() {
        for s in &on {
            let next = if near(s.a, q) { s.b } else if near(s.b, q) { s.a } else { continue };
            if near(next, b) {
                return true;
            }
            if seen.iter().any(|x| near(*x, next)) || stop(next) {
                continue;
            }
            seen.push(next);
            queue.push(next);
        }
        if seen.len() > 400 {
            break;
        }
    }
    false
}

pub(crate) fn route_quality(tree: &SexpNode, limit: usize) -> Value {
    let all = chains(tree);
    let mut pinned = pinned_turns(tree);
    let mut board = board_defects(tree);
    let mut by_net: BTreeMap<String, Vec<&Chain>> = BTreeMap::new();
    for c in &all {
        by_net.entry(c.net.clone()).or_default().push(c);
    }
    let mut rows = Vec::new();
    let (mut jogs, mut acute, mut backs) = (0, 0, 0);
    let mut total = ChainDefects::default();
    for (net, cs) in &by_net {
        let mut d = pinned.remove(net).unwrap_or_default();
        d.extend(board.remove(net).unwrap_or_default());
        let (mut segs, mut length, mut detour, mut locked) = (0usize, 0.0f64, 1.0f64, true);
        for c in cs {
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
        let score = d.score();
        let xy = |v: &Vec<(f64, f64)>| v.iter().take(6).map(|p| json!([r3(p.0), r3(p.1)])).collect::<Vec<_>>();
        rows.push((score, json!({
            "net": net,
            "segments": segs,
            "length_mm": r3(length),
            "short_jogs": d.short_jogs.len(),
            "stair_steps": d.stair_steps.len(),
            "tiny_steps": d.tiny_steps.len(),
            "acute_joints": d.acute.len(),
            "back_tracks": d.back_tracks.len(),
            "off_centre_vias": d.off_centre.len(),
            "via_overshoots": d.overshoots.len(),
            "layer_hops": d.layer_hops.len(),
            "worst_detour_ratio": r3(detour),
            "defect_score": score,
            "locked": locked,
            "at": {
                "short_jogs": xy(&d.short_jogs),
                "stair_steps": xy(&d.stair_steps),
                "tiny_steps": d.tiny_steps.iter().take(6).map(|p| json!({"x": r3(p.0), "y": r3(p.1), "length_mm": p.2})).collect::<Vec<_>>(),
                "acute_joints": d.acute.iter().take(6).map(|p| json!({"x": r3(p.0), "y": r3(p.1), "interior_deg": p.2})).collect::<Vec<_>>(),
                "back_tracks": xy(&d.back_tracks),
                "off_centre_vias": d.off_centre.iter().take(6).map(|p| json!({"x": r3(p.0), "y": r3(p.1), "offset_mm": p.2, "kind": p.3})).collect::<Vec<_>>(),
                "via_overshoots": d.overshoots.iter().take(6).map(|p| json!({"x": r3(p.0), "y": r3(p.1), "beyond_nearest_site_mm": p.2})).collect::<Vec<_>>(),
                "layer_hops": xy(&d.layer_hops),
                "via_returns_at_nearest_site": d.returns_at_site.iter().take(6).map(|p| json!({"x": r3(p.0), "y": r3(p.1), "beyond_nearest_site_mm": p.2})).collect::<Vec<_>>(),
            }
        })));
        total.extend(d);
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1["net"].as_str().cmp(&b.1["net"].as_str())));
    let flagged: Vec<Value> = rows.iter().filter(|r| r.0 > 0).take(limit).map(|r| r.1.clone()).collect();
    json!({
        "segments": all.iter().map(|c| c.points.len() - 1).sum::<usize>(),
        "short_jogs": jogs,
        "stair_steps": total.stair_steps.len(),
        "tiny_steps": total.tiny_steps.len(),
        "acute_joints": acute,
        "back_tracks": backs,
        "off_centre_vias": total.off_centre.len(),
        "via_overshoots": total.overshoots.len(),
        "layer_hops": total.layer_hops.len(),
        "via_returns_at_nearest_site": total.returns_at_site.len(),
        "defect_score": rows.iter().map(|r| r.0).sum::<usize>(),
        "nets_flagged": rows.iter().filter(|r| r.0 > 0).count(),
        "nets": flagged,
        "definitions": format!("short jog: a segment {TINY_MM}–{JOG_MM} mm between two turns of opposite hand (a zig-zag or staircase step; a chamfered corner, two turns the same way, is not one); stair-step: the same at {JOG_MM}–{STAIR_MM} mm with both turns at least {STAIR_TURN_DEG}°; a chain leaving or entering an elongated SMD pad 30–90° off the pad's exit direction (its long axis, away from the part) counts that direction as a segment, so a sideways pad exit followed by a step is a jog or stair; tiny step: a segment under {TINY_MM} mm not wholly inside a pad of its net; acute joint: interior under 90° less max(1°, the angle 2 µm makes on the shorter segment); a joint inside a pad of its net (the router's pad snap, or two tracks leaving one pad) is not a track corner and not counted; back-track: a turn over 150°; off-centre via: a bend under {KINK_MM} mm before a via to reach it under {KINK_OFFSET_MM} mm off the track's line, or a via-to-pad stub under {STUB_MM} mm entering the pad {STUB_OFFSET_MM}–{KINK_OFFSET_MM} mm off its centre (a via inside the pad and a larger, deliberate dog-leg are not); via overshoot: a via where the route reverses to return to a pad it passed, sited over {OVERSHOOT_EXCESS_MM} mm beyond the nearest legal site (pad edge + {ASSUMED_CLEARANCE_MM} mm + via radius); layer hop: two vias of a net without a pour, neither a pad's own via (inside the pad, or a stub to it), joined on one layer without passing a pad, both with copper on another layer, where a straight link between them on that other layer keeps {ASSUMED_CLEARANCE_MM} mm clearance, or where one hangs off a T on the joining layer by a stub under {T_STUB_MM} mm within {HOP_MM} mm of the other (one via could serve both); detour ratio: chain length over its end-to-end distance; defect_score: jogs + stairs + tiny + off-centre + 2 × (acute + back-tracks + overshoots + hops)"),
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
    /// Pass 33 (P31 N4): the chain's defect score before and after; an
    /// edit is planned only when it falls.
    pub defects_before: usize,
    pub defects_after: usize,
    /// Review Q6: the new path's shape (form, length, angle).
    pub shape: Value,
    /// Final check N1: what identifies this edit in `tidy_routes`' memory
    /// ([`edit_key`]): its net, the copper it replaces and the path planned
    /// first. Fixed at planning; a fallback path keeps it.
    pub key: String,
}

/// Final check N1: an edit's identity for the convergence memory, so a
/// refusal is remembered for that edit, not for its whole net. The net, the
/// KIIDs it removes (sorted) and the first planned path, to the micrometre.
pub(crate) fn edit_key(net: &str, remove: &[String], path: &[(f64, f64)]) -> String {
    let mut ids: Vec<&str> = remove.iter().map(String::as_str).collect();
    ids.sort_unstable();
    let pts: Vec<String> = path.iter().map(|p| format!("{:.3},{:.3}", p.0, p.1)).collect();
    format!("{net}|{}|{}", ids.join(","), pts.join(";"))
}

/// Where a chain's first defect is.
fn first_defect(d: &ChainDefects) -> Option<(f64, f64)> {
    d.short_jogs.first().copied()
        .or_else(|| d.stair_steps.first().copied())
        .or_else(|| d.tiny_steps.first().map(|t| (t.0, t.1)))
        .or_else(|| d.off_centre.first().map(|t| (t.0, t.1)))
        .or_else(|| d.acute.first().map(|t| (t.0, t.1)))
        .or_else(|| d.back_tracks.first().copied())
}

/// The kind of defect an edit removed (the first class whose count fell).
fn removed_kind(before: &ChainDefects, after: &ChainDefects) -> &'static str {
    if after.back_tracks.len() < before.back_tracks.len() {
        "back_track"
    } else if after.acute.len() < before.acute.len() {
        "acute_joint"
    } else if after.off_centre.len() < before.off_centre.len() {
        "off_centre_via"
    } else if after.tiny_steps.len() < before.tiny_steps.len() {
        "tiny_steps"
    } else if after.stair_steps.len() < before.stair_steps.len() {
        "stair_steps"
    } else {
        "short_jogs"
    }
}

/// The board around a chain, for the optimiser.
pub(crate) struct Around<'a> {
    pub pads: &'a [crate::tools::fanout::CopperPad],
    pub tracks: &'a [Seg],
    pub vias: &'a [Via],
}

/// A chain re-laid by [`optimise_chain`]: its new points, the in-pad tail
/// segments it makes redundant, and the defect score before and after.
#[derive(Debug, Clone)]
pub(crate) struct Optimised {
    pub points: Vec<(f64, f64)>,
    pub extra_remove: Vec<String>,
    pub score_before: usize,
    pub score_after: usize,
}

fn merge_collinear(p: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(p.len());
    for q in p {
        if merged.last().is_some_and(|l| len(*l, q) < 1e-6) {
            continue;
        }
        merged.push(q);
        while merged.len() >= 3 {
            let k = merged.len();
            if turn(merged[k - 3], merged[k - 2], merged[k - 1]) < 0.01 {
                merged.remove(k - 2);
            } else {
                break;
            }
        }
    }
    merged
}

/// Pass 33 (items 2–3, P31 N4, board run N11): re-lay one chain so that it
/// has fewer defects by the metric, never longer, never closer to another
/// net than the router left it (or 0.2 mm clear anyway).
///
/// The search is KiCad's push-and-shove optimizer's `mergeFull`
/// (`kicad-10-0-8-pns-optimizer-cpp` 544–581, 683–750): for every span of
/// the chain, longest first, try a bypass between its two ends and keep the
/// first that is clear and better, then start again until nothing improves.
/// Bypasses: the direct segment when the span is the whole chain between
/// two pads or vias (`allow_direct`; the hand-routed /NRF_SWDIO is one),
/// then the straight, one-bend (the one leaving along the pad's exit first,
/// "stub + 45°") and two-bend octilinear runs. Sub-spans give the partial
/// straightening a boxed-in window allows (PNS `tightenSegment`,
/// Freerouting `PullTightAlgo45`, docdb `freerouting-2-3-0-pulltightalgo45-java`).
/// A chain end inside a pad but off its centre may move to the centre; the
/// segments wholly inside that pad then go (they connect nothing the pad
/// does not).
pub(crate) fn optimise_chain(c: &Chain, around: &Around, allow_direct: bool) -> Option<Optimised> {
    let result = optimise_chain_with(c, around, allow_direct, true);
    if allow_direct {
        return result;
    }
    // Final check N4: `any_angle: false` plans no off-octilinear segment the
    // chain did not already have. Moving an end inside a pad to its centre
    // can skew the end segment (module /SWCLK 141.8°, /NRF_RESET −11.5°):
    // then the chain is planned again with its ends where they are, and
    // dropped if that still skews a segment.
    let new_skew = |o: &Optimised| {
        o.points.windows(2).any(|w| !octilinear(w[0], w[1]) && !c.points.windows(2).any(|v| (near(v[0], w[0]) && near(v[1], w[1])) || (near(v[0], w[1]) && near(v[1], w[0]))))
    };
    match result {
        Some(o) if !new_skew(&o) => Some(o),
        _ => optimise_chain_with(c, around, false, false).filter(|o| !new_skew(o)),
    }
}

fn optimise_chain_with(c: &Chain, around: &Around, allow_direct: bool, move_ends: bool) -> Option<Optimised> {
    let score = |pts: &[(f64, f64)]| chain_defects(&Chain { points: pts.to_vec(), ..c.clone() }, around.pads, around.vias).score();
    let before = score(&c.points);
    if before == 0 || c.points.len() < 2 {
        return None;
    }
    let terminal = |q: (f64, f64)| pad_at(around.pads, &c.net, &c.layer, q).is_some() || around.vias.iter().any(|v| v.0 == c.net && near(v.1, q));
    let mut p = c.points.clone();
    let mut extra = Vec::new();
    let mut moved = 0.0;
    // Ends inside a pad, off its centre: move them to the centre.
    for end in [0usize, 1].into_iter().filter(|_| move_ends) {
        let k = if end == 0 { 0 } else { p.len() - 1 };
        if let Some(pad) = pad_at(around.pads, &c.net, &c.layer, p[k]) {
            if len(pad.center, p[k]) > 1e-3 && pad.smd {
                let inside: Vec<String> = around
                    .tracks
                    .iter()
                    .filter(|t| t.net == c.net && t.layer == c.layer && !t.locked && !c.uuids.contains(&t.uuid))
                    .filter(|t| crate::tools::fanout::point_in_polygon(t.a, &pad.outline) && crate::tools::fanout::point_in_polygon(t.b, &pad.outline))
                    .map(|t| t.uuid.clone())
                    .collect();
                moved += len(p[k], pad.center);
                p[k] = pad.center;
                extra.extend(inside);
            }
        }
    }
    let both_terminal = terminal(p[0]) && terminal(*p.last().unwrap());
    let exit_first = pad_at(around.pads, &c.net, &c.layer, p[0]).and_then(pad_exit);
    let mut current = score(&p);
    for _ in 0..24 {
        let n = p.len();
        let mut next: Option<Vec<(f64, f64)>> = None;
        'search: for step in (1..n).rev() {
            for i in 0..n - step {
                let j = i + step;
                let old = &p[i..=j];
                let mut cands: Vec<Vec<(f64, f64)>> = Vec::new();
                let direct_ok = allow_direct && i == 0 && j == n - 1 && both_terminal && !octilinear(p[i], p[j]);
                if direct_ok {
                    cands.push(vec![p[i], p[j]]);
                }
                let mut oct = candidates(p[i], p[j]);
                if let (0, Some(exit)) = (i, exit_first) {
                    // Stub + 45°: the bypass leaving along the pad's exit first.
                    oct.sort_by_key(|cand| {
                        let d = dir(cand[0], cand[1]);
                        if d.0 * exit.0 + d.1 * exit.1 > 0.99 { 0 } else { 1 }
                    });
                }
                cands.extend(oct.into_iter().filter(|cand| octilinear_path(cand)));
                // Every bypass of this span that is clear, touches no other
                // copper of its own net (review L8) and lowers the score;
                // the lowest score wins, and on a tie an octilinear one
                // beats the direct segment (user decision Q6, 2026-11-28:
                // the direct segment only where octilinear cannot reach the
                // same score).
                // Preference on equal score: a clean octilinear run (every
                // leg at least JOG_MM), then the direct segment, then an
                // octilinear run with a short leg (a dog-leg into a pad or
                // via, the 27 of 32 cases of the decision's measurement).
                let mut best: Option<(usize, u8, Vec<(f64, f64)>)> = None;
                for cand in cands {
                    if cand.len() > old.len() || (cand.len() == old.len() && step > 1 && cand == old) || path_len(&cand) > path_len(old) + 1e-6 {
                        continue;
                    }
                    let mut trial = p[..i].to_vec();
                    trial.extend(cand.iter().copied());
                    trial.extend_from_slice(&p[j + 1..]);
                    let trial = merge_collinear(trial);
                    let s = score(&trial);
                    if s >= current {
                        continue;
                    }
                    let pref: u8 = if !octilinear_path(&cand) {
                        1
                    } else if cand.windows(2).all(|w| len(w[0], w[1]) >= JOG_MM - 1e-9) {
                        0
                    } else {
                        2
                    };
                    if best.as_ref().is_some_and(|(bs, bp, _)| (*bs, *bp) <= (s, pref)) {
                        continue;
                    }
                    let floor = pad_clearance(old, c.width, &c.layer, &c.net, around.pads, around.tracks, around.vias).min(0.2) - 1e-6;
                    if pad_clearance(&cand, c.width, &c.layer, &c.net, around.pads, around.tracks, around.vias) < floor {
                        continue;
                    }
                    if touches_own_net(&cand, c, around) {
                        continue;
                    }
                    best = Some((s, pref, trial));
                }
                if let Some((s, _, trial)) = best {
                    next = Some(trial);
                    current = s;
                    break 'search;
                }
            }
        }
        match next {
            Some(q) => p = q,
            None => break,
        }
    }
    (current < before && path_len(&p) <= path_len(&c.points) + moved + 1e-6).then_some(Optimised { points: p, extra_remove: extra, score_before: before, score_after: current })
}

/// The Pass 31 window tidy of one chain (each jog or bad-turn window
/// replaced by its first clear octilinear run), kept as the last
/// alternative when DRC refuses the optimiser's results, and only when it
/// lowers the chain's defect score.
pub(crate) fn windows_tidy(c: &Chain, around: &Around) -> Option<Vec<(f64, f64)>> {
    let score = |pts: &[(f64, f64)]| chain_defects(&Chain { points: pts.to_vec(), ..c.clone() }, around.pads, around.vias).score();
    let mut p = c.points.clone();
    let mut changed = false;
    for (s, e, cands) in chain_windows(c).into_iter().rev() {
        let old = &c.points[s..=e];
        let floor = pad_clearance(old, c.width, &c.layer, &c.net, around.pads, around.tracks, around.vias).min(0.2) - 1e-6;
        if let Some(first) = cands.into_iter().find(|cand| pad_clearance(cand, c.width, &c.layer, &c.net, around.pads, around.tracks, around.vias) >= floor) {
            let mut next = p[..s].to_vec();
            next.extend(first);
            next.extend_from_slice(&p[e + 1..]);
            p = next;
            changed = true;
        }
    }
    let p = merge_collinear(p);
    (changed && score(&p) < score(&c.points)).then_some(p)
}

/// Per net, the defect score of the board (the metric's per-net score).
pub(crate) fn net_scores(tree: &SexpNode) -> BTreeMap<String, usize> {
    let mut d = pinned_turns(tree);
    for (net, x) in board_defects(tree) {
        d.entry(net).or_default().extend(x);
    }
    d.into_iter().map(|(n, x)| (n, x.score())).collect()
}

/// Review L8: whether a bypass runs over its own net's copper other than at
/// its two ends: a pad (one the ends are not in), a via, or a track that is
/// not the chain's own (a junction or loop DRC does not see).
fn touches_own_net(cand: &[(f64, f64)], c: &Chain, around: &Around) -> bool {
    let (s, e) = (cand[0], *cand.last().unwrap());
    let at_end = |q: (f64, f64)| len(q, s) < 1e-3 || len(q, e) < 1e-3;
    let samples: Vec<(f64, f64)> = cand
        .windows(2)
        .flat_map(|w| {
            let n = ((len(w[0], w[1]) / 0.02).ceil() as usize).clamp(1, 5000);
            (0..=n).map(move |k| {
                let t = k as f64 / n as f64;
                (w[0].0 + t * (w[1].0 - w[0].0), w[0].1 + t * (w[1].1 - w[0].1))
            })
        })
        .collect();
    let half = c.width / 2.0;
    for v in around.vias.iter().filter(|v| v.0 == c.net && !at_end(v.1)) {
        if cand.windows(2).any(|w| seg_point_distance(v.1, w[0], w[1]) < v.2 / 2.0 + half - 1e-6) {
            return true;
        }
    }
    for pad in around.pads.iter().filter(|p| p.net.as_deref() == Some(c.net.as_str()) && (!p.smd || p.layer == c.layer)) {
        if crate::tools::fanout::point_in_polygon(s, &pad.outline) || crate::tools::fanout::point_in_polygon(e, &pad.outline) {
            continue;
        }
        let m = pad.outline.len();
        if samples.iter().any(|q| crate::tools::fanout::point_in_polygon(*q, &pad.outline) || (0..m).any(|i| seg_point_distance(*q, pad.outline[i], pad.outline[(i + 1) % m]) < half - 1e-6)) {
            return true;
        }
    }
    for t in around.tracks.iter().filter(|t| t.net == c.net && t.layer == c.layer && !c.uuids.contains(&t.uuid)) {
        // A track touching an end is the junction the chain already has (or
        // an in-pad tail that goes with it).
        if [t.a, t.b].iter().any(|q| len(*q, s) < c.width || len(*q, e) < c.width) {
            continue;
        }
        if samples.iter().any(|q| seg_point_distance(*q, t.a, t.b) < half + t.width / 2.0 - 1e-6) {
            return true;
        }
    }
    false
}

/// Review Q6: a re-laid path's shape for the response: `direct` (it holds a
/// segment off the octilinear directions), `stub+45` (a one-bend run whose
/// first leg leaves along the pad's exit) or `octilinear`; its length and
/// the largest angle of a segment off the nearest 45° direction.
fn shape_of(points: &[(f64, f64)], exit: Option<(f64, f64)>) -> Value {
    let off_axis = |a: (f64, f64), b: (f64, f64)| {
        let deg = (b.1 - a.1).atan2(b.0 - a.0).to_degrees().rem_euclid(45.0);
        deg.min(45.0 - deg)
    };
    let worst = points.windows(2).map(|w| off_axis(w[0], w[1])).fold(0.0f64, f64::max);
    let form = if !octilinear_path(points) {
        "direct"
    } else if points.len() == 3 && exit.is_some_and(|x| { let d = dir(points[0], points[1]); d.0 * x.0 + d.1 * x.1 > 0.99 }) && !octilinear_axis(points[1], points[2]) {
        "stub+45"
    } else {
        "octilinear"
    };
    let angle = if points.len() == 2 { Some(r3((points[1].1 - points[0].1).atan2(points[1].0 - points[0].0).to_degrees())) } else { None };
    json!({"form": form, "segments": points.len() - 1, "length_mm": r3(path_len(points)), "angle_deg": angle, "max_off_octilinear_deg": r3(worst)})
}

/// A segment along x or y.
fn octilinear_axis(a: (f64, f64), b: (f64, f64)) -> bool {
    (b.0 - a.0).abs() < 1e-4 || (b.1 - a.1).abs() < 1e-4
}

fn octilinear_path(p: &[(f64, f64)]) -> bool {
    p.windows(2).all(|w| octilinear(w[0], w[1]))
}

/// Nets tidy_routes leaves alone: pairs and skew-matched nets (an edit to
/// one half changes the pair), by the intent and by _P/_N, +/- names.
pub(crate) fn protected_nets(intent: Option<&crate::tools::design_intent::DesignIntent>, nets: &BTreeSet<String>) -> BTreeSet<String> {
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
    let (edits, skipped, _) = tidy_plan_with(tree, intent, only, &PlanOptions::default());
    (edits, skipped)
}

/// The plan, optionally with proposals on locked copper, and the boxed-in
/// windows' local reroutes (net, neighbour, place).
/// How `tidy_routes` plans: proposals on locked copper, the direct
/// (any-angle) segment allowed (`any_angle`, user decision Q6), and the
/// edits a call refused on this same board (review M1; final check N1: per
/// edit, keyed by [`edit_key`], not per net).
#[derive(Debug, Clone)]
pub(crate) struct PlanOptions {
    pub propose_locked: bool,
    pub any_angle: bool,
    pub refused_edits: BTreeMap<String, String>,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self { propose_locked: false, any_angle: true, refused_edits: BTreeMap::new() }
    }
}

pub(crate) fn tidy_plan_with(tree: &SexpNode, intent: Option<&crate::tools::design_intent::DesignIntent>, only: &BTreeSet<String>, options: &PlanOptions) -> (Vec<TidyEdit>, Vec<Value>, Vec<(String, String, (f64, f64))>) {
    let propose_locked = options.propose_locked;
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
    let around = Around { pads: &pads, tracks: &tracks, vias: &vias };
    for c in &all {
        if c.net.is_empty() || (!only.is_empty() && !only.contains(&c.net)) {
            continue;
        }
        let d = chain_defects(c, &pads, &vias);
        if d.score() == 0 {
            continue;
        }
        let at = first_defect(&d).unwrap_or(c.points[c.points.len() / 2]);
        if c.locked && !propose_locked {
            skipped.push(json!({"net": c.net, "at": [r3(at.0), r3(at.1)], "why": "locked copper (hand route or fan-out) is never changed; propose_locked: true checks replacements for it without writing them"}));
            continue;
        }
        if protected.contains(&c.net) {
            skipped.push(json!({"net": c.net, "at": [r3(at.0), r3(at.1)], "why": "pair or skew-matched net: both halves would have to change together"}));
            continue;
        }
        let best = optimise_chain(c, &around, options.any_angle);
        let Some(best) = best else {
            // Boxed in: no bypass of any span is clear and better.
            let ideal = vec![c.points[0], *c.points.last().unwrap()];
            let neighbour = nearest_other_net(&ideal, &c.layer, &c.net, &pads, &tracks, &vias);
            skipped.push(json!({"net": c.net, "at": [r3(at.0), r3(at.1)], "why": "boxed in: no direct, straight, one-bend or two-bend bypass of any part of the chain removes a defect while keeping the clearance the router left to neighbouring pads, tracks and vias", "neighbour": neighbour.as_ref().map(|n| &n.0)}));
            if let Some((other, false)) = neighbour {
                if !c.locked && !protected.contains(&other) {
                    reroutes.push((c.net.clone(), other, at));
                }
            }
            continue;
        };
        // The octilinear-only result, tried when DRC refuses the first.
        let mut alternatives: Vec<Vec<(f64, f64)>> = Vec::new();
        if let Some(o) = optimise_chain(c, &around, false).filter(|o| options.any_angle && o.points != best.points) {
            alternatives.push(o.points);
        }
        if let Some(w) = windows_tidy(c, &around).filter(|w| *w != best.points && !alternatives.contains(w)) {
            alternatives.push(w);
        }
        let after = chain_defects(&Chain { points: best.points.clone(), ..c.clone() }, &pads, &vias);
        let seg_list = |pts: &Vec<(f64, f64)>| pts.windows(2).map(|w| (c.layer.clone(), c.width, w[0], w[1])).collect::<Vec<_>>();
        let mut remove: Vec<String> = c.uuids.clone();
        remove.extend(best.extra_remove.iter().cloned());
        // Final check N1: this very edit (same copper, same planned path)
        // was refused on this board: not planned again. Other edits of the
        // net still are.
        let key = edit_key(&c.net, &remove, &best.points);
        if let Some(why) = options.refused_edits.get(&key) {
            skipped.push(json!({"net": c.net, "at": [r3(at.0), r3(at.1)], "why": format!("this edit was refused by a tidy_routes call on this same board ({why}); not tried again until the board changes")}));
            continue;
        }
        removed.extend(remove.iter().cloned());
        let old_len: f64 = path_len(&c.points) + tracks.iter().filter(|t| best.extra_remove.contains(&t.uuid)).map(|t| len(t.a, t.b)).sum::<f64>();
        edits.push(TidyEdit {
            net: c.net.clone(),
            kind: removed_kind(&d, &after),
            at,
            remove,
            add: seg_list(&best.points),
            length_before: r3(old_len),
            length_after: r3(path_len(&best.points)),
            alternatives: alternatives.iter().map(seg_list).collect(),
            locked: c.locked,
            defects_before: best.score_before,
            defects_after: best.score_after,
            shape: shape_of(&best.points, pad_at(&pads, &c.net, &c.layer, best.points[0]).and_then(pad_exit)),
            key,
        });
    }
    // Pass 33: defects tidy_routes does not re-lay are named, so a caller
    // that follows the advice knows to stop (standing rule): vias are never
    // moved or removed here.
    for (net, d) in board_defects(tree) {
        if net.is_empty() || (!only.is_empty() && !only.contains(&net)) {
            continue;
        }
        for (x, y) in &d.layer_hops {
            skipped.push(json!({"net": net, "at": [r3(*x), r3(*y)], "kind": "layer_hop", "why": "reported only: tidy_routes never removes or moves a via; one via could serve both branches here (re-route the branch to the other via with route_path, or leave it)"}));
        }
        for (x, y, e) in &d.overshoots {
            skipped.push(json!({"net": net, "at": [r3(*x), r3(*y)], "kind": "via_overshoot", "why": format!("reported only: tidy_routes never moves a via; this one sits {e} mm beyond the nearest legal site past its pad")}));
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
        let key = edit_key(&net, std::slice::from_ref(&uuid), &[]);
        if let Some(why) = options.refused_edits.get(&key) {
            skipped.push(json!({"net": net, "at": [r3(at.0), r3(at.1)], "why": format!("this edit was refused by a tidy_routes call on this same board ({why}); not tried again until the board changes")}));
            continue;
        }
        removed.insert(uuid.clone());
        edits.push(TidyEdit { net, kind: "overlap", at, remove: vec![uuid], add: vec![], length_before: r3(l), length_after: 0.0, alternatives: vec![], locked: false, defects_before: 0, defects_after: 0, shape: Value::Null, key });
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
/// The [`TidyEdit`] kind of `tune_track_length`. Its tracks are created
/// locked: tidying or autorouting would straighten them again.
pub(crate) const MEANDER: &str = "meander";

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
        let (next, new_ids) = crate::tools::pcb_routing::insert_routes(&out, &[routed], e.kind == MEANDER)?;
        out = next;
        created.push(new_ids);
    }
    Ok((out, created))
}

/// Whether KiCad's board after a tidy commit fails the gate: a new DRC
/// error, or more unconnected items.
pub(crate) fn gate_failed(gate: &Value) -> bool {
    gate["new_drc_errors"].as_u64().unwrap_or(0) > 0 || gate["unconnected_after"].as_u64() > gate["unconnected_before"].as_u64() || gate["nets_with_more_unconnected"].as_array().is_some_and(|n| !n.is_empty())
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
pub(crate) async fn accept(cli: &str, board: &std::path::Path, before: &str, edits: Vec<TidyEdit>, intent: Option<&crate::tools::design_intent::DesignIntent>) -> anyhow::Result<(Vec<TidyEdit>, Vec<(TidyEdit, String)>, usize)> {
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
    json!({"net": e.net, "kind": e.kind, "at": [r3(e.at.0), r3(e.at.1)], "segments_removed": e.remove.len(), "segments_added": e.add.len(), "length_before_mm": e.length_before, "length_after_mm": e.length_after, "defect_score_before": e.defects_before, "defect_score_after": e.defects_after, "shape": e.shape, "locked": e.locked})
}

fn quality_summary(q: &Value) -> Value {
    json!({"segments": q["segments"], "short_jogs": q["short_jogs"], "stair_steps": q["stair_steps"], "tiny_steps": q["tiny_steps"], "acute_joints": q["acute_joints"], "back_tracks": q["back_tracks"], "off_centre_vias": q["off_centre_vias"], "via_overshoots": q["via_overshoots"], "layer_hops": q["layer_hops"], "defect_score": q["defect_score"], "nets_flagged": q["nets_flagged"]})
}

/// Review M1 and the coordinator's convergence check, per board state (the
/// route log's hash): what `tidy_routes` could not do there, so the next call
/// plans nothing it already failed on and `check_design_intent` stops sending
/// the AI to `tidy_routes` for nets it cannot improve. Kept beside the route
/// log (`<stem>.tidy.json`), the last 8 states.
///
/// Final check N1: a refusal is remembered for the *edit* that was refused
/// ([`edit_key`]), not for its net. Per net only what is settled: nets with
/// a defect left and no edit that passed (every chain refused, boxed in,
/// locked, a pair, reported only, or with no edit at all). Keyed by net, a
/// dry run's single refusal used to drop that net's accepted edits from the
/// apply that followed ("dry run first"), and the advice then forgot it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TidyMemory {
    /// Net → why: nothing more tidy_routes can do for it on this state.
    pub settled: BTreeMap<String, String>,
    /// [`edit_key`] → why it was refused.
    pub refused_edits: BTreeMap<String, String>,
}

fn tidy_memory_path(board: &std::path::Path) -> std::path::PathBuf {
    crate::tools::route_log::log_path(board).with_extension("tidy.json")
}

/// The memory for one board state (empty when none is kept).
pub(crate) fn tidy_memory_on(board: &std::path::Path, board_sha256: &str) -> TidyMemory {
    let memory: Value = std::fs::read_to_string(tidy_memory_path(board)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let map = |v: &Value| -> BTreeMap<String, String> { v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect() };
    memory["states"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|st| st["board_sha256"] == board_sha256)
        .map(|st| TidyMemory { settled: map(&st["settled"]), refused_edits: map(&st["refused_edits"]) })
        .unwrap_or_default()
}

/// The nets settled on this board state: what the advice leaves out.
pub(crate) fn tidy_refused_on(board: &std::path::Path, board_sha256: &str) -> BTreeMap<String, String> {
    tidy_memory_on(board, board_sha256).settled
}

pub(crate) fn remember_tidy(board: &std::path::Path, board_sha256: &str, remembered: &TidyMemory) {
    let path = tidy_memory_path(board);
    let mut memory: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({"states": []}));
    let mut states: Vec<Value> = memory["states"].as_array().cloned().unwrap_or_default();
    states.retain(|st| st["board_sha256"] != board_sha256);
    states.push(json!({"board_sha256": board_sha256, "settled": remembered.settled, "refused_edits": remembered.refused_edits}));
    let keep = states.len().saturating_sub(8);
    memory["states"] = json!(states.split_off(keep));
    if let Some(dir) = path.parent() {
        let _ = crate::tools::route_log::ensure_ignored(dir, "Konnect's route logs (check_routability, tidy_routes)");
    }
    let _ = konnect_sexp::writer::write_atomic(&path, &memory.to_string());
}

/// Final check N1: what one call leaves in the memory, for the board it read
/// and, when it writes, for the board it wrote: every refused edit (those
/// read and skipped, and those this call refused; on the written board their
/// copper is unchanged, and an edit planned differently there is a new key),
/// and as settled the nets settled before (a call for other nets keeps them)
/// or with a skip row or a refusal now, but never a net with an edit that
/// passed, so a net this call changes is looked at again.
pub(crate) fn tidy_memory_after_call(read: &TidyMemory, rejected: &[(TidyEdit, String)], skipped: &[Value], passed_nets: &BTreeSet<String>) -> TidyMemory {
    let mut refused_edits = read.refused_edits.clone();
    for (e, why) in rejected {
        refused_edits.entry(e.key.clone()).or_insert_with(|| why.chars().take(120).collect());
    }
    // What an earlier call (perhaps for other nets) settled on this state
    // stays settled, unless an edit of the net passed now.
    let mut settled: BTreeMap<String, String> = read.settled.iter().filter(|(n, _)| !passed_nets.contains(*n)).map(|(n, w)| (n.clone(), w.clone())).collect();
    for row in skipped {
        if let (Some(n), Some(why)) = (row["net"].as_str(), row["why"].as_str()) {
            if !passed_nets.contains(n) {
                settled.entry(n.to_string()).or_insert_with(|| why.chars().take(120).collect());
            }
        }
    }
    for (e, why) in rejected {
        if !passed_nets.contains(&e.net) {
            settled.entry(e.net.clone()).or_insert_with(|| why.chars().take(120).collect());
        }
    }
    TidyMemory { settled, refused_edits }
}

/// Review L1: the nets whose whole-board defect score would not fall with
/// these edits applied to `before` (an edit can create a defect its chain
/// alone does not show, e.g. an acute joint at a junction).
pub(crate) fn nets_not_improved(before: &str, edits: &[&TidyEdit]) -> BTreeSet<String> {
    let (Ok(tree_before), Ok((text_after, _))) = (konnect_sexp::parse_sexp(before), apply_edits(before, edits)) else { return BTreeSet::new() };
    let Ok(tree_after) = konnect_sexp::parse_sexp(&text_after) else { return BTreeSet::new() };
    let (was, now) = (net_scores(&tree_before), net_scores(&tree_after));
    edits.iter().filter(|e| e.kind != "overlap").map(|e| e.net.clone()).filter(|n| now.get(n).copied().unwrap_or(0) >= was.get(n).copied().unwrap_or(0)).collect()
}

/// Every net's quality row (the metric, unlimited).
fn quality_before_rows(tree: &SexpNode) -> Vec<Value> {
    route_quality(tree, usize::MAX)["nets"].as_array().cloned().unwrap_or_default()
}

/// Review L2: the live delete list, each KIID once (two edits may share an
/// in-pad tail; KiCad refuses a repeated identifier).
pub(crate) fn live_remove_list(edits: &[TidyEdit]) -> Vec<String> {
    edits.iter().flat_map(|e| e.remove.iter().cloned()).collect::<BTreeSet<String>>().into_iter().collect()
}

fn points_of(add: &[(String, f64, (f64, f64), (f64, f64))]) -> Vec<(f64, f64)> {
    let mut pts: Vec<(f64, f64)> = add.iter().map(|s| s.2).collect();
    if let Some(last) = add.last() {
        pts.push(last.3);
    }
    pts
}

/// Pass 37 fix F4: the net filter for `tidy_routes` with the replayed nets
/// left out (unless `include`), and the nets left out. An empty filter
/// means every net, so leaving nets out of it names the others; when every
/// net asked for is replayed, the filter names no net on the board.
pub(crate) fn without_replayed(tree: &SexpNode, only: BTreeSet<String>, replayed: &BTreeSet<String>, include: bool) -> (BTreeSet<String>, Vec<String>) {
    if include || replayed.is_empty() {
        return (only, Vec::new());
    }
    let wanted: BTreeSet<String> = if only.is_empty() { crate::tools::route_lock::copper_items(tree).into_iter().map(|i| i.net).filter(|n| !n.is_empty()).collect() } else { only };
    let left: Vec<String> = wanted.iter().filter(|n| replayed.contains(*n)).cloned().collect();
    if left.is_empty() {
        return (if wanted.is_empty() { BTreeSet::new() } else { wanted }, left);
    }
    let rest: BTreeSet<String> = wanted.into_iter().filter(|n| !replayed.contains(n)).collect();
    // No net left: a name no board net has, so nothing is planned.
    (if rest.is_empty() { BTreeSet::from(["\u{0}no net".to_string()]) } else { rest }, left)
}

/// Replace copper on KiCad's board in one undo step named `label` (each
/// edit's old items deleted, its new tracks created), then run the DRC gate on
/// the board KiCad has afterwards. Refused when that board is no longer
/// `before`. The caller takes a checkpoint first and puts it back when the
/// gate fails ([`gate_failed`]) or could not run.
pub(crate) async fn commit_edits_live(ctx: &crate::tools::ToolContext, board: &std::path::Path, file: &std::path::Path, before: &str, edits: Vec<TidyEdit>, tool: &'static str, label: &'static str) -> anyhow::Result<Result<konnect_ipc::AfterCommit<Value>, konnect_ipc::IpcFailure>> {
    let cli = ctx.config.kicad_cli.clone();
    let runtime = tokio::runtime::Handle::current();
    let edits_live = edits;
    let file_live = file.to_path_buf();
    let before_live = before.to_string();
    crate::tools::with_board_ipc_classified(ctx, board, move |client, document| -> anyhow::Result<konnect_ipc::AfterCommit<Value>> {
        use konnect_ipc::gen::kiapi::common::types::LockedState;
        let now = client.save_document_to_string_in(document.clone())?;
        if now != before_live {
            anyhow::bail!("KiCad's board changed since it was checked; call {tool} again");
        }
        let remove: Vec<String> = live_remove_list(&edits_live);
        let mut items = Vec::new();
        for e in &edits_live {
            let code = client.resolve_net_code_in(document.clone(), &e.net)?;
            for (layer, w, a, b) in &e.add {
                let mut t = konnect_ipc::builders::build_track(&e.net, code, layer, *w, a.0, a.1, b.0, b.1);
                t.locked = if e.kind == MEANDER { LockedState::LsLocked } else { LockedState::LsUnlocked } as i32;
                items.push(konnect_ipc::builders::pack_any(&t, "kiapi.board.types.Track"));
            }
        }
        let expected = items.len();
        client.run_commit(label, |client| {
            client.delete_items_in(document.clone(), remove.clone())?;
            let created = client.create_items_in_returning(document.clone(), items)?;
            if created.len() != expected {
                anyhow::bail!("KiCad created {} of {} tracks", created.len(), expected);
            }
            Ok(())
        })?;
        // Review F-COMMIT1 / C-M1: the tidy is on KiCad's board from here.
        let after = konnect_ipc::after_commit!("read_back", client.save_document_to_string_in(document.clone()));
        let refill = before_live.contains("(zone");
        let (baseline, _) = konnect_ipc::after_commit!("drc_gate", runtime.block_on(crate::tools::pcb_routing::drc_with_project_rules(&cli, &file_live, &before_live, refill)));
        let (report, _) = konnect_ipc::after_commit!("drc_gate", runtime.block_on(crate::tools::pcb_routing::drc_with_project_rules(&cli, &file_live, &after, refill)));
        let added = crate::tools::pcb_routing::new_drc_errors(&baseline, &report).len();
        let count = |r: &crate::tools::cli::DrcReport| r.unconnected_items.as_ref().map(Vec::len);
        let rose: Vec<String> = crate::tools::pcb_routing::nets_with_more_unconnected(&baseline, &report).into_iter().collect();
        Ok(Ok(json!({"new_drc_errors": added, "unconnected_before": count(&baseline), "unconnected_after": count(&report), "nets_with_more_unconnected": rose, "board_after_sha256": crate::tools::route_log::sha256_hex(&after)})))
    })
    .await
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
    // Review F-INT1: the intent's checks are part of tidy's gate; an intent
    // file that cannot be used refuses, never a silent "no intent".
    let intent = match crate::tools::design_intent::intent_or_refusal(&board, "tidy_routes") {
        Ok((intent, _)) => Some(intent),
        Err(refusal) => {
            return Ok(crate::tools::commit_outcome::with_outcome(
                CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: "board".into(), reason: refusal.clone() }, refusal),
                konnect_ipc::CommitOutcome::NotCommitted,
            ))
        }
    };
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
    // Review M1: an edit refused on this very board is not planned again
    // (convergence: a second call plans nothing it failed on). Final check
    // N1: per edit, so the rest of that net's edits still are.
    let sha_before = crate::tools::route_log::sha256_hex(&before);
    let read = tidy_memory_on(&board, &sha_before);
    let options = PlanOptions { propose_locked, any_angle: args["any_angle"].as_bool().unwrap_or(true), refused_edits: read.refused_edits.clone() };
    // Pass 37 fix F4: the nets of a route-lock replay in effect hold
    // accepted copper: left alone unless include_replayed.
    let (only, skipped_replayed) = without_replayed(&tree, only, &crate::tools::route_log::since_replay(crate::tools::route_log::read(&file), &sha_before).1, args["include_replayed"].as_bool().unwrap_or(false));
    let (edits, skipped, reroutes) = tidy_plan_with(&tree, intent.as_ref(), &only, &options);
    // A net with a re-layable defect class but no planned edit and no
    // skipped row (its defect sits at a joint on a pad or via, which no
    // chain re-lay changes) is named and remembered, so the advice stops.
    let mut skipped = skipped;
    {
        let planned_nets: BTreeSet<&str> = edits.iter().map(|e| e.net.as_str()).collect();
        let skipped_nets: BTreeSet<String> = skipped.iter().filter_map(|r| r["net"].as_str().map(str::to_string)).collect();
        for row in quality_before_rows(&tree) {
            let Some(net) = row["net"].as_str() else { continue };
            let relayable = ["short_jogs", "stair_steps", "tiny_steps", "acute_joints", "back_tracks", "off_centre_vias"].iter().any(|k| row[*k].as_u64().unwrap_or(0) > 0);
            if !relayable || row["locked"] == true || planned_nets.contains(net) || skipped_nets.contains(net) || (!only.is_empty() && !only.contains(net)) {
                continue;
            }
            let why = "its defects sit at a joint on a pad or via, or in a chain no bypass improves; tidy_routes has no edit for it";
            skipped.push(json!({"net": net, "why": why}));
        }
    }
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
        // Every net skipped (boxed in, locked chains, a pair, refused
        // before, reported only, no edit) is settled on this board state.
        remember_tidy(&board, &sha_before, &tidy_memory_after_call(&read, &[], &skipped, &BTreeSet::new()));
        return Ok(CallToolResult::json(&json!({"basis": basis, "dry_run": dry_run, "edits": [], "skipped": skipped, "skipped_replayed": skipped_replayed, "needs_action": reroute_actions, "quality_before": quality_summary(&quality_before), "next_step": "nothing to tidy on unlocked, non-pair copper: every defect left is listed in skipped with why (locked, pair, boxed in, refused on this board, or reported only)"})));
    }
    // Review L1: the per-net check runs before the DRC trial, so the trial
    // judges the set that is written.
    let mut rejected = Vec::new();
    let worse = nets_not_improved(&before, &edits.iter().collect::<Vec<_>>());
    let (edits, dropped): (Vec<TidyEdit>, Vec<TidyEdit>) = edits.into_iter().partition(|e| e.kind == "overlap" || !worse.contains(&e.net));
    rejected.extend(dropped.into_iter().map(|e| (e, "the net's whole-board defect score would not fall (another defect appears elsewhere on it)".to_string())));
    let (mut accepted, first_rejected, mut trials) = accept(&ctx.config.kicad_cli, &file, &before, edits, intent.as_ref()).await?;
    let _ = &reroute_actions;
    // A refused edit gets its next replacement path, judged on the board
    // with the accepted edits (one more round).
    // Each alternative in turn (Pass 33: the octilinear-only result, then
    // the Pass 31 window tidy), judged on the board with the accepted edits.
    let mut pending = first_rejected;
    for _ in 0..2 {
        let mut retry = Vec::new();
        for (mut e, why) in pending.drain(..) {
            if e.alternatives.is_empty() {
                rejected.push((e, why));
            } else {
                e.add = e.alternatives.remove(0);
                e.length_after = r3(e.add.iter().map(|s| len(s.2, s.3)).sum::<f64>());
                e.shape = shape_of(&points_of(&e.add), None);
                retry.push(e);
            }
        }
        if retry.is_empty() {
            break;
        }
        let (base_text, _) = apply_edits(&before, &accepted.iter().collect::<Vec<_>>())?;
        let (more, still, n) = accept(&ctx.config.kicad_cli, &file, &base_text, retry, intent.as_ref()).await?;
        trials += n;
        accepted.extend(more);
        pending = still;
    }
    rejected.extend(pending);
    // Pass 33 (P31 N4) and review L1: after the DRC rounds (an edit may have
    // been refused, or replaced by an alternative) the net check runs again;
    // when it drops anything, the remaining set is trialled once more, so
    // what is written is what a trial saw.
    let mut retrial = false;
    let worse = nets_not_improved(&before, &accepted.iter().collect::<Vec<_>>());
    if !worse.is_empty() {
        let (drop, keep): (Vec<TidyEdit>, Vec<TidyEdit>) = accepted.into_iter().partition(|e| worse.contains(&e.net) && e.kind != "overlap");
        rejected.extend(drop.into_iter().map(|e| (e, "the net's whole-board defect score would not fall (another defect appears elsewhere on it)".to_string())));
        let (again, still, n) = accept(&ctx.config.kicad_cli, &file, &before, keep, intent.as_ref()).await?;
        trials += n;
        rejected.extend(still);
        accepted = again;
        retrial = true;
    }
    // Final check N1: refused edits are remembered one by one; a net is
    // settled only when no edit of it passed.
    let passed_nets: BTreeSet<String> = accepted.iter().filter(|e| !e.locked).map(|e| e.net.clone()).collect();
    let memory = tidy_memory_after_call(&read, &rejected, &skipped, &passed_nets);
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
        "skipped_replayed": skipped_replayed,
        "locked_proposals": proposals.iter().map(|e| { let mut j = edit_json(e); j["path"] = json!(e.add.iter().map(|s| json!({"layer": s.0, "width": s.1, "from": [r3(s.2.0), r3(s.2.1)], "to": [r3(s.3.0), r3(s.3.1)]})).collect::<Vec<_>>()); j["replaces_kiids"] = json!(e.remove); j }).collect::<Vec<_>>(),
        "needs_action": reroute_actions,
        "quality_before": quality_summary(&quality_before),
        "quality_after": quality_summary(&quality_after),
        "length_change_mm": r3(accepted.iter().map(|e| e.length_after - e.length_before).sum::<f64>()),
        "drc_trials": trials,
        "retrial_after_net_check": retrial,
        "any_angle": options.any_angle,
        "method": "each edit re-lays a defective chain of unlocked, non-pair copper (never longer, octilinear on a score tie, the direct segment only where octilinear cannot reach its score) or removes a segment lying back over another; accepted only when KiCad's DRC (project rules, zones refilled) adds no error and no unconnected item, no design-intent check gets worse and the net's whole-board defect score falls",
    });
    // Convergence memory: what this call could not improve, for this board
    // state and (written) the next one.
    let sha_after = crate::tools::route_log::sha256_hex(&after_text);
    if dry_run || accepted.is_empty() {
        remember_tidy(&board, &sha_before, &memory);
        body["next_step"] = json!(if accepted.is_empty() { "no edit passed the checks" } else { "call again with dry_run false to apply the accepted edits" });
        return Ok(CallToolResult::json(&body));
    }
    if basis == "saved_file" {
        if let Some(hold) = crate::tools::pcb_board::saved_file_hold(ctx, &file, "route cleanup").await? {
            return Ok(crate::tools::pcb_routing::saved_file_held_refusal("tidy_routes", &file, hold));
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
        // Review C-L5: the written file keeps the zone fills from before.
        body["zones_stale"] = json!(true);
        body["zones_note"] = json!("the written file's zone fills are from before this cleanup (the DRC gate refilled a copy): refill the zones (refill_zones with KiCad open, or a DRC run with refill) before exporting");
        remember_tidy(&board, &sha_before, &memory);
        remember_tidy(&board, &sha_after, &memory);
        return Ok(CallToolResult::json(&body));
    }
    // Live: one commit deleting the old copper and creating the new, then
    // the DRC gate on KiCad's board.
    let checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-tidy", "live")?;
    let committed = commit_edits_live(ctx, &board, &file, &before, accepted.clone(), "tidy_routes", "Tidy routes").await?;
    match committed {
        Ok(Err(after)) => {
            // The gate could not run on KiCad's board: no copper that was not
            // checked stays there; the checkpoint taken before the commit
            // goes back (as for a failed gate, review M1).
            let recovery = crate::tools::board_history::restore_for_recovery(ctx, &board, &checkpoint).await;
            let after = if recovery.restored {
                after.with_outcome(konnect_ipc::CommitOutcome::NotCommitted).with_rollback(format!("checkpoint '{checkpoint}' was restored: {}", recovery.summary))
            } else {
                after.with_rollback(format!("restoring checkpoint '{checkpoint}' failed ({}): the unchecked tidy is still on KiCad's board; call restore_checkpoint '{checkpoint}' (or Ctrl-Z once in KiCad, 'Tidy routes') before anything else", recovery.summary))
            };
            Ok(crate::tools::commit_outcome::after_commit_reply(
                "tidy_routes",
                "one KiCad undo step ('Tidy routes')",
                &after,
                json!({
                    "checkpoint_before": checkpoint,
                    "rolled_back": recovery.restored,
                    "needs_action": if recovery.restored { Value::Null } else { json!([{"action": "restore_checkpoint", "tool": "restore_checkpoint", "args": {"checkpoint": checkpoint}, "why": "the tidy commit could not be checked and its automatic rollback failed"}]) },
                }),
            ))
        }
        Ok(Ok(mut gate)) => {
            let worse = gate_failed(&gate);
            if !worse {
                if let Some(after_live) = gate.get("board_after_sha256").and_then(Value::as_str) {
                    remember_tidy(&board, &sha_before, &memory);
                    remember_tidy(&board, after_live, &memory);
                }
            }
            if let Some(o) = gate.as_object_mut() {
                o.remove("board_after_sha256");
            }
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
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("tidy_routes", "refused", &failure)),
    }
}

/// The response after KiCad's board failed the live gate (review M1), from
/// what the recovery restore really did (Pass 31 final check N1): rolled
/// back only when the restore succeeded; otherwise the failing copper is
/// still on KiCad's board and the checkpoint is the remedy.
pub(crate) fn gate_failure_body(body: Value, checkpoint: &str, recovery: &crate::tools::board_history::Recovery) -> Value {
    gate_failure_body_for("tidy_routes", "Tidy routes", body, checkpoint, recovery)
}

/// [`gate_failure_body`] for the tool and undo step named.
pub(crate) fn gate_failure_body_for(tool: &str, label: &str, mut body: Value, checkpoint: &str, recovery: &crate::tools::board_history::Recovery) -> Value {
    use crate::mcp::error::ToolErrorKind;
    let message = if recovery.restored {
        format!(
            "{tool} rolled back: KiCad's board after the commit failed the DRC gate the offline trial passed ({}); checkpoint '{checkpoint}' was restored: {}",
            body["drc_gate"], recovery.summary
        )
    } else {
        format!(
            "{tool} NOT rolled back: KiCad's board after the commit failed the DRC gate the offline trial passed ({}), and restoring checkpoint '{checkpoint}' failed ({}). The failing copper is still on KiCad's board: call restore_checkpoint '{checkpoint}' (or Ctrl-Z once in KiCad, '{label}') before anything else",
            body["drc_gate"], recovery.summary
        )
    };
    body["rolled_back"] = json!(recovery.restored);
    body["restore"] = json!(recovery.summary);
    // Review F-COMMIT1: the typed outcome of the call's commit.
    let outcome = if recovery.restored { konnect_ipc::CommitOutcome::NotCommitted } else { konnect_ipc::CommitOutcome::Committed };
    body["commit_outcome"] = json!(outcome);
    body["committed"] = json!(outcome.committed_flag());
    if !recovery.restored {
        body["needs_action"] = json!([{"action": "restore_checkpoint", "tool": "restore_checkpoint", "args": {"checkpoint": checkpoint}, "why": "the commit failed the live DRC gate and its automatic rollback failed"}]);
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

#[cfg(test)]
mod pass33_metric_tests {
    use super::*;

    fn quality(fixture: &str) -> Value {
        let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture)).unwrap();
        route_quality(&konnect_sexp::parse_sexp(&text).unwrap(), 50)
    }

    fn net<'a>(q: &'a Value, name: &str) -> Option<&'a Value> {
        q["nets"].as_array().unwrap().iter().find(|n| n["net"] == name)
    }

    fn has(row: &Value, key: &str, x: f64, y: f64) -> bool {
        row["at"][key].as_array().unwrap().iter().any(|p| {
            let (px, py) = if p.is_array() { (p[0].as_f64().unwrap(), p[1].as_f64().unwrap()) } else { (p["x"].as_f64().unwrap(), p["y"].as_f64().unwrap()) };
            (px - x).abs() < 0.01 && (py - y).abs() < 0.01
        })
    }

    /// The module's J7 cases on the 2026-11-27 autorouted board (41ca058):
    /// every one is flagged at its place.
    #[test]
    fn the_autorouted_j7_shapes_are_all_flagged() {
        let q = quality("pass33_module_j7_41ca058.kicad_pcb");
        let swdio = net(&q, "/NRF_SWDIO").expect("SWDIO flagged");
        assert!(has(swdio, "stair_steps", 115.752, 106.978), "pad → E 0.60 → S 0.66 → 45°: {swdio}");
        let reset = net(&q, "/NRF_RESET").expect("RESET flagged");
        let off = reset["at"]["off_centre_vias"].as_array().unwrap();
        assert!(off.iter().any(|o| o["kind"] == "kink_into_via" && (o["offset_mm"].as_f64().unwrap() - 0.164).abs() < 0.002), "{reset}");
        assert!(off.iter().any(|o| o["kind"] == "via_stub_off_pad_centre" && (o["offset_mm"].as_f64().unwrap() - 0.133).abs() < 0.002), "J7.3's via 0.133 mm off centre: {reset}");
        assert!(has(reset, "layer_hops", 112.925, 110.222), "two vias 2.4 mm apart on one T: {reset}");
        // J7.3's via sits at the nearest legal site past the pad: reported,
        // not a defect (the hand route keeps the same site).
        assert!(reset["at"]["via_returns_at_nearest_site"].as_array().unwrap().iter().any(|v| (v["x"].as_f64().unwrap() - 119.888).abs() < 0.01), "{reset}");
    }

    /// The 2026-11-25 board (0df8f84): the SWDCLK staircase by U4.53, the
    /// SWDIO stair and the RESET via kinks at both of its vias.
    #[test]
    fn the_board_run_j7_shapes_are_flagged() {
        let q = quality("pass33_module_j7_0df8f84.kicad_pcb");
        assert!(net(&q, "/NRF_SWDCLK").unwrap()["short_jogs"].as_u64() >= Some(1));
        assert!(has(net(&q, "/NRF_SWDIO").unwrap(), "stair_steps", 115.752, 106.978));
        let reset = net(&q, "/NRF_RESET").unwrap();
        let kinks: Vec<&Value> = reset["at"]["off_centre_vias"].as_array().unwrap().iter().filter(|o| o["kind"] == "kink_into_via").collect();
        assert!(kinks.iter().any(|k| (k["x"].as_f64().unwrap() - 119.917).abs() < 0.01) && kinks.iter().any(|k| (k["x"].as_f64().unwrap() - 113.235).abs() < 0.01), "{reset}");
    }

    /// The current board (575c5f7): the three locked SWD hand routes get no
    /// flag; the autorouted R10 branch of /NRF_RESET is flagged for its
    /// 0.038 and 0.072 mm steps.
    #[test]
    fn the_hand_routes_are_clean_and_the_r10_branch_is_not() {
        let q = quality("pass33_module_j7_575c5f7.kicad_pcb");
        assert!(net(&q, "/NRF_SWDIO").is_none() && net(&q, "/NRF_SWDCLK").is_none(), "{}", q["nets"]);
        let reset = net(&q, "/NRF_RESET").unwrap();
        let tiny: Vec<f64> = reset["at"]["tiny_steps"].as_array().unwrap().iter().map(|t| t["length_mm"].as_f64().unwrap()).collect();
        assert!(tiny.contains(&0.038) && tiny.contains(&0.072), "{reset}");
        // No flag on the hand-routed copper: the trunk from U4.40, the B.Cu
        // run on J7.3's centre line, the via east of J7.3 and its stub.
        let mut flagged = reset["at"].clone();
        flagged.as_object_mut().unwrap().remove("via_returns_at_nearest_site");
        let text = flagged.to_string();
        for place in ["113.161", "119.9,", "118.985", "114.311", "113.648"] {
            assert!(!text.contains(place), "hand route flagged at {place}: {text}");
        }
        assert_eq!(reset["via_overshoots"], 0);
        // The via east of J7.3 is reported at the nearest legal site.
        assert!(reset["at"]["via_returns_at_nearest_site"].to_string().contains("119.9"), "{reset}");
    }

    fn fixture_tree(name: &str) -> SexpNode {
        let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap();
        konnect_sexp::parse_sexp(&text).unwrap()
    }

    fn plan_for(name: &str, net: &str) -> Vec<TidyEdit> {
        let tree = fixture_tree(name);
        let only: BTreeSet<String> = [net.to_string()].into();
        tidy_plan_with(&tree, None, &only, &PlanOptions::default()).0
    }

    /// Pass 33 item 3: /NRF_SWDIO's pad-exit stair becomes the direct
    /// segment U4.51 → J7.2, the shape the user hand-routed (575c5f7).
    #[test]
    fn the_swdio_stair_becomes_the_direct_pad_to_pad_segment() {
        let edits = plan_for("pass33_module_j7_41ca058.kicad_pcb", "/NRF_SWDIO");
        assert_eq!(edits.len(), 1, "{edits:?}");
        let e = &edits[0];
        assert_eq!(e.add.len(), 1, "one segment: {:?}", e.add);
        assert_eq!((e.add[0].2, e.add[0].3), ((115.15, 106.65), (117.715, 109.27)));
        assert!(e.length_after < e.length_before && e.defects_after < e.defects_before, "{e:?}");
        // Without the direct segment: stub + 45°, octilinear, also clean.
        assert!(e.alternatives.first().is_some_and(|a| a.iter().all(|s| octilinear(s.2, s.3))), "{:?}", e.alternatives);
    }

    /// The off-centre stub at J7.3 and the kink into the trunk's via are
    /// straightened (the stub ends on the pad centre).
    #[test]
    fn the_reset_kinks_are_straightened_onto_the_centres() {
        let edits = plan_for("pass33_module_j7_41ca058.kicad_pcb", "/NRF_RESET");
        let stub = edits.iter().find(|e| e.add.iter().any(|s| s.3 == (118.985, 108.0) || s.2 == (118.985, 108.0))).expect("J7.3 stub re-laid");
        assert_eq!(stub.add.len(), 1, "{stub:?}");
        assert_eq!(stub.remove.len(), 2, "the stub and its in-pad tail: {stub:?}");
        let at = |q: (f64, f64), x: f64, y: f64| (q.0 - x).abs() < 1e-3 && (q.1 - y).abs() < 1e-3;
        let kink = edits.iter().find(|e| e.add.iter().any(|s| at(s.3, 113.325, 109.0814) || at(s.2, 113.325, 109.0814))).expect("trunk kink re-laid");
        assert!(kink.defects_after < kink.defects_before);
    }

    /// The R10 branch's tiny steps at the locked via (575c5f7) go; the
    /// locked hand routes are never planned.
    #[test]
    fn the_r10_tiny_steps_go_and_the_hand_routes_stay() {
        let edits = plan_for("pass33_module_j7_575c5f7.kicad_pcb", "/NRF_RESET");
        assert!(!edits.is_empty());
        let tree = fixture_tree("pass33_module_j7_575c5f7.kicad_pcb");
        let locked: BTreeSet<String> = segments(&tree).into_iter().filter(|s| s.locked).map(|s| s.uuid).collect();
        assert!(edits.iter().all(|e| e.remove.iter().all(|u| !locked.contains(u))), "{edits:?}");
        let (after, _) = apply_edits(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass33_module_j7_575c5f7.kicad_pcb")).unwrap(), &edits.iter().collect::<Vec<_>>()).unwrap();
        let q = route_quality(&konnect_sexp::parse_sexp(&after).unwrap(), 50);
        let reset = net(&q, "/NRF_RESET");
        assert!(reset.is_none_or(|r| r["tiny_steps"] == 0), "{reset:?}");
    }

    /// P31 N4: an edit is planned only when the chain's defect score falls,
    /// never for a replacement that moves a jog; every planned chain ends
    /// with a lower score and is never longer.
    #[test]
    fn every_planned_edit_lowers_the_defect_score() {
        for name in ["pass33_module_j7_41ca058.kicad_pcb", "pass33_module_j7_0df8f84.kicad_pcb", "pass33_module_j7_575c5f7.kicad_pcb"] {
            let tree = fixture_tree(name);
            for e in tidy_plan_with(&tree, None, &BTreeSet::new(), &PlanOptions::default()).0 {
                if e.kind != "overlap" {
                    assert!(e.defects_after < e.defects_before && e.length_after <= e.length_before + 1e-6, "{name}: {e:?}");
                }
            }
        }
        // A step whose only straight replacement leaves a jog elsewhere:
        // (0,0) → (2,0) → (2,0.3) → (4,0.3) → (4,0) → (6,0), boxed so that
        // only the middle can change: no edit with an equal score.
        let c = Chain { net: "N".into(), layer: "F.Cu".into(), width: 0.2, points: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 0.3), (2.3, 0.3), (2.3, 0.0), (6.0, 0.0)], uuids: vec![], locked: false };
        let around = Around { pads: &[], tracks: &[], vias: &[] };
        let o = optimise_chain(&c, &around, false).unwrap();
        assert!(o.score_after < o.score_before && o.points.len() < c.points.len(), "{o:?}");
    }

    /// P31 final check N6 (L4): an edit that keeps the unconnected count but
    /// changes which pads are unconnected is refused (it breaks one
    /// connection and makes another).
    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn an_edit_that_swaps_which_pad_is_unconnected_is_refused() {
        let fp = |r: &str, x: f64, y: f64, n2: &str| format!("(footprint \"T:R\" (layer \"F.Cu\") (uuid \"{r}-fp\") (at {x} {y}) (property \"Reference\" \"{r}\" (at 0 -2 0) (layer \"F.Fab\") (uuid \"{r}-ref\") (effects (font (size 1 1) (thickness 0.15)))) (pad \"1\" smd rect (at -0.8 0) (size 0.8 0.8) (layers \"F.Cu\" \"F.Mask\") (net \"A\") (uuid \"{r}-p1\")) (pad \"2\" smd rect (at 0.8 0) (size 0.8 0.8) (layers \"F.Cu\" \"F.Mask\") (net \"{n2}\") (uuid \"{r}-p2\")))");
        let text = format!(
            "(kicad_pcb (version 20260206) (generator \"pcbnew\") (generator_version \"10.0\") (general (thickness 1.6) (legacy_teardrops no)) (paper \"A4\") (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user) (1 \"F.Mask\" user) (3 \"B.Mask\" user) (13 \"F.Fab\" user)) (setup (pad_to_mask_clearance 0)) (gr_rect (start 0 0) (end 40 25) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\") (uuid \"edge\")) {} {} {} (segment (start 9.2 10) (end 19.2 10) (width 0.2) (layer \"F.Cu\") (net \"A\") (uuid \"44440000-0000-4000-8000-000000000001\")))\n",
            fp("R1", 10.0, 10.0, "B"), fp("R2", 20.0, 10.0, "C"), fp("R3", 10.0, 18.0, "D")
        );
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("t.kicad_pcb");
        std::fs::write(&board, &text).unwrap();
        // R1.1–R2.1 goes, R1.1–R3.1 comes: one pad of A stays unconnected.
        let edit = TidyEdit { net: "A".into(), kind: "short_jogs", at: (9.2, 10.0), remove: vec!["44440000-0000-4000-8000-000000000001".into()], add: vec![("F.Cu".into(), 0.2, (9.2, 10.0), (9.2, 18.0))], length_before: 10.0, length_after: 8.0, alternatives: vec![], locked: false, defects_before: 1, defects_after: 0, shape: Value::Null, key: String::new() };
        let cli = std::env::var("KICAD_CLI").unwrap_or_else(|_| "kicad-cli".into());
        let (accepted, rejected, _) = accept(&cli, &board, &text, vec![edit], None).await.unwrap();
        assert!(accepted.is_empty(), "{accepted:?}");
        assert_eq!(rejected.len(), 1);
    }

    /// Review M3: needed vias are not layer hops. Module 575c5f7: /SWCLK's
    /// F.Cu bridge passes over /NRF_RESET on B.Cu, /LDO_EN's over +5V,
    /// /NRF_IRQ's under /NRST; eth /RP_1V1 has one via per decoupling cap
    /// (via in pad). None has a clear straight link or the J7 T-stub shape.
    #[test]
    fn needed_crossing_and_per_cap_vias_are_not_layer_hops() {
        let q = quality("pass33_module_hops_575c5f7.kicad_pcb");
        for name in ["/SWCLK", "/LDO_EN", "/NRF_IRQ"] {
            assert!(net(&q, name).is_none_or(|r| r["layer_hops"] == 0), "{name}: {:?}", net(&q, name));
        }
        let e = quality("pass33_eth_falsepos.kicad_pcb");
        assert!(net(&e, "/RP_1V1").is_none_or(|r| r["layer_hops"] == 0), "{:?}", net(&e, "/RP_1V1"));
    }

    /// Review M3: a plane fan-out dog-leg (eth U1.74) and a link between two
    /// vias of an exposed pad's via grid (eth U6.25) are not off-centre stubs.
    #[test]
    fn fanout_dog_legs_and_via_grid_links_are_not_off_centre_stubs() {
        let e = quality("pass33_eth_falsepos.kicad_pcb");
        let gnd = net(&e, "GND");
        let stubs = gnd.map(|r| r["at"]["off_centre_vias"].as_array().unwrap().iter().filter(|o| o["kind"] == "via_stub_off_pad_centre").count()).unwrap_or(0);
        assert_eq!(stubs, 0, "{gnd:?}");
    }

    /// Review L8: a bypass never runs over a pad, via or track of its own
    /// net other than at its ends (a topology change DRC does not see).
    #[test]
    fn a_bypass_never_crosses_its_own_nets_copper() {
        // A stair from (0,0) to (4,1.2); a via of the same net sits on the
        // straight line between the ends, another chain of the net too.
        let c = Chain { net: "N".into(), layer: "F.Cu".into(), width: 0.2, points: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 0.6), (2.6, 0.6), (2.6, 1.2), (4.0, 1.2)], uuids: vec!["a".into()], locked: false };
        let free = Around { pads: &[], tracks: &[], vias: &[] };
        assert!(optimise_chain(&c, &free, false).is_some(), "without the via it is tidied");
        // Every octilinear bypass that removes the stair passes the point
        // (2.3, 0.6) region: a same-net via there blocks them.
        let vias = vec![("N".to_string(), (1.0, 0.55), 0.6), ("N".to_string(), (3.0, 0.65), 0.6)];
        let blocked = Around { pads: &[], tracks: &[], vias: &vias };
        if let Some(o) = optimise_chain(&c, &blocked, false) {
            let old: Vec<((f64, f64), (f64, f64))> = c.points.windows(2).map(|w| (w[0], w[1])).collect();
            for w in o.points.windows(2).filter(|w| !old.iter().any(|(a, b)| seg_point_distance(w[0], *a, *b) < 1e-6 && seg_point_distance(w[1], *a, *b) < 1e-6)) {
                for v in &vias {
                    assert!(seg_point_distance(v.1, w[0], w[1]) >= v.2 / 2.0 + c.width / 2.0 - 1e-6 || o.points.iter().any(|p| near(*p, v.1)), "{o:?} runs over the via at {:?}", v.1);
                }
            }
        }
    }

    fn chain_of(points: &[(f64, f64)]) -> Chain {
        Chain { net: "N".into(), layer: "F.Cu".into(), width: 0.2, points: points.to_vec(), uuids: vec!["c".into()], locked: false }
    }

    /// User decision Q6: a clean octilinear run (every leg ≥ 0.5 mm) wins a
    /// score tie over the direct segment.
    #[test]
    fn a_clean_octilinear_run_wins_a_tie_over_the_direct_segment() {
        let c = chain_of(&[(0.0, 0.0), (2.0, 0.0), (2.0, 0.6), (2.6, 0.6), (2.6, 1.2), (4.0, 1.2)]);
        let vias = vec![("N".to_string(), (0.0, 0.0), 0.45), ("N".to_string(), (4.0, 1.2), 0.45)];
        let around = Around { pads: &[], tracks: &[], vias: &vias };
        let o = optimise_chain(&c, &around, true).unwrap();
        assert_eq!(o.score_after, 0);
        assert!(octilinear_path(&o.points), "octilinear wins the tie: {o:?}");
        assert_eq!(shape_of(&o.points, None)["form"], "octilinear");
    }

    /// User decision Q6 (via ends): a via-to-via link whose only octilinear
    /// form is a dog-leg under 0.5 mm (flagged as a via kink) goes direct.
    #[test]
    fn a_via_link_with_only_a_short_dog_leg_goes_direct() {
        let c = chain_of(&[(0.0, 0.0), (1.5, 0.0), (1.5, 0.08), (3.0, 0.08)]);
        let vias = vec![("N".to_string(), (0.0, 0.0), 0.45), ("N".to_string(), (3.0, 0.08), 0.45)];
        let around = Around { pads: &[], tracks: &[], vias: &vias };
        let o = optimise_chain(&c, &around, true).unwrap();
        assert_eq!(o.points, vec![(0.0, 0.0), (3.0, 0.08)], "{o:?}");
        let shape = shape_of(&o.points, None);
        assert_eq!(shape["form"], "direct");
        assert!(shape["angle_deg"].as_f64().unwrap() > 1.0 && shape["max_off_octilinear_deg"].as_f64().unwrap() > 1.0, "{shape}");
        // any_angle false: octilinear only (the dog-leg, or nothing).
        assert!(optimise_chain(&c, &around, false).is_none_or(|o| octilinear_path(&o.points)));
    }

    /// any_angle false plans no off-octilinear segment (the opt-out).
    #[test]
    fn any_angle_false_plans_octilinear_runs_only() {
        let tree = fixture_tree("pass33_module_j7_41ca058.kicad_pcb");
        let only: BTreeSet<String> = ["/NRF_SWDIO".to_string()].into();
        let options = PlanOptions { any_angle: false, ..PlanOptions::default() };
        for e in tidy_plan_with(&tree, None, &only, &options).0 {
            assert!(e.add.iter().all(|s| octilinear(s.2, s.3)), "{e:?}");
            assert!(e.alternatives.iter().flatten().all(|s| octilinear(s.2, s.3)));
            assert_ne!(e.shape["form"], "direct");
        }
        // The default (any_angle) takes the direct pad-to-pad segment here:
        // its octilinear form ends in a 0.055 mm leg into J7.2.
        let e = &tidy_plan_with(&tree, None, &only, &PlanOptions::default()).0[0];
        assert_eq!(e.shape["form"], "direct", "{:?}", e.shape);
    }

    /// Final check N4: on the whole module board, any_angle false plans no
    /// off-octilinear segment the board does not already have, also where an
    /// end inside a pad moves to the pad's centre (the checker saw /SWCLK at
    /// 141.8°, /NRF_RESET at −11.5° and /NRF_RST at 9.5°, labelled direct).
    #[test]
    fn any_angle_false_adds_no_skewed_segment_on_the_module_board() {
        let tree = fixture_tree("pass33_module_board_575c5f7.kicad_pcb");
        let existing = segments(&tree);
        let options = PlanOptions { any_angle: false, ..PlanOptions::default() };
        let (edits, _, _) = tidy_plan_with(&tree, None, &BTreeSet::new(), &options);
        assert!(edits.len() >= 5, "{}", edits.len());
        for e in &edits {
            for (_, _, a, b) in e.add.iter().chain(e.alternatives.iter().flatten()) {
                let kept = existing.iter().any(|s| (near(s.a, *a) && near(s.b, *b)) || (near(s.a, *b) && near(s.b, *a)));
                assert!(octilinear(*a, *b) || kept, "{} plans a skewed segment {a:?} → {b:?}: {:?}", e.net, e.shape);
            }
            assert_ne!(e.shape["form"], "direct", "{}: {:?}", e.net, e.shape);
        }
    }

    /// Review M1 / convergence, final check N1: an edit refused on this
    /// board is skipped (named) and not planned again; the other edits of
    /// the same net still are; on another board state it is planned again.
    #[test]
    fn an_edit_refused_on_this_board_is_not_planned_again_but_its_nets_other_edits_are() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("m.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb)").unwrap();
        let tree = fixture_tree("pass33_module_board_575c5f7.kicad_pcb");
        let all = tidy_plan_with(&tree, None, &BTreeSet::new(), &PlanOptions::default()).0;
        // A net with two planned edits (on this board /SWCLK has three).
        let net = all.iter().map(|e| e.net.clone()).find(|n| all.iter().filter(|e| &e.net == n).count() >= 2).expect("a net with two edits");
        let mine: Vec<&TidyEdit> = all.iter().filter(|e| e.net == net).collect();
        let refused = mine[0].clone();
        let memory = tidy_memory_after_call(&TidyMemory::default(), &[(refused.clone(), "clearance".into())], &[], &[net.clone()].into());
        assert!(memory.settled.is_empty(), "a net with an edit that passed is not settled: {memory:?}");
        assert_eq!(memory.refused_edits.keys().cloned().collect::<Vec<_>>(), vec![refused.key.clone()]);
        remember_tidy(&board, "sha-a", &memory);
        assert_eq!(tidy_memory_on(&board, "sha-a"), memory);
        assert_eq!(tidy_memory_on(&board, "sha-b"), TidyMemory::default());
        let only: BTreeSet<String> = [net.clone()].into();
        let (edits, skipped, _) = tidy_plan_with(&tree, None, &only, &PlanOptions { refused_edits: tidy_memory_on(&board, "sha-a").refused_edits, ..PlanOptions::default() });
        assert!(!edits.iter().any(|e| e.key == refused.key), "the refused edit is planned again: {edits:?}");
        assert_eq!(edits.len(), mine.len() - 1, "every other edit of {net} is still planned");
        assert!(skipped.iter().any(|s| s["net"] == net.as_str() && s["why"].as_str().unwrap().contains("this edit was refused by a tidy_routes call on this same board")), "{skipped:?}");
        assert!(dir.path().join(".konnect/route-log/.gitignore").is_file());
        // A net whose only edit was refused, and nets with skip rows, are
        // settled (the advice leaves them out); the net that passed is not.
        let rows = vec![json!({"net": "/BOXED", "why": "boxed in"}), json!({"net": net, "why": "boxed in"})];
        let memory = tidy_memory_after_call(&memory, &[(TidyEdit { net: "/ALONE".into(), ..refused.clone() }, "clearance".into())], &rows, &[net.clone()].into());
        assert_eq!(memory.settled.keys().cloned().collect::<Vec<_>>(), vec!["/ALONE".to_string(), "/BOXED".to_string()]);
        assert!(memory.refused_edits.contains_key(&refused.key), "what was read is carried");
    }

    /// Review L1: an edit that lowers its chain's score but raises the net's
    /// whole-board score (here: a staircase added on the net) is caught.
    #[test]
    fn an_edit_that_makes_its_net_worse_is_caught() {
        let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass33_module_j7_575c5f7.kicad_pcb")).unwrap();
        let worse = TidyEdit { net: "/NRF_RESET".into(), kind: "short_jogs", at: (0.0, 0.0), remove: vec![], add: vec![("F.Cu".into(), 0.2, (101.0, 140.0), (102.0, 140.0)), ("F.Cu".into(), 0.2, (102.0, 140.0), (102.0, 140.2)), ("F.Cu".into(), 0.2, (102.0, 140.2), (103.0, 140.2))], length_before: 0.0, length_after: 2.2, alternatives: vec![], locked: false, defects_before: 1, defects_after: 0, shape: Value::Null, key: String::new() };
        assert!(nets_not_improved(&text, &[&worse]).contains("/NRF_RESET"));
        let tree = konnect_sexp::parse_sexp(&text).unwrap();
        let only: BTreeSet<String> = ["/NRF_RESET".to_string()].into();
        let good = tidy_plan_with(&tree, None, &only, &PlanOptions::default()).0;
        assert!(!good.is_empty() && nets_not_improved(&text, &good.iter().collect::<Vec<_>>()).is_empty(), "{good:?}");
    }

    /// Final check N5 (MUT_M3C): a link between two vias inside one exposed
    /// pad (a thermal via grid) is not an off-centre via stub, even with an
    /// offset under the 0.3 mm cap (0.2 mm here); the same link from a via
    /// outside the pad still is.
    #[test]
    fn a_via_grid_link_inside_an_exposed_pad_is_not_an_off_centre_stub() {
        let board = |x0: f64| format!("(kicad_pcb (footprint \"U\" (layer \"F.Cu\") (uuid \"f\") (at 10 10) (property \"Reference\" \"U1\" (at 0 0)) (pad \"9\" smd rect (at 0 0) (size 2 2) (layers \"F.Cu\") (net \"GND\") (uuid \"p\"))) (via (at {x0} 10.2) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\") (uuid \"v1\")) (via (at 10.6 10.2) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\") (uuid \"v2\")) (segment (start {x0} 10.2) (end 10.6 10.2) (width 0.25) (layer \"F.Cu\") (net \"GND\") (uuid \"s\")))");
        let inside = route_quality(&konnect_sexp::parse_sexp(&board(9.4)).unwrap(), 10);
        assert_eq!(inside["off_centre_vias"], 0, "{inside}");
        let outside = route_quality(&konnect_sexp::parse_sexp(&board(8.8)).unwrap(), 10);
        assert_eq!(outside["off_centre_vias"], 1, "a via outside the pad, stub into it 0.2 mm off centre: {outside}");
    }

    /// Review L2: the live delete list names each KIID once.
    #[test]
    fn the_live_delete_list_has_no_repeats() {
        let e = |ids: &[&str]| TidyEdit { net: "N".into(), kind: "short_jogs", at: (0.0, 0.0), remove: ids.iter().map(|s| s.to_string()).collect(), add: vec![], length_before: 0.0, length_after: 0.0, alternatives: vec![], locked: false, defects_before: 1, defects_after: 0, shape: Value::Null, key: String::new() };
        assert_eq!(live_remove_list(&[e(&["a", "tail"]), e(&["b", "tail"])]), vec!["a".to_string(), "b".to_string(), "tail".to_string()]);
    }

    /// N8: a 90.0° joint is not acute (rounding), a joint inside a pad's
    /// copper is not a joint, a real 45° joint still is.
    #[test]
    fn right_angles_and_in_pad_joints_are_not_acute() {
        // 90° within rounding: (0,0) → (1,0) → (1.00001, 1).
        let c = Chain { net: "N".into(), layer: "F.Cu".into(), width: 0.2, points: vec![(0.0, 0.0), (1.0, 0.0), (0.99998, 1.0)], uuids: vec![], locked: false };
        assert!(turn(c.points[0], c.points[1], c.points[2]) > 90.0 + 1e-6, "the old test called it acute");
        assert!(defects(&c).acute.is_empty());
        let sharp = Chain { points: vec![(0.0, 0.0), (1.0, 0.0), (0.4, 0.6)], ..c.clone() };
        assert_eq!(defects(&sharp).acute.len(), 1);
        // A short step to a pad centre, inside the pad: no joint.
        let board = "(kicad_pcb (footprint \"C\" (layer \"F.Cu\") (uuid \"f\") (at 10 10) (property \"Reference\" \"C42\" (at 0 0)) (pad \"1\" smd rect (at 0 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"X\") (uuid \"p\"))) (segment (start 5 10.03) (end 10.04 10.03) (width 0.2) (layer \"F.Cu\") (net \"X\") (uuid \"s1\")) (segment (start 10.04 10.03) (end 10 10) (width 0.2) (layer \"F.Cu\") (net \"X\") (uuid \"s2\")))";
        let q = route_quality(&konnect_sexp::parse_sexp(board).unwrap(), 10);
        assert_eq!((q["acute_joints"].as_u64(), q["tiny_steps"].as_u64()), (Some(0), Some(0)), "{q}");
    }

    /// A pad left sideways and stepped back to its exit direction is a jog;
    /// a pad left along its exit direction is not.
    #[test]
    fn a_sideways_pad_exit_makes_the_first_step_a_jog() {
        // A footprint centred at (0, 0) with an SMD pad at (5, 0) whose long
        // axis is x: its exit is +x.
        let fp = "(footprint \"U\" (layer \"F.Cu\") (uuid \"f\") (at 0 0) (property \"Reference\" \"U1\" (at 0 0)) (pad \"1\" smd rect (at 5 0) (size 0.6 0.3) (layers \"F.Cu\") (net \"X\") (uuid \"p\")))";
        let seg = |a: (f64, f64), b: (f64, f64), id: &str| format!("(segment (start {} {}) (end {} {}) (width 0.2) (layer \"F.Cu\") (net \"X\") (uuid \"{id}\"))", a.0, a.1, b.0, b.1);
        // Sideways: up 0.3, then along +x again.
        let board = format!("(kicad_pcb {fp} {} {})", seg((5.0, 0.0), (5.0, -0.3), "a"), seg((5.0, -0.3), (8.0, -0.3), "b"));
        let q = route_quality(&konnect_sexp::parse_sexp(&board).unwrap(), 10);
        assert_eq!(q["short_jogs"], 1, "{q}");
        // Along the exit, then a corner: nothing.
        let board = format!("(kicad_pcb {fp} {} {})", seg((5.0, 0.0), (5.6, 0.0), "a"), seg((5.6, 0.0), (5.6, 3.0), "b"));
        let q = route_quality(&konnect_sexp::parse_sexp(&board).unwrap(), 10);
        assert_eq!(q["defect_score"], 0, "{q}");
    }

    /// Prints the quality rows of the whole boards (PASS33_BOARDS), the
    /// evidence in reviews/pass33-artefacts/out/metric-*.txt.
    #[test]
    #[ignore = "needs PASS33_BOARDS"]
    fn print_module_quality() {
        let dir = std::path::PathBuf::from(std::env::var("PASS33_BOARDS").unwrap());
        for name in ["module-0df8f84", "module-41ca058", "module-575c5f7", "eth-current"] {
            let Ok(text) = std::fs::read_to_string(dir.join(format!("{name}.kicad_pcb"))) else { continue };
            let tree = konnect_sexp::parse_sexp(&text).unwrap();
            let q = route_quality(&tree, 200);
            println!("=== {name}: {}", json!({"jogs": q["short_jogs"], "stairs": q["stair_steps"], "tiny": q["tiny_steps"], "acute": q["acute_joints"], "back": q["back_tracks"], "offc": q["off_centre_vias"], "over": q["via_overshoots"], "hops": q["layer_hops"], "score": q["defect_score"]}));
            for n in q["nets"].as_array().unwrap() {
                let mut at = n["at"].clone();
                for k in ["short_jogs", "stair_steps", "tiny_steps", "acute_joints", "back_tracks", "off_centre_vias", "via_overshoots", "layer_hops"] {
                    if at[k].as_array().is_some_and(|a| a.is_empty()) {
                        at.as_object_mut().unwrap().remove(k);
                    }
                }
                println!("{} locked={} {}", n["net"], n["locked"], at);
            }
        }
    }
}

