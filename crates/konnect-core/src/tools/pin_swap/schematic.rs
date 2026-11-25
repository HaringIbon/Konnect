//! The schematic side of a pin swap (Pass 29): nets move by moving their
//! labels, never the symbol's pins (Altium's "swap net labels on the attached
//! wires", the choice it recommends for complex parts;
//! `altium-pin-pair-part-swapping`).
//!
//! Only the canonical attachment is handled, on the sheet given (the root
//! sheet of a flat design): a pin whose net is a single local or global label,
//! on the pin or at the end of an unbranched wire chain from it; or a free pin
//! (a no-connect flag, or nothing). Anything else (a junction, a second pin
//! on the chain, a power symbol, a hierarchical label) is refused before any
//! write, naming the pin.
//!
//! - Both pins labelled: the label texts trade places; geometry is kept.
//! - A net moves to a free pin: the no-connect there goes, and a 2.54 mm
//!   stub plus a copy of the net's label (same kind) is drawn in the pin's
//!   outward direction; the pin it left loses its stub and label and gets a
//!   no-connect.

use super::optimise::Changes;
use super::PadKey;
use konnect_sexp::schematic::{label_justify, pin_endpoint, pin_label_rotation, pin_outward_direction};
use konnect_sexp::writer::{find_balanced_block, find_block_starts, find_direct_child_blocks, new_uuid, SexpEdit};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const TOL: f64 = 0.01;
const STUB_MM: f64 = 2.54;

#[derive(Debug, Clone)]
struct Item {
    kind: String,
    start: usize,
    end: usize,
    pts: Vec<(f64, f64)>,
    text: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct PinSite {
    pub name: String,
    pub at: (f64, f64),
    pub outward: f64,
    pub label_rotation: f64,
}

#[derive(Debug, Clone)]
enum Attachment {
    Label { label: usize, wires: Vec<usize> },
    Free { no_connect: Option<usize> },
}

/// The schematic edit for a set of pad changes.
#[derive(Debug, Clone)]
pub(crate) struct SchematicPlan {
    pub new_content: String,
    pub edits: Vec<Value>,
}

fn same(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= TOL && (a.1 - b.1).abs() <= TOL
}

fn items(content: &str) -> Vec<Item> {
    let mut out = Vec::new();
    for (start, end) in find_direct_child_blocks(content, "kicad_sch") {
        let text = &content[start..end];
        let Ok(node) = konnect_sexp::parse_sexp(text) else { continue };
        let Some(kind) = node.get(0).and_then(|n| n.as_str()) else { continue };
        let (pts, label) = match kind {
            "wire" => (node.find("pts").map(|p| p.find_all("xy").iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect()).unwrap_or_default(), None),
            "label" | "global_label" | "hierarchical_label" | "no_connect" | "junction" => {
                let at = node.find("at").and_then(|a| Some((a.get_f64(1)?, a.get_f64(2)?)));
                (at.into_iter().collect(), node.get(1).and_then(|n| n.as_str()).map(str::to_string))
            }
            _ => continue,
        };
        out.push(Item { kind: kind.to_string(), start, end, pts, text: label });
    }
    out
}

/// Every placed pin of the sheet: `(ref, number)` → its site.
pub(crate) fn pin_sites(tree: &konnect_sexp::SexpNode) -> BTreeMap<PadKey, PinSite> {
    let mut out = BTreeMap::new();
    for (inst, pins) in crate::tools::placed_pins_by_reference(tree) {
        for (pin, t) in pins {
            out.insert(
                (inst.reference.clone(), pin.number.clone()),
                PinSite { name: pin.name.clone(), at: pin_endpoint(&pin, t), outward: pin_outward_direction(&pin, t), label_rotation: pin_label_rotation(&pin, t) },
            );
        }
    }
    out
}

/// The board net a label names on the root sheet: `/<text>` for a local
/// label, `<text>` for a global one (KiCad's netlist names).
fn label_net(item: &Item) -> String {
    let text = item.text.clone().unwrap_or_default();
    if item.kind == "label" {
        format!("/{text}")
    } else {
        text
    }
}

fn attachment(items: &[Item], sites: &BTreeMap<PadKey, PinSite>, key: &PadKey) -> Result<Attachment, String> {
    let name = format!("{}.{}", key.0, key.1);
    let site = sites.get(key).ok_or_else(|| format!("{name}: no such pin on this schematic sheet (only the sheet given is edited; parts on sub-sheets are not supported)"))?;
    let pins_at = |p: (f64, f64)| sites.iter().filter(|(k, s)| *k != key && same(s.at, p)).count();
    let at_point = |p: (f64, f64), kinds: &[&str]| -> Vec<usize> { items.iter().enumerate().filter(|(_, i)| kinds.contains(&i.kind.as_str()) && i.kind != "wire" && i.pts.first().is_some_and(|q| same(*q, p))).map(|(n, _)| n).collect() };
    let wire_ends_at = |p: (f64, f64), not: &[usize]| -> Vec<usize> { items.iter().enumerate().filter(|(n, i)| i.kind == "wire" && !not.contains(n) && i.pts.iter().any(|q| same(*q, p))).map(|(n, _)| n).collect() };
    let wire_through = |p: (f64, f64)| {
        items.iter().any(|i| i.kind == "wire" && i.pts.len() == 2 && !i.pts.iter().any(|q| same(*q, p)) && konnect_sexp::geometry::point_on_segment(p.0, p.1, i.pts[0].0, i.pts[0].1, i.pts[1].0, i.pts[1].1, TOL))
    };
    if pins_at(site.at) > 0 {
        return Err(format!("{name}: another pin sits on this pin's end; not a canonical label attachment"));
    }
    let mut point = site.at;
    let mut wires: Vec<usize> = Vec::new();
    loop {
        if !at_point(point, &["junction"]).is_empty() || wire_through(point) {
            return Err(format!("{name}: the wiring branches at ({}, {}); move this net by hand", point.0, point.1));
        }
        let labels = at_point(point, &["label", "global_label", "hierarchical_label"]);
        let ncs = at_point(point, &["no_connect"]);
        let next = wire_ends_at(point, &wires);
        if wires.is_empty() && point == site.at && labels.is_empty() && next.is_empty() {
            return Ok(Attachment::Free { no_connect: ncs.first().copied() });
        }
        if !ncs.is_empty() {
            return Err(format!("{name}: a no-connect flag on a wired pin; fix the schematic first"));
        }
        if point != site.at && pins_at(point) > 0 {
            return Err(format!("{name}: the wire from this pin reaches another pin; the net is not a label attachment"));
        }
        match (labels.len(), next.len()) {
            (1, 0) => {
                if items[labels[0]].kind == "hierarchical_label" {
                    return Err(format!("{name}: the net leaves the sheet through a hierarchical label; not supported"));
                }
                return Ok(Attachment::Label { label: labels[0], wires });
            }
            (0, 1) => {
                let w = next[0];
                wires.push(w);
                let pts = &items[w].pts;
                point = if same(pts[0], point) { *pts.last().unwrap_or(&point) } else { pts[0] };
                if wires.len() > 16 {
                    return Err(format!("{name}: the wire chain is too long"));
                }
            }
            (0, 0) => return Err(format!("{name}: a wire from this pin ends at ({}, {}) with no label", point.0, point.1)),
            _ => return Err(format!("{name}: several labels or wires meet at ({}, {})", point.0, point.1)),
        }
    }
}

/// Replace the first quoted string of a block (a label's text).
fn retext(block: &str, text: &str) -> String {
    let Some(open) = block.find('"') else { return block.to_string() };
    let mut i = open + 1;
    let bytes = block.as_bytes();
    while i < bytes.len() && bytes[i] != b'"' {
        i += if bytes[i] == b'\\' { 2 } else { 1 };
    }
    format!("{}\"{}\"{}", &block[..open], text.replace('\\', "\\\\").replace('"', "\\\""), &block[(i + 1).min(block.len())..])
}

/// A copy of a label block at another place: its own `(at …)`, justify and uuid.
fn relocated_label(block: &str, at: (f64, f64), rotation: f64) -> String {
    let mut out = block.to_string();
    if let Some(start) = out.find("(at ") {
        if let Some((s, e)) = find_balanced_block(&out, start) {
            out.replace_range(s..e, &format!("(at {} {} {})", fmt(at.0), fmt(at.1), fmt(rotation)));
        }
    }
    if let Some(start) = out.find("(justify ") {
        let word_start = start + "(justify ".len();
        let word_end = out[word_start..].find([' ', ')']).map_or(out.len(), |k| word_start + k);
        out.replace_range(word_start..word_end, label_justify(rotation));
    }
    if let Some(start) = out.find("(uuid ") {
        if let Some((s, e)) = find_balanced_block(&out, start) {
            out.replace_range(s..e, &format!("(uuid \"{}\")", new_uuid()));
        }
    }
    out
}

fn fmt(v: f64) -> String {
    let r = (v * 10000.0).round() / 10000.0;
    if r == r.trunc() { format!("{}", r as i64) } else { format!("{r}") }
}

fn direction(angle: f64) -> (f64, f64) {
    match angle.rem_euclid(360.0).round() as i64 {
        90 => (0.0, -1.0),
        180 => (-1.0, 0.0),
        270 => (0.0, 1.0),
        _ => (1.0, 0.0),
    }
}

/// Plan the schematic edit for `changes`. `board_before` is the net each
/// changed pad carries on the board now (`None`: free); the schematic must
/// agree with it, else the plan is refused (sync first).
pub(crate) fn plan(content: &str, changes: &Changes, board_before: &BTreeMap<PadKey, Option<String>>) -> Result<SchematicPlan, String> {
    let tree = konnect_sexp::parse_sexp(content).map_err(|e| format!("the schematic does not parse: {e}"))?;
    let items = items(content);
    let sites = pin_sites(&tree);
    let mut attach: BTreeMap<PadKey, Attachment> = BTreeMap::new();
    for key in changes.keys() {
        let a = attachment(&items, &sites, key)?;
        let name = format!("{}.{}", key.0, key.1);
        match (&a, board_before.get(key).cloned().flatten()) {
            (Attachment::Label { label, .. }, Some(net)) if label_net(&items[*label]) == net => {}
            (Attachment::Label { label, .. }, board) => {
                return Err(format!("{name}: the schematic names {} here, the board {}; they disagree: check_routability's resync_schematic action names the step that resyncs (never update_pcb_from_schematic after an undone swap)", label_net(&items[*label]), board.unwrap_or_else(|| "no net".into())))
            }
            (Attachment::Free { .. }, Some(net)) => return Err(format!("{name}: the board has {net} here, the schematic no label; they disagree: check_routability's resync_schematic action names the step that resyncs")),
            (Attachment::Free { .. }, None) => {}
        }
        attach.insert(key.clone(), a);
    }
    // The label each moved net comes from.
    let mut source: BTreeMap<String, usize> = BTreeMap::new();
    for (key, a) in &attach {
        if let (Attachment::Label { label, .. }, Some(net)) = (a, board_before.get(key).cloned().flatten()) {
            source.insert(net, *label);
        }
    }
    let mut edits: Vec<SexpEdit> = Vec::new();
    let mut inserts: Vec<String> = Vec::new();
    let mut report: Vec<Value> = Vec::new();
    let mut taken: BTreeSet<usize> = BTreeSet::new();
    for (key, new) in changes {
        let name = format!("{}.{}", key.0, key.1);
        let site = &sites[key];
        match (&attach[key], new) {
            (Attachment::Label { label, .. }, Some(net)) => {
                let from = *source.get(net).ok_or_else(|| format!("{name}: {net} is not on another changed pin, so it cannot move here"))?;
                if items[from].kind != items[*label].kind {
                    return Err(format!("{name}: {net} is a {} here and a {} on its pin; a swap keeps the label kind", items[*label].kind, items[from].kind));
                }
                let item = &items[*label];
                let text = items[from].text.clone().unwrap_or_default();
                edits.push(SexpEdit::replace(item.start, item.end, retext(&content[item.start..item.end], &text)));
                report.push(json!({"pin": name, "edit": "label renamed", "from": item.text, "to": text}));
            }
            (Attachment::Free { no_connect }, Some(net)) => {
                let from = *source.get(net).ok_or_else(|| format!("{name}: {net} is not on another changed pin, so it cannot move here"))?;
                let (dx, dy) = direction(site.outward);
                let end = (site.at.0 + dx * STUB_MM, site.at.1 + dy * STUB_MM);
                // The stub must land on empty sheet.
                let busy = items.iter().enumerate().any(|(n, i)| {
                    !taken.contains(&n)
                        && (i.pts.iter().any(|p| same(*p, end))
                            || (i.kind == "wire" && i.pts.len() == 2 && (konnect_sexp::geometry::point_on_segment(end.0, end.1, i.pts[0].0, i.pts[0].1, i.pts[1].0, i.pts[1].1, TOL))))
                }) || sites.iter().any(|(k, s)| k != key && (same(s.at, end) || konnect_sexp::geometry::point_on_segment(s.at.0, s.at.1, site.at.0, site.at.1, end.0, end.1, TOL)))
                    // Review M1: a label, junction or flag anchored anywhere
                    // on the stub joins it (the pin's own no-connect goes).
                    || items.iter().enumerate().any(|(n, i)| {
                        i.kind != "wire"
                            && Some(n) != *no_connect
                            && !taken.contains(&n)
                            && i.pts.first().is_some_and(|p| konnect_sexp::geometry::point_on_segment(p.0, p.1, site.at.0, site.at.1, end.0, end.1, TOL))
                    });
                if busy {
                    return Err(format!("{name}: the path or end of its 2.54 mm label stub (to ({}, {})) is taken by a label, junction, wire or pin, which would join it to another net; move {net} there by hand", fmt(end.0), fmt(end.1)));
                }
                if let Some(nc) = no_connect {
                    let (a, b) = with_leading_ws(content, items[*nc].start, items[*nc].end);
                    edits.push(SexpEdit::delete(a, b));
                    taken.insert(*nc);
                }
                inserts.push(konnect_sexp::schematic::format_wire(round(site.at.0), round(site.at.1), round(end.0), round(end.1)));
                inserts.push(relocated_label(&content[items[from].start..items[from].end], (round(end.0), round(end.1)), site.label_rotation));
                report.push(json!({"pin": name, "edit": "stub and label added", "net": net, "label_at": [round(end.0), round(end.1)]}));
            }
            (Attachment::Label { label, wires }, None) => {
                for &n in wires.iter().chain(std::iter::once(label)) {
                    let (a, b) = with_leading_ws(content, items[n].start, items[n].end);
                    edits.push(SexpEdit::delete(a, b));
                    taken.insert(n);
                }
                inserts.push(no_connect_block((round(site.at.0), round(site.at.1))));
                report.push(json!({"pin": name, "edit": "label and stub removed, no-connect added", "net": items[*label].text}));
            }
            (Attachment::Free { .. }, None) => {}
        }
    }
    // New items go just before the sheet's closing parenthesis.
    let root = find_block_starts(content, "kicad_sch").into_iter().next().ok_or("not a schematic")?;
    let (_, root_end) = find_balanced_block(content, root).ok_or("unbalanced schematic")?;
    if !inserts.is_empty() {
        let text: String = inserts.iter().map(|b| format!("\t{b}\n")).collect();
        edits.push(SexpEdit::insert(root_end - 1, text));
    }
    let new_content = konnect_sexp::writer::apply_edits(content.to_string(), edits);
    konnect_sexp::parse_sexp(&new_content).map_err(|e| format!("the edited schematic would not parse ({e}); nothing written"))?;
    Ok(SchematicPlan { new_content, edits: report })
}

/// A block's range widened to the whitespace and newline before it, so a
/// deletion leaves no blank line.
fn with_leading_ws(content: &str, start: usize, end: usize) -> (usize, usize) {
    let bytes = content.as_bytes();
    let mut s = start;
    while s > 0 && (bytes[s - 1] == b' ' || bytes[s - 1] == b'\t') {
        s -= 1;
    }
    if s > 0 && bytes[s - 1] == b'\n' {
        s -= 1;
    }
    (s, end)
}

fn no_connect_block(at: (f64, f64)) -> String {
    format!("(no_connect\n\t\t(at {} {})\n\t\t(uuid \"{}\")\n\t)", fmt(at.0), fmt(at.1), new_uuid())
}

fn round(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

/// After the edit: the net each changed pin now carries by Konnect's own
/// read (label → net, free pin → `None`), to compare with the plan and the
/// netlist export.
pub(crate) fn read_back(content: &str, keys: &[PadKey]) -> Result<BTreeMap<PadKey, Option<String>>, String> {
    let tree = konnect_sexp::parse_sexp(content).map_err(|e| e.to_string())?;
    let items = items(content);
    let sites = pin_sites(&tree);
    keys.iter()
        .map(|k| {
            Ok((
                k.clone(),
                match attachment(&items, &sites, k)? {
                    Attachment::Label { label, .. } => Some(label_net(&items[label])),
                    Attachment::Free { .. } => None,
                },
            ))
        })
        .collect()
}

/// KiCad's name for the net of a pin with a no-connect flag:
/// `unconnected-(<ref>-<pin name>-Pad<number>)`, without the name when the
/// pin has none (as the board's existing free pads show).
pub(crate) fn unconnected_name(key: &PadKey, pin_name: Option<&str>) -> String {
    match pin_name.filter(|n| !n.is_empty() && *n != "~") {
        Some(name) => format!("unconnected-({}-{}-Pad{})", key.0, name, key.1),
        None => format!("unconnected-({}-Pad{})", key.0, key.1),
    }
}
