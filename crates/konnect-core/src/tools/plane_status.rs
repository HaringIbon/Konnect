//! One definition of "plane net", and of where each plane pad stands
//! (Pass 26, Tier 2 review H1).
//!
//! Before this module five places decided on their own which nets planes
//! carry: `fanout_to_plane` (any inner zone), `check_routability` (power
//! layer, mixed pour, or half the board), the `plane_connection` judge
//! (coverage or intent role), the `rip_up_nets` footprint walk (any zone)
//! and the Specctra export (left out of the job only when the legacy fan-out
//! walk found every pad reaching its plane). After a normal fan-out that left
//! `no_site` pads, the pre-check said `fine` while the export handed the
//! whole of GND and +3V3 to Freerouting. Every one of them now reads
//! [`PlaneNets`] and, where pads matter, [`PlaneStatus`].
//!
//! **Plane layers of a net** (one rule; the judge's Pass 18 coverage rule
//! plus the layer type the export and the pre-check use):
//! - the intent's `plane_layers` for the net, when it names any;
//! - else every layer where the net's zone copper (fill, else outline)
//!   covers [`PLANE_MIN_COVERAGE`] of the board's outline box, and every
//!   inner layer typed `power` that holds a zone of the net;
//! - else, for an intent role `plane` net, every layer it has a zone on.
//!
//! A net is a **plane net** when it has a plane layer that is an inner layer,
//! or the intent gives it the role `plane`.
//!
//! **What the export does with it** ([`Disposition`]): a plane net with a
//! plane layer that is inner and not `mixed` (a *solid* plane: the DSN types
//! it `power`, Freerouting never routes there,
//! `freerouting-2-3-0-structure-java`) leaves the routing job whenever its
//! fill joins every via and through-hole pad of the net
//! (`left_to_plane`). Its pads that do not reach the plane yet are reported,
//! never routed as traces: a routed daisy chain would break the own-via rule
//! (UG483 p.30 one land to one via, `xilinx-ug483-7series-pcb`; LearnEMC
//! "never use traces", `learnemc-decoupling-widely-spaced-planes`). A plane
//! net whose inner pours are all on `mixed` layers, whose solid fill misses
//! a via, or that has no inner plane at all stays in the job, and its
//! airwires are routing demand.

use crate::tools::design_intent::{DesignIntent, PlaneVerdict};
use konnect_sexp::SexpNode;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A zone layer is a plane of its net when its copper covers at least this
/// share of the board's outline box (Konnect judgement, Pass 18: a
/// regulator's local pour is not a plane), unless the intent names the
/// net's plane layers or the layer is typed `power`.
pub(crate) const PLANE_MIN_COVERAGE: f64 = 0.25;

/// What the routing export does with a plane net.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    /// Out of the routing job: its solid plane joins every via and
    /// through-hole pad, so the refilled plane connects it. Pads without a
    /// way down stay unconnected and are reported.
    LeftToPlane,
    /// In the job: every inner pour of the net is on a `mixed` layer, which
    /// the router crosses, so its own traces must connect its pads.
    KeptForMixedPlane,
    /// In the job: its solid-plane fill does not join every via and
    /// through-hole pad (a partial pour, or no fill in the file).
    KeptForPartialPlane,
    /// In the job: no inner plane layer (an intent `plane` net poured only on
    /// an outer layer).
    KeptNoInnerPlane,
}

/// One plane net and what the export does with it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PlaneNet {
    pub net: String,
    /// The layers where the net's pour is its plane.
    pub layers: Vec<String>,
    /// The plane layers that are inner and not `mixed`.
    pub solid_layers: Vec<String>,
    /// Why the net is a plane net.
    pub why: String,
    pub disposition: Disposition,
    pub disposition_reason: String,
}

/// The board's plane nets.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PlaneNets {
    pub nets: BTreeMap<String, PlaneNet>,
    /// Inner copper layers that are a solid plane of some net: the DSN types
    /// them `power`, so the router does not route on them.
    pub solid_layers: BTreeSet<String>,
    /// Copper layer kinds from the stack-up (`signal`, `power`, `mixed`, …).
    pub layer_kinds: BTreeMap<String, String>,
}

fn is_inner(layer: &str) -> bool {
    layer.starts_with("In") && layer.ends_with(".Cu")
}

/// Plane layers of every net with a zone, and why: the rule in the module
/// doc. Shared with the `plane_connection` judge, which reads the same zones.
pub(crate) fn plane_layers_by_net(
    zones: &BTreeMap<String, crate::tools::design_intent::ZoneLayers>,
    intent: &DesignIntent,
    board_area: Option<f64>,
    layer_kinds: &BTreeMap<String, String>,
) -> BTreeMap<String, (Vec<String>, String)> {
    let mut out = BTreeMap::new();
    for (net, z) in zones {
        let zone_layers: Vec<&String> = z.layers().filter(|l| l.ends_with(".Cu")).collect();
        let role_plane = intent.nets.get(net).is_some_and(|n| n.role == "plane");
        let declared = intent.nets.get(net).map(|n| n.plane_layers.clone()).unwrap_or_default();
        let (layers, why): (Vec<String>, String) = if !declared.is_empty() {
            let l: Vec<String> = declared.into_iter().filter(|l| zone_layers.contains(&l)).collect();
            let why = format!("intent plane_layers {l:?}");
            (l, why)
        } else {
            let mut reasons = Vec::new();
            let covering: Vec<String> = zone_layers
                .iter()
                .filter(|l| {
                    let kind = layer_kinds.get(l.as_str()).map(String::as_str);
                    if is_inner(l) && kind == Some("power") {
                        reasons.push(format!("zone on {l}, a power-typed layer"));
                        return true;
                    }
                    let covers = board_area.is_none_or(|a| z.copper(l).iter().map(|p| crate::tools::design_intent::polygon_area(p)).sum::<f64>() >= PLANE_MIN_COVERAGE * a);
                    if covers {
                        reasons.push(match board_area {
                            Some(_) => format!("pour on {l} covers at least {:.0} % of the board", PLANE_MIN_COVERAGE * 100.0),
                            None => format!("pour on {l} (the board has no outline to measure coverage against)"),
                        });
                    }
                    covers
                })
                .map(|l| l.to_string())
                .collect();
            if covering.is_empty() && role_plane {
                (zone_layers.iter().map(|l| l.to_string()).collect(), "intent role plane".to_string())
            } else {
                (covering, reasons.join("; "))
            }
        };
        if !layers.is_empty() && (layers.iter().any(|l| is_inner(l)) || role_plane) {
            out.insert(net.clone(), (layers, why));
        }
    }
    out
}

impl PlaneNets {
    /// The plane nets of a board, with the intent beside it.
    pub(crate) fn read(tree: &SexpNode, intent: &DesignIntent) -> Self {
        let all_layers = konnect_sexp::layers::layers(tree);
        let copper = konnect_sexp::layers::copper(&all_layers);
        let layer_kinds: BTreeMap<String, String> = copper.iter().map(|l| (l.name.clone(), l.kind.clone())).collect();
        let names: Vec<String> = copper.iter().map(|l| l.name.clone()).collect();
        let zones = crate::tools::design_intent::zone_copper(tree, &names);
        let area = crate::tools::design_intent::board_box_area(tree);
        let mut nets = BTreeMap::new();
        let mut solid_all = BTreeSet::new();
        for (net, (layers, why)) in plane_layers_by_net(&zones, intent, area, &layer_kinds) {
            let mixed = |l: &str| layer_kinds.get(l).is_some_and(|k| k == "mixed");
            let solid: Vec<String> = layers.iter().filter(|l| is_inner(l) && !mixed(l)).cloned().collect();
            let (disposition, disposition_reason) = if !solid.is_empty() {
                match fill_joins_every_drop(tree, &net, &solid) {
                    Ok(()) => (
                        Disposition::LeftToPlane,
                        format!("solid plane on {}: left out of the routing job; the refilled plane connects every pad that has a way down", solid.join(", ")),
                    ),
                    Err(why) => (Disposition::KeptForPartialPlane, format!("kept in the routing job: {why}")),
                }
            } else if layers.iter().any(|l| is_inner(l) && mixed(l)) {
                (
                    Disposition::KeptForMixedPlane,
                    "kept in the routing job: its inner pours are on mixed layers, which the router crosses, so its own traces must connect its pads".to_string(),
                )
            } else {
                (Disposition::KeptNoInnerPlane, "kept in the routing job: it has no inner plane layer".to_string())
            };
            solid_all.extend(solid.iter().cloned());
            nets.insert(net.clone(), PlaneNet { net, layers, solid_layers: solid, why, disposition, disposition_reason });
        }
        Self { nets, solid_layers: solid_all, layer_kinds }
    }

    pub(crate) fn is_plane(&self, net: &str) -> bool {
        self.nets.contains_key(net)
    }

    /// Plane nets the routing export leaves out of the job.
    pub(crate) fn left_to_planes(&self) -> Vec<String> {
        self.with(Disposition::LeftToPlane)
    }

    pub(crate) fn with(&self, disposition: Disposition) -> Vec<String> {
        self.nets.values().filter(|n| n.disposition == disposition).map(|n| n.net.clone()).collect()
    }

    /// A plane net the export leaves to its plane: its airwires are fan-out
    /// work, not routing demand.
    pub(crate) fn not_demand(&self, net: &str) -> bool {
        self.nets.get(net).is_some_and(|n| n.disposition == Disposition::LeftToPlane)
    }

    /// Plane nets `fanout_to_plane` drops vias for by default: those with an
    /// inner plane layer.
    pub(crate) fn fanout_nets(&self) -> Vec<String> {
        self.nets.values().filter(|n| n.layers.iter().any(|l| is_inner(l))).map(|n| n.net.clone()).collect()
    }

    /// Solid plane layers the stack-up types `signal` (KiCad's default): the
    /// export types them `power`; the pre-check reads them both ways.
    pub(crate) fn signal_typed_solid_layers(&self) -> BTreeSet<String> {
        self.solid_layers.iter().filter(|l| self.layer_kinds.get(*l).is_some_and(|k| k != "power")).cloned().collect()
    }

    pub(crate) fn json(&self) -> Value {
        json!(self.nets.values().map(|n| json!({
            "net": n.net,
            "plane_layers": n.layers,
            "why": n.why,
            "disposition": n.disposition,
            "disposition_reason": n.disposition_reason,
        })).collect::<Vec<_>>())
    }
}

/// Whether the filled copper of `net` on its solid plane layers joins every
/// via and every through-hole pad of the net into one connected piece; the
/// error says what does not.
///
/// A net leaves the routing job only because its plane joins all its
/// fan-out vias. A partial pour (a +5V island on a layer that is mostly
/// ground) joins only the vias inside it. The pour is read by its
/// `filled_polygon`s, so clearances, voids and islands count; a pour with no
/// fill in the file keeps the net in the job (refill, then export). Pieces
/// are joined when they touch on one layer, or when one drop (a via within
/// its layer span, a through-hole pad on every layer) reaches both; every
/// drop must then reach the same joined piece. (Moved from
/// `specctra::native`, Pass 17.)
pub(crate) fn fill_joins_every_drop(board: &SexpNode, net: &str, solid: &[String]) -> Result<(), String> {
    use crate::tools::fanout::polygon_distance;
    let solid_layer = |layer: &str| solid.iter().any(|s| s == layer);
    // Stack order by name: F.Cu, In1.Cu … InN.Cu, B.Cu.
    let order = |layer: &str| -> Option<u32> {
        match layer {
            "F.Cu" => Some(0),
            "B.Cu" => Some(u32::MAX),
            _ => layer.strip_prefix("In")?.strip_suffix(".Cu")?.parse().ok(),
        }
    };
    let table = konnect_sexp::board::net_table(board);
    let mut zone_nodes: Vec<&SexpNode> = board.find_all("zone");
    for footprint in konnect_sexp::board::footprints(board) {
        zone_nodes.extend(footprint.find_all("zone"));
    }
    let mut fills: Vec<(String, Vec<(f64, f64)>)> = Vec::new();
    let mut unfilled: Vec<String> = Vec::new();
    for zone in zone_nodes {
        if zone.find("keepout").is_some() || table.item_net(zone).as_deref() != Some(net) {
            continue;
        }
        let layers: Vec<&str> = ["layers", "layer"]
            .iter()
            .filter_map(|tag| zone.find(tag))
            .flat_map(|n| n.children().unwrap_or_default().iter().skip(1).filter_map(SexpNode::as_str))
            .collect();
        // `*.Cu` (every copper layer) reaches the solid layers too.
        let Some(first) = solid.iter().find(|s| layers.iter().any(|l| l == s || *l == "*.Cu")) else { continue };
        let mut found = false;
        for fill in zone.find_all("filled_polygon") {
            if let Some(layer) = fill.find_str("layer").filter(|l| solid_layer(l)) {
                let points: Vec<(f64, f64)> = fill
                    .find("pts")
                    .map(|pts| pts.find_all("xy").iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect())
                    .unwrap_or_default();
                if points.len() >= 3 {
                    fills.push((layer.to_string(), points));
                    found = true;
                }
            }
        }
        if !found {
            unfilled.push(first.to_string());
        }
    }
    if !unfilled.is_empty() {
        return Err(format!("its zone on {} has no fill in the file: refill zones, then export again", unfilled.join(", ")));
    }
    if fills.is_empty() {
        return Err("it has no filled copper on its solid plane layers".to_string());
    }
    let mut parent: Vec<usize> = (0..fills.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let join = |parent: &mut Vec<usize>, a: usize, b: usize| {
        let (ra, rb) = (root(parent, a), root(parent, b));
        parent[ra] = rb;
    };
    for a in 0..fills.len() {
        for b in a + 1..fills.len() {
            if fills[a].0 == fills[b].0 && polygon_distance(&fills[a].1, &fills[b].1) <= 1e-6 {
                join(&mut parent, a, b);
            }
        }
    }
    let mut drops: Vec<(String, Vec<usize>)> = Vec::new();
    for via in konnect_sexp::board::vias(board).items.iter().filter(|v| v.net.as_deref() == Some(net)) {
        let span: Vec<u32> = via.layers.iter().filter_map(|l| order(l)).collect();
        let (lo, hi) = (span.iter().min().copied().unwrap_or(1), span.iter().max().copied().unwrap_or(0));
        let p = (via.x, via.y);
        drops.push((
            format!("via at ({:.3}, {:.3})", via.x, via.y),
            fills
                .iter()
                .enumerate()
                .filter(|(_, (layer, f))| order(layer).is_some_and(|i| i >= lo && i <= hi) && polygon_distance(&[p, p, p], f) <= via.size / 2.0 + 1e-6)
                .map(|(k, _)| k)
                .collect(),
        ));
    }
    for pad in crate::tools::fanout::copper_pads(board).iter().filter(|pad| !pad.smd && pad.net.as_deref() == Some(net)) {
        drops.push((
            format!("through-hole pad {}.{}", pad.reference, pad.number),
            fills.iter().enumerate().filter(|(_, (_, f))| polygon_distance(&pad.outline, f) <= 0.01).map(|(k, _)| k).collect(),
        ));
    }
    let off: Vec<&String> = drops.iter().filter(|(_, t)| t.is_empty()).map(|(what, _)| what).collect();
    if !off.is_empty() {
        return Err(format!(
            "its fill on {} does not reach {} of its drops ({}{}): a partial pour, so the plane alone would leave them unjoined",
            solid.join(", "),
            off.len(),
            off.iter().take(4).map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
            if off.len() > 4 { ", …" } else { "" }
        ));
    }
    for (_, touched) in &drops {
        for pair in touched.windows(2) {
            join(&mut parent, pair[0], pair[1]);
        }
    }
    let roots: BTreeSet<usize> = drops.iter().map(|(_, touched)| root(&mut parent, touched[0])).collect();
    if roots.len() > 1 {
        return Err(format!("its fill on {} is in {} pieces that no drop joins: a partial pour", solid.join(", "), roots.len()));
    }
    Ok(())
}

// ─── Per pad ────────────────────────────────────────────────────────────────

/// Where one SMD pad of a plane net stands, from the `plane_connection`
/// judge.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PlanePad {
    /// `REF.PAD`; `pad_uuid` and `at` tell same-numbered pads apart.
    pub pad: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pad_uuid: Option<String>,
    pub at: Value,
    pub net: String,
    /// `connected` (passes), `fails_rule` (joined to the plane, but against
    /// the own-via rule: a daisy chain, a long stub, a forbidden shared via),
    /// `unconnected` (no way down to the plane at all), `unverified` or
    /// `excepted` (an intent exception).
    pub state: &'static str,
    /// The judge's connection kind and status.
    pub connection: String,
    pub judge: String,
    pub detail: String,
}

impl PlanePad {
    fn from_verdict(v: &PlaneVerdict) -> Self {
        let connection = v.measured["connection"].as_str().unwrap_or("").to_string();
        let state = if v.status.starts_with("excepted") || connection == "excepted" {
            "excepted"
        } else if matches!(connection.as_str(), "none" | "no_via" | "pour_island") {
            "unconnected"
        } else if v.status == "pass" {
            "connected"
        } else if v.status == "fail" {
            "fails_rule"
        } else {
            "unverified"
        };
        let uuid = v.measured["pad_uuid"].as_str().map(str::to_string);
        Self { pad: v.pad.clone(), pad_uuid: uuid, at: v.measured["at"].clone(), net: v.net.clone(), state, connection, judge: v.status.clone(), detail: v.detail.clone() }
    }
}

/// The plane nets and every judged pad on them.
#[derive(Debug, Clone, Default)]
pub(crate) struct PlaneStatus {
    pub nets: PlaneNets,
    pub pads: Vec<PlanePad>,
}

impl PlaneStatus {
    /// Classify the nets and run the `plane_connection` judge, as
    /// `check_design_intent` runs it.
    pub(crate) fn read(tree: &SexpNode, intent: &DesignIntent) -> Self {
        let verdicts = crate::tools::design_intent::plane_verdicts(tree, intent);
        Self::from_verdicts(PlaneNets::read(tree, intent), &verdicts)
    }

    pub(crate) fn from_verdicts(nets: PlaneNets, verdicts: &[PlaneVerdict]) -> Self {
        let pads = verdicts.iter().filter(|v| nets.is_plane(&v.net)).map(PlanePad::from_verdict).collect();
        Self { nets, pads }
    }

    /// Pads of nets the export leaves to their planes that have no way down:
    /// nothing routes them, so they stay open until they are fanned out.
    pub(crate) fn unconnected_left_to_planes(&self) -> Vec<&PlanePad> {
        self.pads.iter().filter(|p| p.state == "unconnected" && self.nets.not_demand(&p.net)).collect()
    }

    /// Pads on `nets` (all plane nets when `None`) in `state`.
    pub(crate) fn in_state<'a>(&'a self, state: &str, nets: Option<&'a [String]>) -> Vec<&'a PlanePad> {
        self.pads.iter().filter(|p| p.state == state && nets.is_none_or(|n| n.contains(&p.net))).collect()
    }

    /// Counts by state, per net.
    pub(crate) fn counts(&self) -> BTreeMap<String, BTreeMap<&'static str, usize>> {
        let mut out: BTreeMap<String, BTreeMap<&'static str, usize>> = BTreeMap::new();
        for p in &self.pads {
            *out.entry(p.net.clone()).or_default().entry(p.state).or_default() += 1;
        }
        out
    }

    /// Plane nets with their disposition and pad counts, and the pads that
    /// need action (`unconnected` on nets left to planes, `fails_rule`),
    /// for the tools' responses.
    pub(crate) fn json(&self) -> Value {
        let counts = self.counts();
        let nets: Vec<Value> = self
            .nets
            .nets
            .values()
            .map(|n| {
                json!({
                    "net": n.net,
                    "plane_layers": n.layers,
                    "why": n.why,
                    "disposition": n.disposition,
                    "disposition_reason": n.disposition_reason,
                    "pads": counts.get(&n.net).cloned().unwrap_or_default(),
                })
            })
            .collect();
        json!({
            "definition": "plane_status (Pass 26): the one rule fanout_to_plane, check_routability, check_design_intent, rip_up_nets and export_specctra_dsn share",
            "nets": nets,
            "unconnected_pads": self.unconnected_left_to_planes(),
            "fails_rule_pads": self.in_state("fails_rule", None),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board(layer_kind: &str, zones: &str, extra: &str) -> SexpNode {
        let text = format!(
            "(kicad_pcb (version 20241229) (generator \"pcbnew\")\n\
             (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" {layer_kind}) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))\n\
             (net 0 \"\") (net 1 \"GND\") (net 2 \"+5V\") (net 3 \"SIG\")\n\
             (gr_rect (start 0 0) (end 40 20) (layer \"Edge.Cuts\"))\n\
             {zones}\n{extra})"
        );
        konnect_sexp::parse_sexp(&text).unwrap()
    }

    fn zone(net: &str, layer: &str, (x0, y0, x1, y1): (f64, f64, f64, f64), filled: bool) -> String {
        let pts = format!("(pts (xy {x0} {y0}) (xy {x1} {y0}) (xy {x1} {y1}) (xy {x0} {y1}))");
        let fill = if filled { format!("(filled_polygon (layer \"{layer}\") {pts})") } else { String::new() };
        format!("(zone (net \"{net}\") (layer \"{layer}\") (uuid \"z-{net}-{layer}\") (polygon {pts}) {fill})")
    }

    #[test]
    fn a_small_zone_on_a_power_layer_is_a_plane_but_not_on_a_signal_layer() {
        let small = zone("+5V", "In1.Cu", (1.0, 1.0, 6.0, 6.0), true);
        let p = PlaneNets::read(&board("power", &small, ""), &DesignIntent::default());
        assert!(p.is_plane("+5V"), "power-typed: {:?}", p.nets);
        assert_eq!(p.solid_layers, BTreeSet::from(["In1.Cu".to_string()]));
        let s = PlaneNets::read(&board("signal", &small, ""), &DesignIntent::default());
        assert!(!s.is_plane("+5V"), "a local pour on a signal layer is not a plane");
        assert!(s.solid_layers.is_empty());
    }

    #[test]
    fn coverage_makes_a_signal_typed_inner_pour_a_solid_plane_and_an_outer_pour_alone_is_not_a_plane_net() {
        let zones = format!("{}{}", zone("GND", "In1.Cu", (0.0, 0.0, 40.0, 20.0), true), zone("SIG", "F.Cu", (0.0, 0.0, 40.0, 20.0), true));
        let p = PlaneNets::read(&board("signal", &zones, ""), &DesignIntent::default());
        assert_eq!(p.nets["GND"].disposition, Disposition::LeftToPlane);
        assert_eq!(p.signal_typed_solid_layers(), BTreeSet::from(["In1.Cu".to_string()]));
        assert!(!p.is_plane("SIG"), "an outer pour alone is not a plane net: {:?}", p.nets.get("SIG"));
    }

    #[test]
    fn dispositions_mixed_partial_unfilled_and_outer_role_plane() {
        let mixed = PlaneNets::read(&board("mixed", &zone("GND", "In1.Cu", (0.0, 0.0, 40.0, 20.0), true), ""), &DesignIntent::default());
        assert_eq!(mixed.nets["GND"].disposition, Disposition::KeptForMixedPlane);
        assert!(mixed.solid_layers.is_empty());
        let unfilled = PlaneNets::read(&board("power", &zone("GND", "In1.Cu", (0.0, 0.0, 40.0, 20.0), false), ""), &DesignIntent::default());
        assert_eq!(unfilled.nets["GND"].disposition, Disposition::KeptForPartialPlane);
        assert!(unfilled.nets["GND"].disposition_reason.contains("no fill"), "{}", unfilled.nets["GND"].disposition_reason);
        let via = "(via (at 35 15) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\") (uuid \"v1\"))";
        let partial = PlaneNets::read(&board("power", &zone("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0), true), via), &DesignIntent::default());
        assert_eq!(partial.nets["GND"].disposition, Disposition::KeptForPartialPlane);
        assert!(partial.nets["GND"].disposition_reason.contains("via at (35.000, 15.000)"), "{}", partial.nets["GND"].disposition_reason);
        let mut intent = DesignIntent::default();
        intent.nets.insert("SIG".into(), serde_json::from_value(json!({"role": "plane"})).unwrap());
        let outer = PlaneNets::read(&board("power", &zone("SIG", "B.Cu", (0.0, 0.0, 5.0, 5.0), true), ""), &intent);
        assert_eq!(outer.nets["SIG"].disposition, Disposition::KeptNoInnerPlane);
        assert!(outer.fanout_nets().is_empty());
    }
}
