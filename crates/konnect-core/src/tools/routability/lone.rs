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

/// What the pre-check knows about a lone open net beyond the geometry
/// (Pass 34, board-run N6, Pass 32 review L-b).
pub(crate) struct LoneContext<'a> {
    /// A differential-pair half or a USB net (`Some("pair")`).
    pub pair: &'a dyn Fn(&str) -> bool,
    /// Some of the net's copper is locked.
    pub locked: &'a dyn Fn(&str) -> bool,
    /// A supply net: a supply-like name or the intent's role `power` (plane
    /// nets are fan-out work and never reach here).
    pub supply: &'a dyn Fn(&str) -> bool,
    /// Nets whose locked copper an import in effect created, so the lock is
    /// `lock_routing`'s, not a hand route (review M3b,
    /// `ladder::lock_routing_nets`).
    pub lock_routing: &'a BTreeSet<String>,
    /// Grouped passes tried and left open, as `neighbours:<net>` /
    /// `plain:<net>` (the route log, [`super`] tiebreak ladder).
    pub tried: &'a BTreeSet<String>,
    /// Pass 35: a grouped pass of `group` after ripping up `rip` would be
    /// a job a tried canonical rung already ran (`ladder::basis_after_rip`).
    pub same_job: &'a dyn Fn(&BTreeSet<String>, &BTreeSet<String>) -> bool,
    /// Pass 37: nets a route-lock replay wrote; never ripped as neighbours.
    pub replayed: &'a BTreeSet<String>,
}

/// The narrowest copper dimension of the pads at the airwire's ends.
fn narrowest_end(model: &BoardModel, w: &Airwire) -> Option<(String, f64)> {
    [&w.a, &w.b]
        .iter()
        .filter_map(|e| e.pad.as_ref())
        .filter_map(|(r, n)| model.pads.iter().find(|p| &p.reference == r && &p.number == n).map(|p| (format!("{r}.{n}"), p.size.0.min(p.size.1))))
        .min_by(|a, b| a.1.total_cmp(&b.1))
}

/// The actions for the open airwires of nets a reroute left open. Every
/// net gets one decision (Pass 34): a pair half or USB net, a supply net, a
/// hand route left unfinished, or the neighbours / fence advice; when none
/// of those applies, route it by hand, so no open net is named without an
/// action.
pub(crate) fn actions(model: &BoardModel, rules: &NetRules, open: &[&Airwire], routing_layers: &[String], ctx: &LoneContext) -> Vec<Value> {
    let supply_name = crate::tools::pcb_routing::supply_like;
    let mut out: Vec<Value> = Vec::new();
    // (airwire, why) per hand-routing reason, in a stable order.
    let mut hand: Vec<(&Airwire, &'static str)> = Vec::new();
    let mut power: Vec<&Airwire> = Vec::new();
    for w in open {
        // A pair half or a USB net is routed by hand (WORKFLOW §4.2), never
        // by another grouped pass (review M2).
        if (ctx.pair)(&w.net) {
            hand.push((w, "pair"));
            continue;
        }
        // Pass 34 (N6): a supply net left open gets its own advice: a trunk
        // by hand at its required width (WORKFLOW §4.2), never "fine, no
        // action" and never the pair text.
        if (ctx.supply)(&w.net) {
            power.push(w);
            continue;
        }
        // Pass 32 review L-b: locked copper is a hand route only when no
        // import routed the net; `lock_routing` locks autorouted copper too.
        let lock_from_autoroute = (ctx.locked)(&w.net) && ctx.lock_routing.contains(&w.net);
        if (ctx.locked)(&w.net) && !lock_from_autoroute {
            hand.push((w, "hand_route_locked"));
            continue;
        }
        let mut acted = false;
        let mut parts: Vec<String> = [&w.a, &w.b].iter().filter_map(|e| e.pad.as_ref().map(|(r, _)| r.clone())).collect::<BTreeSet<_>>().into_iter().collect();
        // Pass 34: an airwire that ends on the net's partial copper (a
        // locked autorouted stub) names one part or none; the net's own
        // parts decide then, when it has exactly two.
        if parts.len() < 2 {
            let of_net: BTreeSet<String> = model.pads.iter().filter(|p| p.net.as_deref() == Some(w.net.as_str())).map(|p| p.reference.clone()).collect();
            if of_net.len() == 2 {
                parts = of_net.into_iter().collect();
            }
        }
        if parts.len() == 2 {
            let nets_of = |r: &str| -> BTreeSet<String> { model.pads.iter().filter(|p| p.reference == r).filter_map(|p| p.net.clone()).collect() };
            let shared: Vec<String> = nets_of(&parts[0])
                .intersection(&nets_of(&parts[1]))
                .filter(|n| **n != w.net && !ctx.replayed.contains(*n) && !model.plane.nets.is_plane(n) && !supply_name(n) && !(ctx.supply)(n) && !(ctx.pair)(n) && (ctx.lock_routing.contains(*n) || !(ctx.locked)(n)) && !n.starts_with("unconnected-"))
                .cloned()
                .collect();
            if !shared.is_empty() {
                let mut group = vec![w.net.clone()];
                group.extend(shared.iter().cloned());
                // Pass 34 (N4): the same grouped pass, once. A group the
                // route log says was tried and left open goes by hand.
                if group.iter().all(|n| ctx.tried.contains(&format!("neighbours:{n}"))) {
                    hand.push((w, "neighbours_tried"));
                    continue;
                }
                let mut rip: BTreeSet<String> = shared.iter().cloned().collect();
                if lock_from_autoroute {
                    rip.insert(w.net.clone());
                }
                let key: BTreeSet<String> = group.iter().cloned().collect();
                // Pass 35: the rip-up would rebuild the start of a grouped
                // pass of this group that already ran: the same job.
                if (ctx.same_job)(&key, &rip) {
                    hand.push((w, "neighbours_tried"));
                    continue;
                }
                // Review M3b: one row per group, one rip-up for it.
                if let Some(row) = out.iter_mut().find(|a| a["action"] == "route_with_neighbours" && a["then_route_group"].as_array().is_some_and(|g| g.iter().filter_map(|n| n.as_str()).map(str::to_string).collect::<BTreeSet<_>>() == key)) {
                    let mut nets: Vec<String> = row["nets"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
                    nets.push(w.net.clone());
                    let mut all: BTreeSet<String> = row["rip_up_args"]["nets"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
                    all.extend(rip);
                    row["nets"] = json!(nets);
                    row["rip_up_args"] = json!({"nets": all, "include_locked": all.iter().any(|n| (ctx.locked)(n)), "dry_run": true});
                } else {
                // Review M3a: include_locked from every net of the rip set (a
                // locked neighbour that an import routed is ripped too).
                let include_locked = rip.iter().any(|n| (ctx.locked)(n));
                out.push(json!({
                    "action": "route_with_neighbours",
                    "tool": "rip_up_nets",
                    "net": w.net,
                    "nets": [w.net],
                    "airwire": super::airwire_json(w),
                    "parts": parts,
                    "rip_up_nets": shared,
                    "rip_up_args": {"nets": rip, "include_locked": include_locked, "dry_run": true},
                    "then_route_group": group,
                    "why": format!(
                        "{} stayed open after the last reroute although no airwire of it is blocked on every layer, so no rip-up round names it: the nets it shares parts {} and {} with compete for the same lanes. Rip them up (dry run first; follow rip_up_args, which sets include_locked when a net's locked copper is lock_routing's) and route all of them in one grouped pass (export_specctra_dsn nets: then_route_group); this is what routed the module's NRF_IRQ and the eth board's RXD1{}",
                        w.net,
                        parts[0],
                        parts[1],
                        if include_locked { ". Locked copper in the rip set came from an import (lock_routing locked it; no hand route is ripped)".to_string() } else { String::new() }
                    ),
                }));
                }
                acted = true;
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
                            .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)))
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
                acted = true;
            }
        }
        if !acted {
            hand.push((w, "no_neighbour_no_fence"));
        }
    }
    if !power.is_empty() {
        let rows: Vec<Value> = power
            .iter()
            .map(|w| {
                let (width, _) = rules.rule(&w.net);
                let narrow = narrowest_end(model, w);
                let mut row = super::airwire_json(w);
                row["width_mm"] = json!(super::round3(width));
                if let Some((pad, size)) = narrow.filter(|(_, s)| *s + 1e-9 < width) {
                    // Review M4 (agreed row 5): never below the governing
                    // minimum, the net's .kicad_dru width rule or the board's
                    // track minimum, whichever is larger; route_path's DRC gate
                    // refuses anything narrower.
                    let (min, from) = match rules.dru_width(&w.net) {
                        Some((d, name)) if d >= rules.fab_w => (d, format!("rule '{name}'")),
                        _ => (rules.fab_w, "the board's minimum track width".to_string()),
                    };
                    row["neck_down"] = if size + 1e-9 >= min {
                        json!({"at_pad": pad, "pad_width_mm": super::round3(size), "to_mm": super::round3(size), "possible": true, "governing_min": {"min_mm": super::round3(min), "from": from}, "why": "the required width is wider than this pad: neck the first segment down to the pad's width at the pad, which the governing minimum allows (route_path takes one width per route: route the neck as its own short route, or start the trunk at a waypoint just outside the pad)"})
                    } else {
                        json!({
                            "at_pad": pad,
                            "pad_width_mm": super::round3(size),
                            "to_mm": super::round3(min),
                            "possible": false,
                            "governing_min": {"min_mm": super::round3(min), "from": from},
                            "why": format!("the pad ({:.3} mm) is narrower than the governing minimum {:.3} mm ({from}), so no legal neck exists: a track at the minimum overhangs the pad", size, min),
                            "remedies": [
                                format!("state the pin's real current in the intent with its source (set_design_intent nets {{\"{}\": {{current_a, source}}}}, as eth did for /RP_1V1), so the generated width rule allows the narrower neck", w.net),
                                "or add a cited custom neck rule: a .kicad_dru rule with the lower track_width min, conditioned on the net and the pin's area, with its source (apply_fab_rules custom rules)",
                            ],
                        })
                    };
                }
                row
            })
            .collect();
        out.push(json!({
            "action": "route_power_by_hand",
            "tool": "route_path",
            "airwires": rows,
            "why": "supply nets left open by the autoroute: route each as a trunk by hand with route_path at width_mm (the net's required width: intent current or class), locked (WORKFLOW §4.2: power trunks by hand at their real width). They are not ripped as neighbours of other nets, and another grouped pass does not route them: with Freerouting's neck-down off (Pass 31) a wide class cannot enter a fine-pitch pin, so where a pad is narrower than the width the row says where to neck down",
        }));
    }
    if !hand.is_empty() {
        let text = |why: &str| match why {
            "pair" => "a differential-pair half or USB net: pairs and critical nets are hand-routed before the autoroute (WORKFLOW §4.2), not given another grouped pass",
            "hand_route_locked" => "its locked copper is a hand route (no import routed this net, so the lock is not lock_routing's): finish the hand route with route_path",
            "neighbours_tried" => "the grouped pass with the nets that share its parts was tried and left it open (route log); the same pass gives the same result (Freerouting is deterministic for one job), so route it by hand, swap a pin, or move a part",
            _ => "no net shares both its parts and no plane via fences its pads, so no rip-up or grouped pass has anything to change: route it by hand with route_path, swap a pin, or move a part",
        };
        let rows: Vec<Value> = hand
            .iter()
            .map(|(w, why)| {
                let mut row = super::airwire_json(w);
                row["why"] = json!(why);
                row
            })
            .collect();
        let reasons: BTreeSet<&str> = hand.iter().map(|(_, why)| *why).collect();
        out.push(json!({
            "action": "route_by_hand",
            "tool": "route_path",
            "airwires": rows,
            "reasons": reasons.iter().map(|r| json!({"why": r, "text": text(r)})).collect::<Vec<_>>(),
            "why": format!("route these by hand with route_path: {}", reasons.iter().map(|r| text(r)).collect::<Vec<_>>().join("; ")),
        }));
    }
    out
}

/// The lone-net actions' grouped pass, in the shape of Pass 31's structured
/// `tiebreak` field (`{nets, export_args, route_args, import_args, note}`),
/// so both name one group (coordinator, 2026-11-26). `None` when no
/// `route_with_neighbours` fired. Pass 34: on a tight verdict it is the
/// response's `tiebreak` (kind `neighbours`), with the rip-up as data.
pub(crate) fn tiebreak_group(actions: &[Value]) -> Option<Value> {
    let rwn: Vec<&Value> = actions.iter().filter(|a| a["action"] == "route_with_neighbours").collect();
    let nets: BTreeSet<String> = rwn.iter().flat_map(|a| a["then_route_group"].as_array().cloned().unwrap_or_default()).filter_map(|n| n.as_str().map(str::to_string)).collect();
    let rip: BTreeSet<String> = rwn.iter().flat_map(|a| a["rip_up_args"]["nets"].as_array().cloned().unwrap_or_default()).filter_map(|n| n.as_str().map(str::to_string)).collect();
    let include_locked = rwn.iter().any(|a| a["rip_up_args"]["include_locked"] == true);
    (!nets.is_empty()).then(|| {
        json!({
            "kind": "neighbours",
            "nets": nets,
            // Pass 34 (Pass 32 review L-e): the rip-up comes first, as data.
            "rip_up": {"tool": "rip_up_nets", "args": {"nets": rip, "include_locked": include_locked, "dry_run": true}},
            "export_args": { "nets": nets },
            "route_args": { "max_passes": 15 },
            "import_args": { "accept": "per_net" },
            "steps": ["rip_up_nets (dry run, then dry_run false)", "export_specctra_dsn", "route_specctra_dsn", "apply_specctra_ses"],
            "note": format!("first rip_up_nets of {} (rip_up.args; needs_action route_with_neighbours), then a grouped Freerouting pass of these nets: export_specctra_dsn with export_args, route_specctra_dsn with route_args, apply_specctra_ses with import_args", rip.into_iter().collect::<Vec<_>>().join(", ")),
        })
    })
}
