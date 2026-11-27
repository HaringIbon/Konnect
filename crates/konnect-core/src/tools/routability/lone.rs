//! Pass 32 (board-run #9): a way forward for an open net that a reroute left
//! open while no airwire of it is blocked on every layer (the verdict says
//! `fine`, or `tight` with nothing to rip up), so the rip-up rounds have
//! nothing to propose.
//!
//! What worked on both boards of the board run (module `/NRF_IRQ`, eth
//! `/ETH_RXD1`) is named as two decision-ready actions:
//! - `route_with_neighbours`: rip the signal nets that share the open
//!   airwire's two parts and route them together with it, in one grouped pass
//!   (rip-up and reroute of the competing nets, the negotiated-congestion
//!   idea: they are re-routed together, not one after the other;
//!   `arxiv-2611-02304-global-routing-rrr-history` §2.2.2).
//! - `lane_fenced_by_plane_vias`: at one end of the airwire every escape lane
//!   within 2 mm is blocked, and plane-net vias are among the blockers, and
//!   without those vias a lane opens. The fan-out's own vias fenced eth RXD1's
//!   pin 7. It names the vias and the pads they serve: delete them, route, and
//!   fan out again.

use super::crossings::{Airwire, AirwireEnd};
use super::{BoardModel, NetRules, Pt};
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// Escape rays per end pad, and how far past the pad edge they reach (mm).
const RAYS: usize = 48;
const RAY_MM: f64 = 2.0;

fn seg_dist(p: Pt, a: Pt, b: Pt) -> f64 {
    super::geom::point_segment_distance(p, a, b)
}

fn segments_cross(a: Pt, b: Pt, c: Pt, d: Pt) -> bool {
    let o = |p: Pt, q: Pt, r: Pt| (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0);
    let (d1, d2, d3, d4) = (o(c, d, a), o(c, d, b), o(a, b, c), o(a, b, d));
    ((d1 > 0.0) != (d2 > 0.0)) && ((d3 > 0.0) != (d4 > 0.0))
}

fn seg_seg_dist(a: Pt, b: Pt, c: Pt, d: Pt) -> f64 {
    if segments_cross(a, b, c, d) {
        return 0.0;
    }
    seg_dist(a, c, d).min(seg_dist(b, c, d)).min(seg_dist(c, a, b)).min(seg_dist(d, a, b))
}

fn poly_seg_dist(poly: &[Pt], a: Pt, b: Pt) -> f64 {
    (0..poly.len()).map(|i| seg_seg_dist(a, b, poly[i], poly[(i + 1) % poly.len()])).fold(f64::INFINITY, f64::min)
}

/// What blocks one escape ray: `None` when it is free; `Some(plane vias)`
/// when only plane-net vias block it; `Some([])` when anything else does.
#[allow(clippy::too_many_arguments)]
fn ray_blockers(model: &BoardModel, net: &str, layer: &str, a: Pt, b: Pt, hw: f64, clear: f64, me: (&str, &str)) -> Option<Vec<usize>> {
    let mut plane_vias = Vec::new();
    let mut other = false;
    for t in &model.tracks {
        if t.seg.layer == layer && t.seg.net.as_deref() != Some(net) && seg_seg_dist(a, b, t.seg.a, t.seg.b) < hw + t.width / 2.0 + clear {
            other = true;
        }
    }
    for (k, v) in model.vias.iter().enumerate() {
        if v.net.as_deref() != Some(net) && seg_dist(v.at, a, b) < hw + v.size / 2.0 + clear {
            if v.net.as_deref().is_some_and(|n| model.plane.nets.is_plane(n)) {
                plane_vias.push(k);
            } else {
                other = true;
            }
        }
    }
    for p in &model.pads {
        if (p.reference.as_str(), p.number.as_str()) == me || p.net.as_deref() == Some(net) {
            continue;
        }
        if (!p.smd || p.layer == layer) && poly_seg_dist(&p.outline, a, b) < hw + clear {
            other = true;
        }
    }
    if other {
        Some(Vec::new())
    } else if !plane_vias.is_empty() {
        Some(plane_vias)
    } else {
        None
    }
}

/// Whether the end is fenced: every ray blocked on every layer the pad
/// reaches, with plane vias, and a ray freed by removing them. Returns the
/// vias (indices into `model.vias`) of the freed rays.
fn fence(model: &BoardModel, rules: &NetRules, net: &str, end: &AirwireEnd, routing_layers: &[String]) -> Option<BTreeSet<usize>> {
    let (r, n) = end.pad.as_ref()?;
    let pad = model.pads.iter().find(|p| &p.reference == r && &p.number == n)?;
    let (width, clear) = rules.rule(net);
    let hw = width / 2.0;
    let layers: Vec<String> = if pad.smd { vec![pad.layer.to_string()] } else { routing_layers.to_vec() };
    let reach = pad.size.0.hypot(pad.size.1) / 2.0;
    let mut freed: BTreeSet<usize> = BTreeSet::new();
    for layer in &layers {
        for k in 0..RAYS {
            let th = std::f64::consts::TAU * k as f64 / RAYS as f64;
            let d = (th.cos(), th.sin());
            // From the pad edge out (the start inside the pad's own copper
            // blocks nothing of another net).
            let start = (pad.center.0 + d.0 * reach * 0.5, pad.center.1 + d.1 * reach * 0.5);
            let stop = (pad.center.0 + d.0 * (reach + RAY_MM), pad.center.1 + d.1 * (reach + RAY_MM));
            match ray_blockers(model, net, layer, start, stop, hw, clear, (r.as_str(), n.as_str())) {
                None => return None,
                Some(vias) if !vias.is_empty() => freed.extend(vias),
                Some(_) => {}
            }
        }
    }
    (!freed.is_empty()).then_some(freed)
}

/// The actions for the open airwires of nets a reroute left open.
pub(crate) fn actions(model: &BoardModel, rules: &NetRules, open: &[&Airwire], routing_layers: &[String], protected: &dyn Fn(&str) -> Option<&'static str>) -> Vec<Value> {
    let supply = crate::tools::pcb_routing::supply_like;
    let mut out = Vec::new();
    let mut hand: Vec<&Airwire> = Vec::new();
    for w in open {
        // A pair half, a USB or a locked net is routed by hand (WORKFLOW
        // §4.2), never by another grouped pass (review M2).
        if protected(&w.net).is_some() {
            hand.push(w);
            continue;
        }
        let parts: Vec<String> = [&w.a, &w.b].iter().filter_map(|e| e.pad.as_ref().map(|(r, _)| r.clone())).collect::<BTreeSet<_>>().into_iter().collect();
        if parts.len() == 2 {
            let nets_of = |r: &str| -> BTreeSet<String> { model.pads.iter().filter(|p| p.reference == r).filter_map(|p| p.net.clone()).collect() };
            let shared: Vec<String> = nets_of(&parts[0])
                .intersection(&nets_of(&parts[1]))
                .filter(|n| **n != w.net && !model.plane.nets.is_plane(n) && !supply(n) && protected(n).is_none() && !n.starts_with("unconnected-"))
                .cloned()
                .collect();
            if !shared.is_empty() {
                let mut group = vec![w.net.clone()];
                group.extend(shared.iter().cloned());
                out.push(json!({
                    "action": "route_with_neighbours",
                    "tool": "rip_up_nets",
                    "net": w.net,
                    "airwire": super::airwire_json(w),
                    "parts": parts,
                    "rip_up_nets": shared,
                    "then_route_group": group,
                    "why": format!(
                        "{} stayed open after the last reroute although no airwire of it is blocked on every layer, so no rip-up round names it: the nets it shares parts {} and {} with compete for the same lanes. Rip them up (dry run first) and route all of them in one grouped pass (export_specctra_dsn nets: then_route_group); this is what routed the module's NRF_IRQ and the eth board's RXD1",
                        w.net, parts[0], parts[1]
                    ),
                }));
            }
        }
        for end in [&w.a, &w.b] {
            if let Some(vias) = fence(model, rules, &w.net, end, routing_layers) {
                let rows: Vec<Value> = vias
                    .iter()
                    .map(|&k| {
                        let v = &model.vias[k];
                        let net = v.net.clone().unwrap_or_default();
                        // The plane pad it serves: the nearest pad of its net.
                        let served = model
                            .pads
                            .iter()
                            .filter(|p| p.net.as_deref() == Some(net.as_str()))
                            .map(|p| (format!("{}.{}", p.reference, p.number), (p.center.0 - v.at.0).hypot(p.center.1 - v.at.1)))
                            .filter(|(_, d)| *d <= 2.5)
                            .min_by(|a, b| a.1.total_cmp(&b.1))
                            .map(|(p, _)| p);
                        json!({"at": [super::round3(v.at.0), super::round3(v.at.1)], "net": net, "uuid": v.uuid, "serves": served, "locked": v.locked})
                    })
                    .collect();
                let pad = end.pad.as_ref().map(|(r, n)| format!("{r}.{n}")).unwrap_or_default();
                out.push(json!({
                    "action": "lane_fenced_by_plane_vias",
                    "tool": "delete_vias",
                    "net": w.net,
                    "pad": pad,
                    "vias": rows,
                    "then": "route the net (route_path or a grouped autoroute), then fanout_to_plane again for the pads those vias served",
                    "why": format!(
                        "every escape lane from {pad} within {RAY_MM} mm is blocked on its layer(s), and plane vias are among the blockers: without these {} via(s) a lane opens. A plane via blocks this airwire's only lane (the eth board's C39/C40 vias fenced RXD1's pin 7)",
                        rows.len()
                    ),
                }));
            }
        }
    }
    if !hand.is_empty() {
        out.push(json!({
            "action": "route_by_hand",
            "tool": "route_path",
            "airwires": hand.iter().map(|w| super::airwire_json(w)).collect::<Vec<_>>(),
            "why": "the last autoroute left these pair, USB or locked nets open; route them by hand with route_path (WORKFLOW §4.2: pairs and critical nets are hand-routed before the autoroute), not with another grouped pass",
        }));
    }
    out
}

/// The lone-net actions' grouped pass, in the shape of Pass 31's structured
/// `tiebreak` field (`{nets, export_args, route_args, import_args, note}`),
/// so both name one group (coordinator, 2026-11-26). `None` when no
/// `route_with_neighbours` fired. MERGE HOOK: when this is `Some`, it takes
/// the place of Pass 31's `tiebreak` in the response (the lone actions take
/// precedence in the recommendation only when they fire).
pub(crate) fn tiebreak_group(actions: &[Value]) -> Option<Value> {
    let nets: BTreeSet<String> = actions
        .iter()
        .filter(|a| a["action"] == "route_with_neighbours")
        .flat_map(|a| a["then_route_group"].as_array().cloned().unwrap_or_default())
        .filter_map(|n| n.as_str().map(str::to_string))
        .collect();
    let rip: BTreeSet<String> = actions
        .iter()
        .filter(|a| a["action"] == "route_with_neighbours")
        .flat_map(|a| a["rip_up_nets"].as_array().cloned().unwrap_or_default())
        .filter_map(|n| n.as_str().map(str::to_string))
        .collect();
    (!nets.is_empty()).then(|| {
        json!({
            "nets": nets,
            "export_args": { "nets": nets },
            "route_args": { "max_passes": 15 },
            "import_args": { "accept": "per_net" },
            "note": format!("after rip_up_nets of {} (needs_action route_with_neighbours, dry run first): a grouped Freerouting pass of these nets, export_specctra_dsn with export_args, route_specctra_dsn with route_args, apply_specctra_ses with import_args", rip.into_iter().collect::<Vec<_>>().join(", ")),
        })
    })
}
