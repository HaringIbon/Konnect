//! Shorts KiCad's DRC does not report.
//!
//! When KiCad loads a board it gives copper that reaches no pad of its own
//! net the net of the pads it touches (connectivity propagation). A track of
//! net A crossing a stitching via or a track stub of net C, not yet joined to
//! a pad of C, therefore reads as one net, and DRC reports no short: at most a
//! dangling track (KiCad 10.0.9, `kicad_hides_a_short_with_copper_that_has_no_pad`).
//! The board text still says which net each item belongs to, so the overlap is
//! found from there and added to the report.
//!
//! Covered: tracks, arcs (as chords), vias and pads. Left out, so that nothing
//! legal is called a short: custom and chamfered pads (their outline here is
//! larger than the copper), and tracks of tied nets where they meet their net
//! tie. A via with unused layers removed counts by its drill only,
//! on every layer, so a touch on the ring it keeps is not seen; and two tracks
//! that both meet a net tie are not compared anywhere else on the board. Zone fills are not: KiCad
//! keeps them clear of other nets when it fills them.

use crate::tools::cli::{DrcReport, DrcViolation, ReportItem, ReportPos};
use crate::tools::fanout::{segment_polygon_distance, segment_segment_distance};
use konnect_sexp::SexpNode;
use std::collections::BTreeSet;

type Pt = (f64, f64);

/// Overlaps shallower than this are contact by rounding, not a short.
const TOUCH_MM: f64 = 1e-4;

struct Copper {
    net: String,
    uuid: Option<String>,
    label: String,
    /// Copper layers it is on; `None` for every one.
    layers: Option<BTreeSet<String>>,
    /// Track and arc centre lines, a via as a point; empty for a pad.
    lines: Vec<(Pt, Pt)>,
    half_width: f64,
    outline: Vec<Pt>,
    bbox: (f64, f64, f64, f64),
    /// The owning footprint of a pad.
    footprint: Option<String>,
    /// Whether the outline is the copper, not a shape around it.
    exact: bool,
}

fn bbox(points: impl Iterator<Item = Pt>, grow: f64) -> (f64, f64, f64, f64) {
    let b = points.fold((f64::MAX, f64::MAX, f64::MIN, f64::MIN), |b, p| (b.0.min(p.0), b.1.min(p.1), b.2.max(p.0), b.3.max(p.1)));
    (b.0 - grow, b.1 - grow, b.2 + grow, b.3 + grow)
}

fn line(net: String, uuid: Option<String>, label: String, layers: Option<BTreeSet<String>>, lines: Vec<(Pt, Pt)>, half_width: f64) -> Copper {
    let bbox = bbox(lines.iter().flat_map(|l| [l.0, l.1]), half_width);
    Copper { net, uuid, label, layers, lines, half_width, outline: Vec::new(), bbox, footprint: None, exact: true }
}

fn copper(tree: &SexpNode) -> Vec<Copper> {
    let on = |layer: &str| Some(BTreeSet::from([layer.to_string()]));
    let mut out = Vec::new();
    for t in konnect_sexp::board::tracks(tree).items {
        if let Some(net) = t.net {
            let label = format!("Track [{net}] on {}", t.layer);
            out.push(line(net, t.uuid, label, on(&t.layer), vec![((t.x1, t.y1), (t.x2, t.y2))], t.width / 2.0));
        }
    }
    for a in crate::tools::design_intent::arc_tracks(tree) {
        let label = format!("Track (arc) [{}] on {}", a.net, a.layer);
        out.push(line(a.net, a.uuid, label, on(&a.layer), a.points.windows(2).map(|w| (w[0], w[1])).collect(), a.width / 2.0));
    }
    let stack = crate::tools::layer_stack::copper_layer_names(tree);
    let trimmed: BTreeSet<&str> = tree
        .find_all("via")
        .into_iter()
        .filter(|v| v.find("remove_unused_layers").is_some_and(|r| r.get(1).and_then(|x| x.as_str()) != Some("no")))
        .filter_map(|v| v.find_str("uuid"))
        .collect();
    for v in konnect_sexp::board::vias(tree).items {
        if let Some(net) = v.net {
            // KiCad writes a via's two end layers; it is on all between.
            let span: Vec<usize> = v.layers.iter().filter_map(|l| stack.iter().position(|s| s == l)).collect();
            let layers = match (span.iter().min(), span.iter().max()) {
                (Some(a), Some(b)) => Some(stack[*a..=*b].iter().cloned().collect()),
                _ => None,
            };
            let label = format!("Via [{net}] on {}", v.layers.join(" - "));
            let across = if v.uuid.as_deref().is_some_and(|u| trimmed.contains(u)) { v.drill } else { v.size };
            out.push(line(net, v.uuid, label, layers, vec![((v.x, v.y), (v.x, v.y))], across / 2.0));
        }
    }
    let inexact: BTreeSet<String> = konnect_sexp::board::pads(tree)
        .into_iter()
        .filter(|p| p.get(3).and_then(|s| s.as_str()) == Some("custom") || p.find("chamfer_ratio").is_some())
        .filter_map(|p| p.find_str("uuid").map(str::to_string))
        .collect();
    for p in crate::tools::fanout::copper_pads(tree) {
        let Some(net) = p.net.filter(|_| p.outline.len() >= 3) else { continue };
        out.push(Copper {
            footprint: Some(p.reference.clone()),
            exact: !p.uuid.as_ref().is_some_and(|u| inexact.contains(u)),
            label: format!("Pad {} [{net}] of {} on {}", p.number, p.reference, p.layer),
            net,
            uuid: p.uuid,
            layers: if p.smd { on(p.layer) } else { None },
            lines: Vec::new(),
            half_width: 0.0,
            bbox: bbox(p.outline.iter().copied(), 0.0),
            outline: p.outline,
        });
    }
    out
}

/// How far the copper of `a` and `b` overlap, mm (negative: apart). Two pads
/// are not compared: KiCad never re-nets a pad.
fn overlap(a: &Copper, b: &Copper) -> f64 {
    let gap = match (a.lines.is_empty(), b.lines.is_empty()) {
        (true, true) => return f64::MIN,
        (false, false) => a.lines.iter().flat_map(|p| b.lines.iter().map(move |q| segment_segment_distance(p.0, p.1, q.0, q.1))).fold(f64::MAX, f64::min),
        (false, true) => a.lines.iter().map(|p| segment_polygon_distance(p.0, p.1, &b.outline)).fold(f64::MAX, f64::min),
        (true, false) => return overlap(b, a),
    };
    a.half_width + b.half_width - gap
}

/// The pads of each net tie on the board.
fn net_ties<'a>(tree: &SexpNode, items: &'a [Copper]) -> Vec<Vec<&'a Copper>> {
    konnect_sexp::board::footprints(tree)
        .into_iter()
        .filter(|f| f.find("net_tie_pad_groups").is_some())
        .filter_map(|f| f.find_all("property").into_iter().find(|p| p.get(1).and_then(|n| n.as_str()) == Some("Reference")).and_then(|p| p.get(2)?.as_str().map(str::to_string)))
        .map(|reference| items.iter().filter(|c| c.footprint.as_deref() == Some(reference.as_str())).collect())
        .collect()
}

/// Whether `a` and `b` meet at a net tie of their nets: each is a pad of the
/// tie, or copper on the tie's pad of its own net.
fn tied(ties: &[Vec<&Copper>], a: &Copper, b: &Copper) -> bool {
    let at = |tie: &[&Copper], c: &Copper| tie.iter().any(|p| p.net == c.net && (std::ptr::eq(*p, c) || overlap(p, c) > 0.0));
    ties.iter().any(|tie| at(tie, a) && at(tie, b))
}

/// The smallest gap, mm, between new tracks of `net` and that net's other
/// copper on the same layer, `replaced` left out: below zero they touch, and
/// length added between two touching points carries no signal.
pub(crate) fn own_net_gap(tree: &SexpNode, net: &str, replaced: &str, layer: &str, width: f64, tracks: &[(Pt, Pt)]) -> f64 {
    let new = line(net.to_string(), None, String::new(), Some(BTreeSet::from([layer.to_string()])), tracks.to_vec(), width / 2.0);
    copper(tree)
        .iter()
        .filter(|c| c.net == net && c.uuid.as_deref() != Some(replaced) && c.layers.as_ref().is_none_or(|l| l.contains(layer)))
        .map(|c| -overlap(&new, c))
        .fold(f64::MAX, f64::min)
}

/// The overlaps of different nets' copper that `report` does not name, as
/// `shorting_items` errors in the report's own form.
pub(crate) fn hidden_shorts(tree: &SexpNode, report: &DrcReport) -> Vec<DrcViolation> {
    let named: BTreeSet<(&str, &str)> = report
        .violations
        .iter()
        .flat_map(|v| {
            let ids: Vec<&str> = v.items.iter().filter_map(|i| i.uuid.as_deref()).collect();
            ids.iter().flat_map(|a| ids.iter().map(move |b| (*a, *b))).collect::<Vec<_>>()
        })
        .collect();
    let mut items = copper(tree);
    items.sort_by(|a, b| a.bbox.0.total_cmp(&b.bbox.0));
    let ties = net_ties(tree, &items);
    let mut out = Vec::new();
    for (i, a) in items.iter().enumerate().filter(|(_, c)| c.exact) {
        for b in items[i + 1..].iter().take_while(|b| b.bbox.0 <= a.bbox.2) {
            if a.net == b.net || b.bbox.1 > a.bbox.3 || b.bbox.3 < a.bbox.1 {
                continue;
            }
            let shared = match (&a.layers, &b.layers) {
                (Some(x), Some(y)) => !x.is_disjoint(y),
                _ => true,
            };
            let reported = matches!((&a.uuid, &b.uuid), (Some(x), Some(y)) if named.contains(&(x.as_str(), y.as_str())));
            if !b.exact || !shared || reported || overlap(a, b) <= TOUCH_MM || tied(&ties, a, b) {
                continue;
            }
            let item = |c: &Copper| {
                let (x, y) = c.lines.first().map(|l| l.0).unwrap_or(((c.bbox.0 + c.bbox.2) / 2.0, (c.bbox.1 + c.bbox.3) / 2.0));
                ReportItem { description: c.label.clone(), pos: Some(ReportPos { x, y }), uuid: c.uuid.clone(), ..Default::default() }
            };
            let items = vec![item(a), item(b)];
            out.push(DrcViolation {
                severity: "error".into(),
                description: format!("Items shorting two nets (nets {} and {}; found by Konnect from the board file and not in KiCad's report, which happens when one item reaches no pad of its own net, or when the project excludes it)", a.net, b.net),
                rule: "shorting_items".into(),
                pos: items[0].pos,
                items,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (generator_version \"10.0\") (general (thickness 1.6)) (paper \"A4\") (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user) (35 \"F.Fab\" user)) (setup (pad_to_mask_clearance 0)) (gr_rect (start 0 0) (end 60 40) (stroke (width 0.1) (type solid)) (fill no) (layer \"Edge.Cuts\") (uuid \"00000000-0000-4000-8000-000000000001\"))\n";

    fn id(n: u32) -> String {
        format!("00000000-0000-4000-8000-{n:012}")
    }

    fn pad(n: u32, r: &str, x: f64, y: f64, net: &str) -> String {
        format!("(footprint \"T:{r}\" (layer \"F.Cu\") (uuid \"{}\") (at {x} {y}) (property \"Reference\" \"{r}\" (at 0 -3 0) (layer \"F.Fab\") (uuid \"{}\")) (pad \"1\" smd rect (at 0 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"{net}\") (uuid \"{}\")))\n", id(n), id(n + 1), id(n + 2))
    }

    fn seg(n: u32, a: Pt, b: Pt, layer: &str, net: &str) -> String {
        format!("(segment (start {} {}) (end {} {}) (width 0.2) (layer \"{layer}\") (net \"{net}\") (uuid \"{}\"))\n", a.0, a.1, b.0, b.1, id(n))
    }

    fn via(n: u32, at: Pt, layers: &str, net: &str) -> String {
        let kind = if layers.contains("In") { " blind" } else { "" };
        format!("(via{kind} (at {} {}) (size 0.6) (drill 0.3) (layers {layers}) (net \"{net}\") (uuid \"{}\"))\n", at.0, at.1, id(n))
    }

    /// Net A routed pad to pad at y 10, net C with its pads far away, and `more`.
    fn board(more: &str) -> String {
        [HEAD, &pad(100, "R1", 10.0, 10.0, "A"), &pad(110, "R2", 40.0, 10.0, "A"), &pad(120, "R3", 10.0, 30.0, "C"), &pad(130, "R4", 40.0, 30.0, "C"), &seg(1, (10.0, 10.0), (40.0, 10.0), "F.Cu", "A"), more, ")\n"].concat()
    }

    fn empty() -> DrcReport {
        DrcReport { violations: vec![], unconnected_items: Some(vec![]), schematic_parity: None, ownership_diagnostic: None, schematic_parity_diagnostic: None }
    }

    fn found(more: &str) -> Vec<DrcViolation> {
        hidden_shorts(&konnect_sexp::parse_sexp(&board(more)).unwrap(), &empty())
    }

    #[test]
    fn overlapping_copper_of_two_nets_is_a_short_on_a_shared_layer_only() {
        let through = "\"F.Cu\" \"B.Cu\"";
        for (more, shorts) in [
            (seg(2, (20.0, 5.0), (20.0, 15.0), "F.Cu", "C"), 1),
            (seg(2, (20.0, 5.0), (20.0, 15.0), "B.Cu", "C"), 0),
            (seg(2, (20.0, 5.0), (20.0, 15.0), "F.Cu", "A"), 0),
            // Edges 0.01 mm apart, then 0.01 mm into each other.
            (seg(2, (15.0, 10.21), (20.0, 10.21), "F.Cu", "C"), 0),
            (seg(2, (15.0, 10.19), (20.0, 10.19), "F.Cu", "C"), 1),
            (via(2, (20.0, 10.3), through, "C"), 1),
            (via(2, (20.0, 10.41), through, "C"), 0),
            (via(2, (20.0, 10.0), "\"In1.Cu\" \"B.Cu\"", "C"), 0),
            // Through all layers, inner ones included.
            (via(2, (20.0, 20.0), through, "C") + &seg(3, (15.0, 20.0), (25.0, 20.0), "In2.Cu", "A"), 1),
            // A stray track of A over a pad of C.
            (seg(2, (9.0, 30.0), (11.0, 30.0), "F.Cu", "A"), 1),
            (String::new(), 0),
        ] {
            let got = found(&more);
            assert_eq!(got.len(), shorts, "{more}: {got:#?}");
            assert!(got.iter().all(|v| v.rule == "shorting_items" && v.severity == "error" && v.items.iter().all(|i| i.uuid.is_some())));
        }
    }

    /// Review B2, B3: copper this module knows only roughly, and copper tied
    /// on purpose, is never called a short.
    #[test]
    fn inexact_pads_and_net_ties_are_left_out() {
        // A track of A over C's pad R3 is a short; not when that pad is custom.
        let over = seg(2, (9.0, 30.0), (11.0, 30.0), "F.Cu", "A");
        assert_eq!(found(&over).len(), 1);
        let custom = board(&over).replacen("(pad \"1\" smd rect (at 0 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"C\")", "(pad \"1\" smd custom (at 0 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"C\")", 1);
        assert_ne!(custom, board(&over));
        assert!(hidden_shorts(&konnect_sexp::parse_sexp(&custom).unwrap(), &empty()).is_empty());
        // Wide tracks of two nets meeting at their net tie; the same without the tie.
        let tie = |groups: &str| format!("(footprint \"T:NT\" (layer \"F.Cu\") (uuid \"{}\") (at 25 20) (property \"Reference\" \"NT1\" (at 0 -3 0) (layer \"F.Fab\") (uuid \"{}\")) {groups} (pad \"1\" smd rect (at -0.25 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"A\") (uuid \"{}\")) (pad \"2\" smd rect (at 0.25 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"C\") (uuid \"{}\")))\n", id(200), id(201), id(202), id(203));
        let wide = seg(2, (20.0, 20.0), (24.75, 20.0), "F.Cu", "A").replace("(width 0.2)", "(width 0.6)") + &seg(3, (25.25, 20.0), (30.0, 20.0), "F.Cu", "C").replace("(width 0.2)", "(width 0.6)");
        assert!(!found(&(tie("") + &wide)).is_empty());
        let tied = found(&(tie("(net_tie_pad_groups \"1, 2\")") + &wide));
        assert!(tied.is_empty(), "{tied:#?}");
        // Away from the tie the same two nets still short.
        assert_eq!(found(&(tie("(net_tie_pad_groups \"1, 2\")") + &wide + &seg(4, (15.0, 5.0), (15.0, 15.0), "F.Cu", "C"))).len(), 1);
    }

    #[test]
    fn what_kicad_already_reports_is_not_added_twice() {
        let more = seg(2, (20.0, 5.0), (20.0, 15.0), "F.Cu", "C");
        let mut report = empty();
        report.violations = found(&more);
        assert_eq!(report.violations.len(), 1);
        assert!(hidden_shorts(&konnect_sexp::parse_sexp(&board(&more)).unwrap(), &report).is_empty());
    }

    /// KiCad's own DRC misses the short; the gates' DRC does not.
    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn kicad_hides_a_short_with_copper_that_has_no_pad() {
        let cli = crate::kicad_install::find_cli("").expect("installed kicad-cli").display().to_string();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.kicad_pcb");
        let text = board(&via(2, (20.0, 10.0), "\"F.Cu\" \"B.Cu\"", "C"));
        std::fs::write(&file, &text).unwrap();
        let blocking = |r: &DrcReport| r.violations.iter().filter(|v| v.rule == "shorting_items").count();
        let kicad = crate::tools::cli::run_drc(&cli, &file, false).await.unwrap();
        assert_eq!(blocking(&kicad), 0, "KiCad reports it now: this module may no longer be needed");
        let (gate, _) = crate::tools::pcb_routing::drc_with_project_rules(&cli, &file, &text, false).await.unwrap();
        assert_eq!(blocking(&gate), 1, "{gate:#?}");
        // And a route that causes one is refused by the trial every gate uses.
        let before = board(&via(2, (20.0, 12.0), "\"F.Cu\" \"B.Cu\"", "C"));
        let after = before.trim_end().strip_suffix(')').unwrap().to_string() + &seg(9, (20.0, 10.0), (20.0, 12.0), "F.Cu", "A") + ")\n";
        let trial = crate::tools::pcb_routing::route_trial(&cli, &file, &before, &after, &[id(9)]).await.unwrap();
        assert!(!trial.passes(), "{}", trial.json());
    }
}
