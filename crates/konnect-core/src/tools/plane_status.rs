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
//! **Plane layers of a net** (one rule; Pass 26 review M-D):
//! - the intent's `plane_layers` for the net, when it names any;
//! - else every inner layer typed `power` that holds a zone of the net: the
//!   type is the designer's statement, and KiCad's own Specctra export
//!   writes such a layer `(type power)`, a plane the router never routes on
//!   (`kicad-10-0-8-specctra-export`, `LT_POWER: layerType = T_power`;
//!   `freerouting-2-3-0-structure-java`). Each rail of a split power layer
//!   is a plane of its net, small or not;
//! - and every layer where the net's zone copper (fill, else outline) covers
//!   [`PLANE_MIN_COVERAGE`] of the board's outline box (Konnect judgement,
//!   labelled in `why`; two floods of a split signal-typed layer are both
//!   planes);
//! - a pour that is a plane only by its power-typed layer (a local island) is
//!   a plane net only if it can serve the net's pads, each within the
//!   `plane_connection` connecting-trace limit of its fill (the intent's
//!   `max_plane_stub_mm`, else the stack-up default); otherwise the net is
//!   `kept_partial_plane`: routed, its pour kept (Pass 26 re-review Q4);
//! - else, for an intent role `plane` net, every layer it has a zone on.
//!
//! A net is a **plane net** when it has a plane layer that is an inner layer,
//! or the intent gives it the role `plane`.
//!
//! **What the export does with it** ([`Disposition`]): a plane net with a
//! plane layer that is inner and not `mixed` (a *solid* plane: the DSN types
//! it `power`, Freerouting never routes there,
//! `freerouting-2-3-0-structure-java`) always leaves the routing job
//! (`left_to_plane`). What its plane does not reach is reported, never routed
//! as traces: SMD pads with no way down (the judge), and vias or
//! through-hole pads the fill does not reach directly or through the net's
//! own tracks (`off_plane`), each an action item. A routed daisy chain would
//! break the own-via rule (UG483 p.30 one land to one via,
//! `xilinx-ug483-7series-pcb`; LearnEMC "never use traces",
//! `learnemc-decoupling-widely-spaced-planes`). Before Pass 26 one shield
//! pin off the fill (eth_board J2.SH) put the whole of GND back in the job.
//! A plane net whose inner pours are all on `mixed` layers, or that has no
//! inner plane at all, stays in the job, and its airwires are routing demand.

use crate::tools::design_intent::{DesignIntent, PlaneVerdict};
use konnect_sexp::SexpNode;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// On a layer not typed `power`, a zone layer is a plane of its net when
/// its copper covers at least this share of the board's outline box (and,
/// inner, is the layer's largest pour). Konnect judgement (Pass 18: a
/// regulator's local pour is not a plane); no source in the doc DB gives a
/// number, so every reason that uses it says so.
pub(crate) const PLANE_MIN_COVERAGE: f64 = 0.25;

/// What the routing export does with a plane net.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    /// Out of the routing job: the refilled solid plane connects every pad
    /// with a way down. Pads without one, and drops the fill misses, stay
    /// unconnected and are reported.
    LeftToPlane,
    /// In the job: every inner pour of the net is on a `mixed` layer, which
    /// the router crosses, so its own traces must connect its pads.
    KeptForMixedPlane,
    /// In the job: no inner plane layer (an intent `plane` net poured only on
    /// an outer layer).
    KeptNoInnerPlane,
    /// Not a plane net: a local island on a power-typed layer that cannot
    /// serve the net's pads. Routed as an ordinary net; its pour is kept. In
    /// [`PlaneNets::partial`], never in [`PlaneNets::nets`].
    KeptPartialPlane,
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
    /// Vias and through-hole pads of the net that its solid plane's fill
    /// does not reach, directly or through the net's own tracks.
    pub off_plane: Vec<OffPlaneDrop>,
    /// Why the fill could not be checked, or is split (no fill in the file;
    /// pieces no drop joins).
    pub fill_note: Option<String>,
    /// The same as an action (Pass 26 review H-A): `refill_zones` or
    /// `join_plane_pieces`.
    pub fill_issue: Option<FillIssue>,
}

/// A solid plane that does not join its own drops: an open no autoroute
/// makes, since the export leaves the net to the plane.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct FillIssue {
    /// `refill_zones` (no fill in the file) or `join_plane_pieces`.
    pub action: &'static str,
    pub detail: String,
    /// For a split plane: the pieces that carry drops, largest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pieces: Vec<PlanePiece>,
}

/// A via or through-hole pad of a plane net that its plane does not reach.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OffPlaneDrop {
    /// `via` or `through_hole_pad`.
    pub kind: &'static str,
    /// `REF.PAD` for a pad.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pad: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pad_uuid: Option<String>,
    pub at: [f64; 2],
}

/// The board's plane nets.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PlaneNets {
    pub nets: BTreeMap<String, PlaneNet>,
    /// Power-layer islands that cannot serve their net's pads
    /// (`kept_partial_plane`): reported, otherwise ordinary routed nets.
    pub partial: BTreeMap<String, PlaneNet>,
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
    pads: &[crate::tools::fanout::CopperPad],
    default_reach_mm: f64,
) -> PlaneLayers {
    let mut out = PlaneLayers::default();
    let area_of = |z: &crate::tools::design_intent::ZoneLayers, l: &str| z.copper(l).iter().map(|p| crate::tools::design_intent::polygon_area(p)).sum::<f64>();
    for (net, z) in zones {
        let zone_layers: Vec<&String> = z.layers().filter(|l| l.ends_with(".Cu")).collect();
        let role_plane = intent.nets.get(net).is_some_and(|n| n.role == "plane");
        let declared = intent.nets.get(net).map(|n| n.plane_layers.clone()).unwrap_or_default();
        let covers = |l: &str| board_area.is_none_or(|a| area_of(z, l) >= PLANE_MIN_COVERAGE * a);
        let (layers, why, by_type_only): (Vec<String>, String, bool) = if !declared.is_empty() {
            let l: Vec<String> = declared.into_iter().filter(|l| zone_layers.contains(&l)).collect();
            let why = format!("intent plane_layers {l:?}");
            (l, why, false)
        } else {
            let mut reasons = Vec::new();
            let mut any_coverage = false;
            let covering: Vec<String> = zone_layers
                .iter()
                .filter(|l| {
                    if covers(l) {
                        any_coverage = true;
                        let typed_power = layer_kinds.get(l.as_str()).is_some_and(|k| k == "power");
                        reasons.push(match board_area {
                            Some(a) => format!(
                                "pour on {l} covers {:.0} % of the board (Konnect judgement: at least {:.0} %{})",
                                100.0 * area_of(z, l) / a,
                                PLANE_MIN_COVERAGE * 100.0,
                                if typed_power || !is_inner(l) { "" } else { "; set the layer type to power to declare it a plane" }
                            ),
                            None => format!("pour on {l} (the board has no outline to measure coverage against)"),
                        });
                        return true;
                    }
                    if is_inner(l) && layer_kinds.get(l.as_str()).is_some_and(|k| k == "power") {
                        reasons.push(format!("zone on {l}, a power-typed layer (KiCad exports it as a plane; the designer's statement)"));
                        return true;
                    }
                    false
                })
                .map(|l| l.to_string())
                .collect();
            if covering.is_empty() && role_plane {
                (zone_layers.iter().map(|l| l.to_string()).collect(), "intent role plane".to_string(), false)
            } else {
                (covering, reasons.join("; "), !any_coverage && !role_plane)
            }
        };
        if layers.is_empty() || !(layers.iter().any(|l| is_inner(l)) || role_plane) {
            continue;
        }
        // A pour that is a plane only by its layer's type (a local island
        // on a power layer) is a plane net only when it can serve the net's
        // pads: each within reach of its fill. Otherwise the net is routed
        // and the pour stays as it is (Pass 26 re-review, Q4).
        if by_type_only {
            let fills: Vec<&Vec<(f64, f64)>> = layers.iter().filter(|l| is_inner(l)).flat_map(|l| z.copper(l).iter()).collect();
            let net_pads: Vec<&crate::tools::fanout::CopperPad> = pads.iter().filter(|p| p.net.as_deref() == Some(net.as_str())).collect();
            // The judge's connecting-trace limit for the net: the intent's
            // (per net, then board-wide), else the stack-up default.
            let reach = intent.nets.get(net).and_then(|n| n.max_plane_stub_mm).or(intent.max_plane_stub_mm).unwrap_or(default_reach_mm);
            let unserved: Vec<String> = net_pads
                .iter()
                .filter(|p| !fills.iter().any(|f| crate::tools::fanout::point_in_polygon(p.center, f) || crate::tools::fanout::outlines_meet(&p.outline, f, reach)))
                .map(|p| format!("{}.{}", p.reference, p.number))
                .collect();
            if !unserved.is_empty() {
                let reason = format!(
                    "its pour on {} is a local island (under {:.0} % of the board) that serves {} of its {} pads (within {reach} mm, the plane_connection limit); the others ({}{}) need routing, so the net stays in the routing job and its pour stays as it is",
                    layers.iter().filter(|l| is_inner(l)).cloned().collect::<Vec<_>>().join(", "),
                    PLANE_MIN_COVERAGE * 100.0,
                    net_pads.len() - unserved.len(),
                    net_pads.len(),
                    unserved.iter().take(6).cloned().collect::<Vec<_>>().join(", "),
                    if unserved.len() > 6 { ", …" } else { "" }
                );
                out.partial.insert(net.clone(), (layers, why, reason));
                continue;
            }
        }
        out.planes.insert(net.clone(), (layers, why));
    }
    out
}


/// Plane layers per net, and the power-layer islands that are not planes.
#[derive(Debug, Default)]
pub(crate) struct PlaneLayers {
    /// Plane nets: (plane layers, why).
    pub planes: BTreeMap<String, (Vec<String>, String)>,
    /// Nets with a pour on a power-typed layer that cannot serve their pads:
    /// (the pour's layers, why it looked like a plane, why it is not).
    pub partial: BTreeMap<String, (Vec<String>, String, String)>,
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
        let pads = crate::tools::fanout::copper_pads(tree);
        // The judge's default limit on this stack-up (the reference planes
        // for its line model: inner layers holding a net zone).
        let stack = crate::tools::layer_stack::LayerStack::for_board(tree, intent.stackup());
        let refs: BTreeSet<String> = zones.iter().flat_map(|(_, z)| z.layers().filter(|l| is_inner(l)).cloned().collect::<Vec<_>>()).collect();
        let (default_reach, _) = crate::tools::design_intent::plane_stub_limit(&stack, &refs);
        let found = plane_layers_by_net(&zones, intent, area, &layer_kinds, &pads, default_reach);
        let partial: BTreeMap<String, PlaneNet> = found
            .partial
            .into_iter()
            .map(|(net, (layers, why, reason))| {
                let plane = PlaneNet {
                    net: net.clone(),
                    solid_layers: Vec::new(),
                    layers,
                    why,
                    disposition: Disposition::KeptPartialPlane,
                    disposition_reason: format!("kept in the routing job as an ordinary net: {reason}"),
                    off_plane: Vec::new(),
                    fill_note: None,
                    fill_issue: None,
                };
                (net, plane)
            })
            .collect();
        for (net, (layers, why)) in found.planes {
            let mixed = |l: &str| layer_kinds.get(l).is_some_and(|k| k == "mixed");
            let solid: Vec<String> = layers.iter().filter(|l| is_inner(l) && !mixed(l)).cloned().collect();
            let (mut off_plane, mut fill_note, mut fill_issue) = (Vec::new(), None, None);
            let (disposition, disposition_reason) = if !solid.is_empty() {
                let reach = plane_reach(tree, &net, &solid);
                let mut reason = format!("solid plane on {}: left out of the routing job; the refilled plane connects every pad that has a way down", solid.join(", "));
                if !reach.off.is_empty() {
                    reason.push_str(&format!(
                        "; its fill does not reach {} via(s)/through-hole pad(s) ({}): connect them to the plane",
                        reach.off.len(),
                        reach.off.iter().take(4).map(|d| d.pad.clone().unwrap_or_else(|| format!("via at ({:.3}, {:.3})", d.at[0], d.at[1]))).collect::<Vec<_>>().join(", ")
                    ));
                }
                if let Some(note) = &reach.note {
                    reason.push_str(&format!("; {note}"));
                }
                fill_issue = reach.note.as_ref().map(|note| FillIssue {
                    action: if reach.unfilled { "refill_zones" } else { "join_plane_pieces" },
                    detail: if reach.unfilled {
                        format!("{net}: {note}")
                    } else {
                        format!("{net}: {note}; join them (a stitching track or via path between the pieces on another layer, or remove the keep-out or void that splits the pour), then refill")
                    },
                    pieces: reach.pieces.clone(),
                });
                (off_plane, fill_note) = (reach.off, reach.note);
                (Disposition::LeftToPlane, reason)
            } else if layers.iter().any(|l| is_inner(l) && mixed(l)) {
                (
                    Disposition::KeptForMixedPlane,
                    "kept in the routing job: its inner pours are on mixed layers, which the router crosses, so its own traces must connect its pads".to_string(),
                )
            } else {
                (Disposition::KeptNoInnerPlane, "kept in the routing job: it has no inner plane layer".to_string())
            };
            solid_all.extend(solid.iter().cloned());
            nets.insert(net.clone(), PlaneNet { net, layers, solid_layers: solid, why, disposition, disposition_reason, off_plane, fill_note, fill_issue });
        }
        Self { nets, partial, solid_layers: solid_all, layer_kinds }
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
        json!(self.nets.values().chain(self.partial.values()).map(|n| json!({
            "net": n.net,
            "plane_layers": n.layers,
            "why": n.why,
            "disposition": n.disposition,
            "disposition_reason": n.disposition_reason,
            "off_plane": n.off_plane,
            "fill_note": n.fill_note,
            "fill_issue": n.fill_issue,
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
/// drop must then reach the same joined piece, directly or through the net's
/// own tracks and SMD pads (Pass 26: a shield pin tracked to a plane via is
/// joined; the eth_board's J2 shield kept GND in the job). (Moved from
/// `specctra::native`, Pass 17.)
#[cfg(test)]
pub(crate) fn fill_joins_every_drop(board: &SexpNode, net: &str, solid: &[String]) -> Result<(), String> {
    let reach = plane_reach(board, net, solid);
    match (reach.note, reach.off.is_empty()) {
        (None, true) => Ok(()),
        (Some(note), _) => Err(note),
        (None, false) => Err(format!(
            "its fill on {} does not reach {} of its drops, directly or through the net's tracks ({}{}): a partial pour, so the plane alone would leave them unjoined",
            solid.join(", "),
            reach.off.len(),
            reach.off.iter().take(4).map(|d| d.pad.as_ref().map(|p| format!("through-hole pad {p}")).unwrap_or_else(|| format!("via at ({:.3}, {:.3})", d.at[0], d.at[1]))).collect::<Vec<_>>().join(", "),
            if reach.off.len() > 4 { ", …" } else { "" }
        )),
    }
}

/// What a plane net's solid fill reaches.
pub(crate) struct Reach {
    /// Drops it does not reach, directly or through the net's tracks.
    pub off: Vec<OffPlaneDrop>,
    /// No fill to check, or a fill in pieces no drop joins.
    pub note: Option<String>,
    /// The zone has no fill in the file.
    pub unfilled: bool,
    /// A split fill: the pieces that carry drops, largest first.
    pub pieces: Vec<PlanePiece>,
}

/// The drops (vias, through-hole pads) the solid fill of `net` does not
/// reach; see [`fill_joins_every_drop`].
pub(crate) fn plane_reach(board: &SexpNode, net: &str, solid: &[String]) -> Reach {
    use crate::tools::fanout::outlines_meet;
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
        return Reach { off: Vec::new(), note: Some(format!("its zone on {} has no fill in the file: refill zones, then check again", unfilled.join(", "))), unfilled: true, pieces: Vec::new() };
    }
    if fills.is_empty() {
        return Reach { off: Vec::new(), note: Some("it has no filled copper on its solid plane layers".to_string()), unfilled: true, pieces: Vec::new() };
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
            if fills[a].0 == fills[b].0 && outlines_meet(&fills[a].1, &fills[b].1, 1e-6) {
                join(&mut parent, a, b);
            }
        }
    }
    // Drops (vias, through-hole pads) and the net's own tracks and SMD pads:
    // a drop off the fill still joins the plane when the net's copper
    // carries it to a drop on the fill (a shield pin tracked to a via).
    struct Drop {
        what: Option<OffPlaneDrop>,
        fills: Vec<usize>,
        at: Vec<(f64, f64)>,
        reach: f64,
        layers: Option<Vec<String>>,
    }
    let mut drops: Vec<Drop> = Vec::new();
    for via in konnect_sexp::board::vias(board).items.iter().filter(|v| v.net.as_deref() == Some(net)) {
        let span: Vec<u32> = via.layers.iter().filter_map(|l| order(l)).collect();
        let (lo, hi) = (span.iter().min().copied().unwrap_or(1), span.iter().max().copied().unwrap_or(0));
        let p = (via.x, via.y);
        drops.push(Drop {
            what: Some(OffPlaneDrop { kind: "via", pad: None, pad_uuid: None, at: [via.x, via.y] }),
            fills: fills
                .iter()
                .enumerate()
                .filter(|(_, (layer, f))| order(layer).is_some_and(|i| i >= lo && i <= hi) && outlines_meet(&[p, p, p], f, via.size / 2.0 + 1e-6))
                .map(|(k, _)| k)
                .collect(),
            at: vec![p, p, p],
            reach: via.size / 2.0,
            layers: None,
        });
    }
    let pads = crate::tools::fanout::copper_pads(board);
    for pad in pads.iter().filter(|pad| !pad.smd && pad.net.as_deref() == Some(net)) {
        drops.push(Drop {
            what: Some(OffPlaneDrop {
                kind: "through_hole_pad",
                pad: Some(format!("{}.{}", pad.reference, pad.number)),
                pad_uuid: pad.uuid.clone(),
                at: [(pad.center.0 * 1000.0).round() / 1000.0, (pad.center.1 * 1000.0).round() / 1000.0],
            }),
            fills: fills.iter().enumerate().filter(|(_, (_, f))| outlines_meet(&pad.outline, f, 0.01)).map(|(k, _)| k).collect(),
            at: pad.outline.clone(),
            reach: 0.0,
            layers: None,
        });
    }
    let n_drops = drops.len();
    // Connectors: the net's SMD pads (on their layer) and tracks.
    for pad in pads.iter().filter(|pad| pad.smd && pad.net.as_deref() == Some(net)) {
        drops.push(Drop { what: None, fills: Vec::new(), at: pad.outline.clone(), reach: 0.0, layers: Some(vec![pad.layer.to_string()]) });
    }
    // The net's tracks and arcs (arcs sampled) as segments.
    struct Seg {
        a: (f64, f64),
        b: (f64, f64),
        width: f64,
        layer: String,
    }
    let mut tracks: Vec<Seg> = konnect_sexp::board::tracks(board)
        .items
        .into_iter()
        .filter(|t| t.net.as_deref() == Some(net))
        .map(|t| Seg { a: (t.x1, t.y1), b: (t.x2, t.y2), width: t.width, layer: t.layer })
        .collect();
    for arc in board.find_all("arc") {
        if table.item_net(arc).as_deref() != Some(net) {
            continue;
        }
        let point = |tag: &str| arc.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
        let (Some(st), Some(mid), Some(en)) = (point("start"), point("mid"), point("end")) else { continue };
        let width = arc.find_f64("width").unwrap_or(0.2);
        let layer = arc.find_str("layer").unwrap_or("").to_string();
        for w in crate::tools::fanout::sample_arc(st, mid, en, 8).windows(2) {
            tracks.push(Seg { a: w[0], b: w[1], width, layer: layer.clone() });
        }
    }
    let seg_distance = |p: (f64, f64), a: (f64, f64), b: (f64, f64)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        let t = if len2 == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0) };
        (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
    };
    let base = fills.len();
    let node_count = base + drops.len() + tracks.len();
    parent.resize(node_count, 0);
    for (i, p) in parent.iter_mut().enumerate().skip(base) {
        *p = i;
    }
    for (d, drop) in drops.iter().enumerate() {
        for &f in &drop.fills {
            join(&mut parent, base + d, f);
        }
    }
    let track_node = |t: usize| base + drops.len() + t;
    for (t, track) in tracks.iter().enumerate() {
        let ends = [track.a, track.b];
        let half = track.width / 2.0;
        for (d, drop) in drops.iter().enumerate() {
            if drop.layers.as_ref().is_some_and(|ls| !ls.contains(&track.layer)) {
                continue;
            }
            if ends.iter().any(|&e| outlines_meet(&[e, e, e], &drop.at, drop.reach + half + 1e-3)) {
                join(&mut parent, track_node(t), base + d);
            }
        }
        for (u, other) in tracks.iter().enumerate().skip(t + 1) {
            if other.layer != track.layer {
                continue;
            }
            // End to end, or an end on the other's body (a T-junction).
            let reach = half + other.width / 2.0 + 1e-3;
            let touches = ends.iter().any(|&e| seg_distance(e, other.a, other.b) <= reach)
                || [other.a, other.b].iter().any(|&e| seg_distance(e, track.a, track.b) <= reach);
            if touches {
                join(&mut parent, track_node(t), track_node(u));
            }
        }
    }
    let fill_roots: BTreeSet<usize> = (0..base).map(|k| root(&mut parent, k)).collect();
    let off: Vec<OffPlaneDrop> = (0..n_drops).filter(|&d| !fill_roots.contains(&root(&mut parent, base + d))).filter_map(|d| drops[d].what.clone()).collect();
    let on: Vec<usize> = (0..n_drops).filter(|&d| fill_roots.contains(&root(&mut parent, base + d))).collect();
    let roots: BTreeSet<usize> = on.iter().map(|&d| root(&mut parent, base + d)).collect();
    let note = (roots.len() > 1).then(|| format!("its fill on {} is in {} pieces that no drop or track joins: the plane alone leaves them apart", solid.join(", "), roots.len()));
    // One representative point per piece that carries drops, largest first.
    let mut piece_drops: BTreeMap<usize, (usize, (f64, f64))> = BTreeMap::new();
    for &d in &on {
        let r = root(&mut parent, base + d);
        let at = drops[d].what.as_ref().map(|w| (w.at[0], w.at[1])).unwrap_or((0.0, 0.0));
        piece_drops.entry(r).or_insert((0, at)).0 += 1;
    }
    let mut pieces: Vec<(usize, (f64, f64))> = piece_drops.into_values().collect();
    pieces.sort_by(|a, b| b.0.cmp(&a.0));
    let pieces = if roots.len() > 1 { pieces.into_iter().map(|(n, at)| PlanePiece { drops: n, at: [round3(at.0), round3(at.1)] }).collect() } else { Vec::new() };
    Reach { off, note, unfilled: false, pieces }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0 + 0.0
}

/// A piece of a split plane: how many drops land on it, and one of them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PlanePiece {
    pub drops: usize,
    pub at: [f64; 2],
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
    /// `unconnected` (no way down to the plane at all), `unverified`,
    /// `excepted` (an intent exception, and its copper reaches the plane
    /// fill or the rest of the net), `excepted_unconnected` (excepted, with
    /// no copper yet: route it as the exception says) or `excepted_island`
    /// (excepted, with copper that reaches nothing else of the net: an
    /// isolated island, still open; Pass 27 review P4).
    pub state: &'static str,
    /// The intent exception that covers the pad: its kind, rule and source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception: Option<Value>,
    /// The judge's connection kind and status.
    pub connection: String,
    pub judge: String,
    pub detail: String,
    /// `excepted_island`: the island's airwire anchors (pad centres, track
    /// ends, vias), so a KiCad airwire ending there is explained by it.
    #[serde(skip)]
    pub island_points: Vec<(f64, f64)>,
}

/// A plane pad's state from the judge's status and connection kind.
pub(crate) fn pad_state(status: &str, connection: &str) -> &'static str {
    // An exception decides which rule applies, not whether the pad has
    // copper: an excepted pad with no way to anything is still open (Pass 27,
    // re-review N2), and its exception says how to route it.
    if status.starts_with("excepted") || connection == "excepted" {
        // `none`: no track, via or pour touches the pad. A pad with copper
        // but no way down (`no_via`) is what the exception allows.
        if connection == "none" {
            "excepted_unconnected"
        } else {
            "excepted"
        }
    } else if matches!(connection, "none" | "no_via" | "pour_island") {
        "unconnected"
    } else if status == "pass" {
        "connected"
    } else if status == "fail" {
        "fails_rule"
    } else {
        "unverified"
    }
}

impl PlanePad {
    fn from_verdict(v: &PlaneVerdict) -> Self {
        let connection = v.measured["connection"].as_str().unwrap_or("").to_string();
        let state = pad_state(&v.status, &connection);
        let uuid = v.measured["pad_uuid"].as_str().map(str::to_string);
        let exception = v.measured.get("exception").cloned();
        Self { pad: v.pad.clone(), pad_uuid: uuid, at: v.measured["at"].clone(), net: v.net.clone(), state, connection, judge: v.status.clone(), detail: v.detail.clone(), exception, island_points: Vec::new() }
    }
}

/// An open pad: no way down, or excepted with no copper yet, or excepted
/// with copper that reaches nothing else of its net.
pub(crate) fn is_open(state: &str) -> bool {
    state == "unconnected" || is_excepted_open(state)
}

/// An excepted pad that is still open: routed as its exception says.
pub(crate) fn is_excepted_open(state: &str) -> bool {
    state == "excepted_unconnected" || state == "excepted_island"
}

/// Pass 27 review P4: an exception says which rule applies, not that the pad
/// is joined. An `excepted` pad whose copper (its tracks, arcs, vias and the
/// pads they touch, layer by layer) reaches no fill of its net, no pad that
/// is itself joined (`connected`, `fails_rule`), and not every pad of the
/// net, is an isolated island: `excepted_island`, open.
/// A net's copper in connected pieces: its pads, vias, tracks, arcs and
/// zone fills, joined where they touch on a shared layer (Pass 27 review).
pub(crate) struct NetIslands<'a> {
    /// The net's pads, and the piece each lies in.
    pub pads: Vec<&'a crate::tools::fanout::CopperPad>,
    pub pad_root: Vec<usize>,
    /// Airwire anchor points of the net's copper, with their piece.
    pub anchors: Vec<((f64, f64), usize)>,
    /// Pieces that hold a zone fill of the net.
    pub fill_roots: BTreeSet<usize>,
    /// The net's zone fills, each with its piece.
    pub fills: Vec<NetFill>,
}

/// One filled polygon of a net.
pub(crate) struct NetFill {
    pub layer: String,
    pub outline: Vec<(f64, f64)>,
    pub root: usize,
}

/// The board's copper, read once, for [`BoardCopper::islands`].
pub(crate) struct BoardCopper<'a> {
    tree: &'a SexpNode,
    table: konnect_sexp::board::NetTable,
    pads: Vec<crate::tools::fanout::CopperPad>,
    tracks: Vec<konnect_sexp::board::Track>,
    vias: Vec<konnect_sexp::board::Via>,
    zones: Vec<&'a SexpNode>,
}

impl<'a> BoardCopper<'a> {
    pub(crate) fn read(tree: &'a SexpNode) -> Self {
        let mut zones: Vec<&SexpNode> = tree.find_all("zone");
        for footprint in konnect_sexp::board::footprints(tree) {
            zones.extend(footprint.find_all("zone"));
        }
        Self {
            tree,
            table: konnect_sexp::board::net_table(tree),
            pads: crate::tools::fanout::copper_pads(tree),
            tracks: konnect_sexp::board::tracks(tree).items,
            vias: konnect_sexp::board::vias(tree).items,
            zones,
        }
    }

    pub(crate) fn pads(&self) -> &[crate::tools::fanout::CopperPad] {
        &self.pads
    }

    /// The nets of the board's tracks and vias, with repeats.
    pub(crate) fn routed_nets(&self) -> impl Iterator<Item = &str> {
        let tracks = self.tracks.iter().filter_map(|t| t.net.as_deref());
        tracks.chain(self.vias.iter().filter_map(|v| v.net.as_deref()))
    }

    pub(crate) fn islands(&self, net: &str) -> NetIslands<'_> {
        self.islands_joined(net, &[], false)
    }

    /// As [`Self::islands`], leaving out the zone fills on `skip` (`*`: all)
    /// and joining what KiCad joins: a track or via that just abuts, or is a
    /// micrometre short, is apart, and an arc is followed to a micrometre.
    /// Pads sharing an edge are joined: exposed pads are often built so.
    pub(crate) fn islands_without(&self, net: &str, skip: &[String]) -> NetIslands<'_> {
        self.islands_joined(net, skip, true)
    }

    fn islands_joined(&self, net: &str, skip: &[String], strict: bool) -> NetIslands<'_> {
        use crate::tools::fanout::outlines_meet;
        let order = |layer: &str| -> Option<u32> {
            match layer {
                "F.Cu" => Some(0),
                "B.Cu" => Some(u32::MAX),
                _ => layer.strip_prefix("In")?.strip_suffix(".Cu")?.parse().ok(),
            }
        };
        fn root(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        // Items: outline, reach, layer span (None = every layer).
        struct Item {
            outline: Vec<(f64, f64)>,
            reach: f64,
            span: Option<(u32, u32)>,
            fill: bool,
            pad: bool,
            /// Where KiCad anchors an airwire on it: pad centre, via
            /// centre, track or arc-segment ends.
            anchors: Vec<(f64, f64)>,
        }
        let mut items: Vec<Item> = Vec::new();
        let mut fill_layers: Vec<&str> = Vec::new();
        let net_pads: Vec<&crate::tools::fanout::CopperPad> = self.pads.iter().filter(|p| p.net.as_deref() == Some(net)).collect();
        for p in &net_pads {
            let span = if p.smd { order(p.layer).map(|o| (o, o)) } else { None };
            items.push(Item { outline: p.outline.clone(), reach: 0.0, span, fill: false, pad: true, anchors: vec![p.center] });
        }
        for v in self.vias.iter().filter(|v| v.net.as_deref() == Some(net)) {
            let span: Vec<u32> = v.layers.iter().filter_map(|l| order(l)).collect();
            let span = Some((span.iter().min().copied().unwrap_or(0), span.iter().max().copied().unwrap_or(u32::MAX)));
            items.push(Item { outline: vec![(v.x, v.y); 3], reach: v.size / 2.0, span, fill: false, pad: false, anchors: vec![(v.x, v.y)] });
        }
        for t in self.tracks.iter().filter(|t| t.net.as_deref() == Some(net)) {
            let (a, b) = ((t.x1, t.y1), (t.x2, t.y2));
            items.push(Item { outline: vec![a, b, a], reach: t.width / 2.0, span: order(&t.layer).map(|o| (o, o)), fill: false, pad: false, anchors: vec![a, b] });
        }
        for arc in self.tree.find_all("arc").into_iter().filter(|a| self.table.item_net(a).as_deref() == Some(net)) {
            let point = |tag: &str| arc.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
            let (Some(st), Some(mid), Some(en)) = (point("start"), point("mid"), point("end")) else { continue };
            let span = arc.find_str("layer").and_then(order).map(|o| (o, o));
            let width = arc.find_f64("width").unwrap_or(0.2);
            let steps = if strict { arc_steps(st, mid, en) } else { 8 };
            for w in crate::tools::fanout::sample_arc(st, mid, en, steps).windows(2) {
                items.push(Item { outline: vec![w[0], w[1], w[0]], reach: width / 2.0, span, fill: false, pad: false, anchors: vec![w[0], w[1]] });
            }
        }
        for zone in self.zones.iter().filter(|z| z.find("keepout").is_none() && self.table.item_net(z).as_deref() == Some(net)) {
            for fill in zone.find_all("filled_polygon") {
                let Some(layer) = fill.find_str("layer").filter(|l| !skip.iter().any(|s| s == "*" || s == l)) else { continue };
                let Some(o) = order(layer) else { continue };
                let pts: Vec<(f64, f64)> = fill.find("pts").map(|pts| pts.find_all("xy").iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect()).unwrap_or_default();
                if pts.len() >= 3 {
                    fill_layers.push(layer);
                    items.push(Item { outline: pts, reach: 0.0, span: Some((o, o)), fill: true, pad: false, anchors: Vec::new() });
                }
            }
        }
        let overlaps = |a: Option<(u32, u32)>, b: Option<(u32, u32)>| match (a, b) {
            (Some((a0, a1)), Some((b0, b1))) => a0 <= b1 && b0 <= a1,
            _ => true,
        };
        // Each item's box, grown by its reach: a net like GND has thousands of
        // items, and nearly every pair is told apart by the boxes alone.
        let boxes: Vec<[f64; 4]> = items
            .iter()
            .map(|item| {
                let start = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
                let b = item.outline.iter().fold(start, |b, p| [b[0].min(p.0), b[1].min(p.1), b[2].max(p.0), b[3].max(p.1)]);
                let grow = item.reach + 1e-3;
                [b[0] - grow, b[1] - grow, b[2] + grow, b[3] + grow]
            })
            .collect();
        let apart = |a: &[f64; 4], b: &[f64; 4]| a[0] > b[2] || b[0] > a[2] || a[1] > b[3] || b[1] > a[3];
        let mut parent: Vec<usize> = (0..items.len()).collect();
        for i in 0..items.len() {
            for j in i + 1..items.len() {
                if apart(&boxes[i], &boxes[j]) || root(&mut parent, i) == root(&mut parent, j) {
                    continue;
                }
                let (a, b) = (&items[i], &items[j]);
                // Review G-L5: as KiCad's connectivity, items join where their
                // copper meets on a shared layer, two pads and two fills of one
                // layer included (docdb kicad-10-0-8-connectivity-algo
                // 899-940, 1003-1035; was: never pad to pad, never fill to fill).
                if !overlaps(a.span, b.span) {
                    continue;
                }
                let reach = a.reach + b.reach;
                let reach = match (strict, reach > 0.0) {
                    (false, _) => reach + 1e-3,
                    (true, true) => reach - 1e-6,
                    // Two outlines on one edge can differ in the last digit.
                    (true, false) => 1e-6,
                };
                if outlines_meet(&a.outline, &b.outline, reach) {
                    let (ra, rb) = (root(&mut parent, i), root(&mut parent, j));
                    parent[ra] = rb;
                }
            }
        }
        let pad_root: Vec<usize> = (0..items.len()).filter(|&i| items[i].pad).map(|i| root(&mut parent, i)).collect();
        let fill_roots: BTreeSet<usize> = (0..items.len()).filter(|&i| items[i].fill).map(|i| root(&mut parent, i)).collect();
        let anchors: Vec<((f64, f64), usize)> = (0..items.len()).flat_map(|i| {
            let r = root(&mut parent, i);
            items[i].anchors.iter().map(move |a| (*a, r)).collect::<Vec<_>>()
        }).collect();
        let mut fills = Vec::with_capacity(fill_layers.len());
        let mut layers = fill_layers.into_iter();
        for i in 0..items.len() {
            if items[i].fill {
                let layer = layers.next().unwrap_or_default().to_string();
                fills.push(NetFill { layer, outline: std::mem::take(&mut items[i].outline), root: root(&mut parent, i) });
            }
        }
        NetIslands { pads: net_pads, pad_root, fill_roots, anchors, fills }
    }
}

/// Chords that keep within a micrometre of the arc through three points.
fn arc_steps(start: (f64, f64), mid: (f64, f64), end: (f64, f64)) -> usize {
    let side = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).hypot(a.1 - b.1);
    let (a, b, c) = (side(start, mid), side(mid, end), side(start, end));
    let area = ((mid.0 - start.0) * (end.1 - start.1) - (end.0 - start.0) * (mid.1 - start.1)).abs() / 2.0;
    if area < 1e-9 {
        return 8; // as good as straight
    }
    // A chord over the angle t strays r (1 - cos(t/2)), about r t^2 / 8.
    let radius = a * b * c / (4.0 * area);
    let step = (8.0 * 1e-3 / radius).sqrt();
    ((std::f64::consts::TAU / step).ceil() as usize).clamp(8, 720)
}

/// Through-hole pads of `net` its copper does not join to one of its fills
/// (`REF.PAD`): a kept plane net with one is not "already joined" (review
/// Low: the export and the pre-check then agree that it is routing demand).
pub(crate) fn through_hole_pads_off_fill(copper: &BoardCopper, net: &str) -> Vec<String> {
    let islands = copper.islands(net);
    islands
        .pads
        .iter()
        .zip(&islands.pad_root)
        .filter(|(p, r)| !p.smd && !islands.fill_roots.contains(r))
        .map(|(p, _)| format!("{}.{}", p.reference, p.number))
        .collect()
}

fn mark_excepted_islands(tree: &SexpNode, pads: &mut [PlanePad]) {
    let nets: BTreeSet<String> = pads.iter().filter(|p| p.state == "excepted").map(|p| p.net.clone()).collect();
    if nets.is_empty() {
        return;
    }
    let copper = BoardCopper::read(tree);
    for net in nets {
        let NetIslands { pads: net_pads, pad_root, fill_roots, anchors, .. } = copper.islands(&net);
        let mut anchored = fill_roots;
        let find = |p: &PlanePad| -> Option<usize> {
            let at = (p.at[0].as_f64()?, p.at[1].as_f64()?);
            net_pads
                .iter()
                .position(|c| p.pad_uuid.is_some() && c.uuid == p.pad_uuid)
                .or_else(|| net_pads.iter().position(|c| format!("{}.{}", c.reference, c.number) == p.pad && (c.center.0 - at.0).hypot(c.center.1 - at.1) < 0.01))
        };
        for p in pads.iter().filter(|p| p.net == net && matches!(p.state, "connected" | "fails_rule")) {
            if let Some(k) = find(p) {
                anchored.insert(pad_root[k]);
            }
        }
        if pad_root.len() > 1 && pad_root.iter().all(|r| *r == pad_root[0]) {
            anchored.insert(pad_root[0]);
        }
        let names: Vec<String> = net_pads.iter().map(|c| format!("{}.{}", c.reference, c.number)).collect();
        for p in pads.iter_mut().filter(|p| p.net == net && p.state == "excepted") {
            let Some(k) = find(p) else { continue };
            if anchored.contains(&pad_root[k]) {
                continue;
            }
            let with: Vec<&str> = (0..net_pads.len()).filter(|&j| j != k && pad_root[j] == pad_root[k]).map(|j| names[j].as_str()).collect();
            p.state = "excepted_island";
            p.island_points = anchors.iter().filter(|(_, r)| *r == pad_root[k]).map(|(a, _)| *a).collect();
            p.detail = format!(
                "{}; its copper reaches no fill of {net} and no joined pad{}: an isolated island, still open: route it on to the plane or the net as its exception says",
                p.detail.trim_end_matches('.'),
                if with.is_empty() { String::new() } else { format!(" (it joins only {})", with.join(", ")) }
            );
        }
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
        Self::from_verdicts(tree, PlaneNets::read(tree, intent), &verdicts)
    }

    pub(crate) fn from_verdicts(tree: &SexpNode, nets: PlaneNets, verdicts: &[PlaneVerdict]) -> Self {
        let mut pads: Vec<PlanePad> = verdicts.iter().filter(|v| nets.is_plane(&v.net)).map(PlanePad::from_verdict).collect();
        mark_excepted_islands(tree, &mut pads);
        // Through-hole pads the plane does not reach: as open as an SMD pad
        // with no via, and no fan-out drops a via for them.
        for net in nets.nets.values() {
            for drop in net.off_plane.iter().filter(|d| d.kind == "through_hole_pad") {
                pads.push(PlanePad {
                    pad: drop.pad.clone().unwrap_or_default(),
                    pad_uuid: drop.pad_uuid.clone(),
                    at: json!(drop.at),
                    net: net.net.clone(),
                    state: "unconnected",
                    connection: "off_plane_fill".into(),
                    judge: "n/a (through-hole)".into(),
                    exception: None,
                    island_points: Vec::new(),
                    detail: format!(
                        "through-hole pad that the {} fill on {} does not reach, directly or through the net's tracks: join it to the plane (a track to a plane via, or a pour that reaches it)",
                        net.net,
                        net.solid_layers.join(", ")
                    ),
                });
            }
        }
        Self { nets, pads }
    }

    /// Pads of nets the export leaves to their planes that have no way down:
    /// nothing routes them, so they stay open until they are fanned out.
    pub(crate) fn unconnected_left_to_planes(&self) -> Vec<&PlanePad> {
        self.pads.iter().filter(|p| is_open(p.state) && self.nets.not_demand(&p.net)).collect()
    }

    /// Plane nets the export keeps in the routing job (mixed-layer pour, no
    /// inner plane): routed as traces.
    pub(crate) fn kept_in_job(&self) -> BTreeSet<String> {
        self.nets.nets.values().filter(|n| n.disposition != Disposition::LeftToPlane).map(|n| n.net.clone()).collect()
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
            .chain(self.nets.partial.values())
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

    /// Review M-D: a zone on a power-typed layer is the designer's plane
    /// (KiCad exports the layer as a plane), so each rail of a split power
    /// layer is a plane net; on a signal-typed layer a local pour is not.
    #[test]
    fn a_rail_on_a_power_layer_is_a_plane_and_a_local_pour_on_a_signal_layer_is_not() {
        let small = zone("+5V", "In1.Cu", (1.0, 1.0, 6.0, 6.0), true);
        let p = PlaneNets::read(&board("power", &small, ""), &DesignIntent::default());
        assert!(p.is_plane("+5V"), "{:?}", p.nets);
        assert!(p.nets["+5V"].why.contains("power-typed"), "{}", p.nets["+5V"].why);
        let s = PlaneNets::read(&board("signal", &small, ""), &DesignIntent::default());
        assert!(!s.is_plane("+5V"), "a local pour on a signal layer is not a plane");
        // On a signal-typed layer every pour over 25 % is a plane (both
        // halves of a split layer; re-review Low), a smaller one is not.
        let two = format!("{}{}", zone("GND", "In1.Cu", (0.0, 0.0, 30.0, 20.0), true), zone("+5V", "In1.Cu", (30.0, 0.0, 40.0, 20.0), true));
        let p = PlaneNets::read(&board("signal", &two, ""), &DesignIntent::default());
        assert!(p.is_plane("GND") && p.is_plane("+5V"), "{:?}", p.nets.keys().collect::<Vec<_>>());
        assert!(p.nets["GND"].why.contains("Konnect judgement"), "{}", p.nets["GND"].why);
        let three = format!("{}{}", zone("GND", "In1.Cu", (0.0, 0.0, 32.0, 20.0), true), zone("+5V", "In1.Cu", (32.0, 0.0, 40.0, 20.0), true));
        assert!(!PlaneNets::read(&board("signal", &three, ""), &DesignIntent::default()).is_plane("+5V"));
        let p = PlaneNets::read(&board("power", &two, ""), &DesignIntent::default());
        assert!(p.is_plane("GND") && p.is_plane("+5V"), "split power layer: both rails are planes");
    }

    /// Review G-L5: as KiCad, two overlapping pads of one net are one piece,
    /// and so are two overlapping fills of one net on one layer; fills on
    /// different layers are not.
    #[test]
    fn overlapping_pads_and_same_layer_fills_join_as_in_kicad() {
        let fill = |x0: f64, x1: f64, layer: &str| format!(
            "(zone (net \"GND\") (layer \"{layer}\") (polygon (pts (xy {x0} 0) (xy {x1} 0) (xy {x1} 5) (xy {x0} 5))) (filled_polygon (layer \"{layer}\") (pts (xy {x0} 0) (xy {x1} 0) (xy {x1} 5) (xy {x0} 5))))"
        );
        let text = format!(
            "(kicad_pcb (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))
              (footprint \"X\" (layer \"F.Cu\") (at 30 30) (property \"Reference\" \"U1\")
                (pad \"1\" smd rect (at 0 0) (size 2 2) (layers \"F.Cu\") (net \"GND\"))
                (pad \"1\" smd rect (at 1.5 0) (size 2 2) (layers \"F.Cu\") (net \"GND\")))
              {} {} {})",
            fill(0.0, 10.0, "F.Cu"), fill(8.0, 20.0, "F.Cu"), fill(8.0, 20.0, "B.Cu")
        );
        let tree = konnect_sexp::parse_sexp(&text).unwrap();
        let copper = BoardCopper::read(&tree);
        let islands = copper.islands("GND");
        assert_eq!(islands.pad_root.len(), 2);
        assert_eq!(islands.pad_root[0], islands.pad_root[1], "overlapping pads are one piece");
        assert_eq!(islands.fill_roots.len(), 2, "the two F.Cu fills are one piece, the B.Cu fill another: {:?}", islands.fill_roots);
    }

    /// Re-review Q4: a local island on a power layer is a plane only when
    /// it can serve the net's pads (each within 1.5 mm of its fill).
    #[test]
    fn a_power_layer_island_is_a_plane_only_when_it_serves_the_pads() {
        let island = zone("+5V", "In1.Cu", (1.0, 1.0, 6.0, 6.0), true);
        let part = |x: f64| format!("(footprint \"R\" (layer \"F.Cu\") (at {x} 3) (property \"Reference\" \"R1\") (pad \"1\" smd rect (at 0 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"+5V\")))");
        let near = PlaneNets::read(&board("power", &island, &part(4.0)), &DesignIntent::default());
        assert!(near.is_plane("+5V") && near.partial.is_empty());
        let far = PlaneNets::read(&board("power", &island, &part(30.0)), &DesignIntent::default());
        assert!(!far.is_plane("+5V"));
        assert_eq!(far.partial["+5V"].disposition, Disposition::KeptPartialPlane);
        assert!(far.partial["+5V"].disposition_reason.contains("R1.1"), "{}", far.partial["+5V"].disposition_reason);
    }

    #[test]
    fn coverage_makes_a_signal_typed_inner_pour_a_solid_plane_and_an_outer_pour_alone_is_not_a_plane_net() {
        let zones = format!("{}{}", zone("GND", "In1.Cu", (0.0, 0.0, 40.0, 20.0), true), zone("SIG", "F.Cu", (0.0, 0.0, 40.0, 20.0), true));
        let p = PlaneNets::read(&board("signal", &zones, ""), &DesignIntent::default());
        assert_eq!(p.nets["GND"].disposition, Disposition::LeftToPlane);
        assert_eq!(p.signal_typed_solid_layers(), BTreeSet::from(["In1.Cu".to_string()]));
        assert!(!p.is_plane("SIG"), "an outer pour alone is not a plane net: {:?}", p.nets.get("SIG"));
    }

    /// Review F-PAD1: a through-hole pad whose copper is offset onto the
    /// fill is joined; the same pad measured around its hole is not.
    #[test]
    fn an_offset_through_hole_pads_copper_on_the_fill_is_joined() {
        let pad = |offset: &str| {
            format!(
                "(footprint \"J\" (layer \"F.Cu\") (at 21.2 15) (property \"Reference\" \"J2\") \
                 (pad \"SH\" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.8{offset}) (layers \"*.Cu\") (net \"GND\")))"
            )
        };
        let plane = zone("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0), true);
        let solid = vec!["In1.Cu".to_string()];
        assert!(fill_joins_every_drop(&board("power", &plane, &pad("")), "GND", &solid).is_err(), "0.4 mm off the fill");
        assert_eq!(fill_joins_every_drop(&board("power", &plane, &pad(" (offset -1.6 0)")), "GND", &solid), Ok(()), "the copper is at x 18.8..20.4");
    }

    /// eth_board's USB shield (J2.SH): a through-hole pad off the fill but
    /// tracked to a via on it is joined; untracked, it is not.
    #[test]
    fn a_drop_off_the_fill_joins_through_the_nets_tracks() {
        let pad = "(footprint \"J\" (layer \"F.Cu\") (at 35 15) (property \"Reference\" \"J2\") \
                   (pad \"SH\" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.8) (layers \"*.Cu\") (net \"GND\")))";
        let via = "(via (at 15 15) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\") (uuid \"v1\"))";
        let track = "(segment (start 35 15) (end 15 15) (width 0.25) (layer \"F.Cu\") (net \"GND\") (uuid \"t1\"))";
        let plane = zone("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0), true);
        let solid = vec!["In1.Cu".to_string()];
        let alone = board("power", &plane, &format!("{pad}{via}"));
        assert!(fill_joins_every_drop(&alone, "GND", &solid).unwrap_err().contains("through-hole pad J2.SH"));
        // The net still leaves the job, and the pad is an open plane pad.
        let status = PlaneStatus::read(&alone, &DesignIntent::default());
        assert_eq!(status.nets.nets["GND"].disposition, Disposition::LeftToPlane);
        let open: Vec<&str> = status.unconnected_left_to_planes().iter().map(|p| p.pad.as_str()).collect();
        assert_eq!(open, vec!["J2.SH"]);
        assert_eq!(status.unconnected_left_to_planes()[0].connection, "off_plane_fill");
        let tracked = board("power", &plane, &format!("{pad}{via}{track}"));
        assert_eq!(fill_joins_every_drop(&tracked, "GND", &solid), Ok(()));
    }

    #[test]
    fn dispositions_mixed_partial_unfilled_and_outer_role_plane() {
        let mixed = PlaneNets::read(&board("mixed", &zone("GND", "In1.Cu", (0.0, 0.0, 40.0, 20.0), true), ""), &DesignIntent::default());
        assert_eq!(mixed.nets["GND"].disposition, Disposition::KeptForMixedPlane);
        assert!(mixed.solid_layers.is_empty());
        // Pass 26: a solid-plane net always leaves the job; an unfilled zone
        // or a drop the fill misses is reported, not routed as traces.
        let unfilled = PlaneNets::read(&board("power", &zone("GND", "In1.Cu", (0.0, 0.0, 40.0, 20.0), false), ""), &DesignIntent::default());
        assert_eq!(unfilled.nets["GND"].disposition, Disposition::LeftToPlane);
        assert!(unfilled.nets["GND"].fill_note.as_deref().unwrap().contains("no fill"), "{:?}", unfilled.nets["GND"]);
        let via = "(via (at 35 15) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\") (uuid \"v1\"))";
        let partial = PlaneNets::read(&board("power", &zone("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0), true), via), &DesignIntent::default());
        assert_eq!(partial.nets["GND"].disposition, Disposition::LeftToPlane);
        assert_eq!(partial.nets["GND"].off_plane, vec![OffPlaneDrop { kind: "via", pad: None, pad_uuid: None, at: [35.0, 15.0] }]);
        assert!(partial.nets["GND"].disposition_reason.contains("via at (35.000, 15.000)"), "{}", partial.nets["GND"].disposition_reason);
        let mut intent = DesignIntent::default();
        intent.nets.insert("SIG".into(), serde_json::from_value(json!({"role": "plane"})).unwrap());
        let outer = PlaneNets::read(&board("power", &zone("SIG", "B.Cu", (0.0, 0.0, 5.0, 5.0), true), ""), &intent);
        assert_eq!(outer.nets["SIG"].disposition, Disposition::KeptNoInnerPlane);
        assert!(outer.fanout_nets().is_empty());
    }
}
