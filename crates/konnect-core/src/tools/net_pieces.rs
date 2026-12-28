//! `check_net_pieces` and `list_far_parts`: what is really joined on a board,
//! and which small parts sit far from the pin they serve.
//!
//! KiCad's DRC stops listing unconnected items at 499 and shows a supply in
//! eight pieces as a few of them. Here each net's copper is split into the
//! pieces that touch ([`BoardCopper::islands`]), so the count has no ceiling
//! and a broken plane is seen as one.

use super::board_source::{board_source_schema, live_evidence, provenance, read_board, BoardRead, BoardSource};
use super::fanout::{outlines_meet, zone_layers, zone_outline, CopperPad};
use super::plane_status::{BoardCopper, NetIslands};
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, invalid_arg, opt_str_list, ToolContext, ToolDef};
use konnect_sexp::parser::{parse_sexp, SexpNode};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

type Pt = (f64, f64);

pub(crate) fn check_net_pieces_tool() -> ToolDef {
    tool!(
        "check_net_pieces",
        "Count what is not joined on a board, net by net, without KiCad DRC's ceiling of 499 \
         listed items. Splits each net's copper (pads, tracks, vias, zone fills) into the pieces \
         that touch, and reports the missing connections, the pads of each piece, loose copper \
         (tracks and vias that reach no pad; KiCad adds them to its unconnected count), and, for a \
         supply whose fills are in several pieces, where they come closest on one layer. Also \
         lists zones of different nets that overlap or touch with equal priority, which KiCad settles by \
         random identifiers. Zone fills are read as they stand: refill first. 'approximations' names \
         what this board holds that is not read in its true shape. Changes nothing.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                "nets": { "type": "array", "items": { "type": "string" }, "description": "Only these nets (default: every net with two pads or more)" },
                "without_fills_on": { "type": "array", "items": { "type": "string" }, "description": "Leave out the zone fills on these copper layers, to see what holds without them; '*' for all. Pads joined only by an outer-layer pour come apart when later tracks cut it: try ['F.Cu', 'B.Cu']." },
                "limit": { "type": "integer", "minimum": 1, "default": 30, "description": "Most nets to list, worst first. The totals always cover every net." },
                "board_source": board_source_schema()
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_check_net_pieces(args, ctx).await }
    )
}

pub(crate) fn list_far_parts_tool() -> ToolDef {
    tool!(
        "list_far_parts",
        "List two-pad parts by the extra line length their place costs, longest first: how far a \
         capacitor, pull resistor or feedback part sits from the pin it serves, and for a series \
         part the detour between the two pins it joins. The pin is the nearest on that net of any \
         part but a resistor or capacitor, so an inductor, fuse, diode or connector counts: see \
         'serves'. Pad centre to pad centre, straight line; \
         it judges nothing, because how far is too far depends on the part. Changes nothing.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                "min_mm": { "type": "number", "minimum": 0, "default": 0, "description": "Leave out parts with less extra length" },
                "rail_pads": { "type": "integer", "minimum": 2, "default": 8, "description": "A net with at least this many pads is a rail: where a part meets it does not matter while its other pad serves a pin" },
                "grounds": { "type": "array", "items": { "type": "string" }, "default": ["GND"], "description": "Ground nets, never the pin a part serves" },
                "limit": { "type": "integer", "minimum": 1, "default": 30 },
                "board_source": board_source_schema()
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_list_far_parts(args, ctx).await }
    )
}

/// Run `f` on the parsed board, live or saved, off the async threads: a dense
/// board takes a while.
async fn on_board<F>(args: &Value, ctx: &ToolContext, what: &str, f: F) -> anyhow::Result<CallToolResult>
where
    F: FnOnce(&SexpNode) -> Result<Value, CallToolResult> + Send + 'static,
{
    let board = get_path(args, "board")?;
    let source = match BoardSource::from_args(args) {
        Ok(source) => source,
        Err(refusal) => return Ok(refusal),
    };
    let read = read_board(ctx, &board, source, what, |client, document| client.save_document_to_string_in(document)).await?;
    let (text, sources, evidence) = match read {
        BoardRead::Live(text) => (text, "ipc", live_evidence()),
        BoardRead::Saved(saved) => (std::fs::read_to_string(&board)?, "saved_board", saved.evidence()),
        BoardRead::Refused(refusal) => return Ok(refusal),
    };
    let answer = tokio::task::spawn_blocking(move || {
        parse_sexp(&text).map(|tree| match tree.head() {
            // Its footprints are `module`s, which would read as no pads at all.
            Some("kicad_pcb") if tree.find("module").is_some() => {
                Err(invalid_arg("board", "is in the format of KiCad 5 or older: open and save it in KiCad 6 or later first"))
            }
            Some("kicad_pcb") => f(&tree),
            // Anything else has no copper, and "nothing missing" would be a lie.
            _ => Err(invalid_arg("board", "is not a KiCad board file")),
        })
    })
    .await??;
    Ok(match answer {
        Ok(mut body) => {
            provenance(&mut body, json!({ "copper": sources }), evidence);
            CallToolResult::json(&body)
        }
        Err(refusal) => refusal,
    })
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn pad_name(pad: &CopperPad) -> String {
    format!("{}.{}", pad.reference, pad.number)
}

fn polygon_area(points: &[Pt]) -> f64 {
    let next = points.iter().cycle().skip(1);
    points.iter().zip(next).map(|(a, b)| a.0 * b.1 - b.0 * a.1).sum::<f64>().abs() / 2.0
}

/// Pieces of a net that hold pads: root → the pads' names, largest first.
fn pad_pieces(islands: &NetIslands) -> Vec<(usize, Vec<String>)> {
    let mut pieces: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (pad, root) in islands.pads.iter().zip(&islands.pad_root) {
        pieces.entry(*root).or_default().push(pad_name(pad));
    }
    let mut pieces: Vec<_> = pieces.into_iter().collect();
    pieces.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.1.cmp(&b.1)));
    pieces
}

/// The narrowest gap found so far: length, its two ends, layer.
type Gap<'a> = (f64, Pt, Pt, &'a str);

/// Shorten `best` where outlines `a` and `b` come closer than it. Corners and
/// edges that cannot are skipped by their boxes.
fn narrow_gap<'a>(best: &mut Option<Gap<'a>>, a: &[Pt], b: &[Pt], layer: &'a str) {
    let limit = |best: &Option<Gap>| best.map_or(f64::INFINITY, |b| b.0);
    let start = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    let grow = |s: [f64; 4], p: &Pt| [s[0].min(p.0), s[1].min(p.1), s[2].max(p.0), s[3].max(p.1)];
    let to_box = |p: Pt, b: &[f64; 4]| (b[0] - p.0).max(p.0 - b[2]).max(0.0).hypot((b[1] - p.1).max(p.1 - b[3]).max(0.0));
    for (from, to, swapped) in [(a, b, false), (b, a, true)] {
        let whole = to.iter().fold(start, grow);
        for &p in from {
            if to_box(p, &whole) >= limit(best) {
                continue;
            }
            for (s, e) in to.iter().zip(to.iter().cycle().skip(1)) {
                if to_box(p, &grow(grow(start, s), e)) >= limit(best) {
                    continue;
                }
                let (dx, dy) = (e.0 - s.0, e.1 - s.1);
                let l2 = dx * dx + dy * dy;
                let t = if l2 > 0.0 { (((p.0 - s.0) * dx + (p.1 - s.1) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
                let q = (s.0 + t * dx, s.1 + t * dy);
                let gap = (p.0 - q.0).hypot(p.1 - q.1);
                if gap < limit(best) {
                    *best = Some(if swapped { (gap, q, p, layer) } else { (gap, p, q, layer) });
                }
            }
        }
    }
}

/// The net's fills grouped by the piece they belong to, and for each piece but
/// the largest the nearest fill of another piece on one of its own layers.
fn fill_gaps(islands: &NetIslands) -> Vec<Value> {
    let mut pieces: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, fill) in islands.fills.iter().enumerate() {
        pieces.entry(fill.root).or_default().push(i);
    }
    if pieces.len() < 2 {
        return Vec::new();
    }
    let area = |ids: &[usize]| ids.iter().map(|&i| polygon_area(&islands.fills[i].outline)).sum::<f64>();
    let mut pieces: Vec<(usize, Vec<usize>, f64)> = pieces.into_iter().map(|(r, ids)| { let a = area(&ids); (r, ids, a) }).collect();
    pieces.sort_by(|a, b| b.2.total_cmp(&a.2));
    pieces
        .iter()
        .enumerate()
        .map(|(rank, (root, ids, area))| {
            let layers: BTreeSet<&str> = ids.iter().map(|&i| islands.fills[i].layer.as_str()).collect();
            let pads = islands.pad_root.iter().filter(|r| *r == root).count();
            let mut entry = json!({ "layers": layers, "area_mm2": round3(*area), "pads": pads });
            if rank > 0 {
                let mut best: Option<Gap> = None;
                for &i in ids {
                    let own = &islands.fills[i];
                    for other in islands.fills.iter().filter(|o| o.root != *root && o.layer == own.layer) {
                        narrow_gap(&mut best, &own.outline, &other.outline, &own.layer);
                    }
                }
                entry["closest"] = match best {
                    Some((gap, p, q, layer)) => json!({
                        "layer": layer, "gap_mm": round3(gap),
                        "from": { "x": round3(p.0), "y": round3(p.1) }, "to": { "x": round3(q.0), "y": round3(q.1) }
                    }),
                    None => json!({ "note": "no other piece on the same layer: join it with a via" }),
                };
            }
            entry
        })
        .collect()
}

/// Copper zones of different nets that overlap or touch on a layer with one
/// priority: which of them yields there is random either way.
fn equal_priorities(tree: &SexpNode) -> Vec<Value> {
    struct Zone { net: String, name: String, priority: f64, layers: Vec<String>, outline: Vec<Pt> }
    let table = konnect_sexp::board::net_table(tree);
    let zones: Vec<Zone> = tree
        .find_all("zone")
        .into_iter()
        .filter(|z| z.find("keepout").is_none())
        // Teardrops are KiCad's own, drawn again with every fill.
        .filter(|z| z.find("attr").is_none_or(|a| a.find("teardrop").is_none()))
        .filter_map(|z| {
            Some(Zone {
                net: table.item_net(z).filter(|n| !n.is_empty())?,
                name: z.find_str("name").unwrap_or("").to_string(),
                priority: z.find_f64("priority").unwrap_or(0.0),
                layers: zone_layers(z),
                outline: zone_outline(z),
            })
        })
        .filter(|z| z.outline.len() >= 3)
        .collect();
    let covers = |layers: &[String], layer: &str| {
        layers.iter().any(|l| l == layer || l == "*.Cu" || (l == "F&B.Cu" && matches!(layer, "F.Cu" | "B.Cu")))
    };
    let mut out = Vec::new();
    for (i, a) in zones.iter().enumerate() {
        for b in zones[i + 1..].iter().filter(|b| b.net != a.net && b.priority == a.priority) {
            let shared: Vec<&String> = a.layers.iter().filter(|l| covers(&b.layers, l)).chain(b.layers.iter().filter(|l| covers(&a.layers, l))).collect();
            let shared: BTreeSet<&String> = shared.into_iter().collect();
            if !shared.is_empty() && outlines_meet(&a.outline, &b.outline, 0.0) {
                out.push(json!({ "nets": [a.net, b.net], "zones": [a.name, b.name], "priority": a.priority, "layers": shared }));
            }
        }
    }
    out
}

fn net_pieces(tree: &SexpNode, only: Option<&[String]>, skip: &[String], limit: usize) -> Result<Value, CallToolResult> {
    const PADS_SHOWN: usize = 12;
    let copper = BoardCopper::read(tree);
    let mut pads: BTreeMap<&str, usize> = BTreeMap::new();
    for net in copper.pads().iter().filter_map(|p| p.net.as_deref()).filter(|n| !n.is_empty()) {
        *pads.entry(net).or_default() += 1;
    }
    // KiCad stores the "/" inside a name as "{slash}" and shows it as "/".
    let shown = |net: &str| net.replace("{slash}", "/");
    let same = |a: &str, b: &str| a == b || shown(a) == shown(b);
    if let Some(unknown) = only.and_then(|only| only.iter().find(|n| !pads.keys().any(|p| same(p, n)))) {
        return Err(invalid_arg("nets", &format!("no pad on net '{unknown}'")));
    }
    let layers: Vec<&str> = tree.find("layers").and_then(SexpNode::children).unwrap_or_default().iter().filter_map(|l| l.get(1)?.as_str()).collect();
    if let Some(unknown) = skip.iter().find(|l| *l != "*" && !layers.contains(&l.as_str())) {
        return Err(invalid_arg("without_fills_on", &format!("the board has no layer '{unknown}'")));
    }
    let wanted = |net: &str| only.is_none_or(|only| only.iter().any(|n| same(n, net)));
    let (mut missing_total, mut checked, mut split_total, mut loose_total) = (0, 0, 0, 0);
    let mut rows: Vec<(usize, Value)> = Vec::new();
    // Nets with one pad or none have nothing to join, but may hold loose copper.
    let nets: BTreeSet<&str> = pads.keys().copied().chain(copper.routed_nets()).filter(|n| !n.is_empty() && wanted(n)).collect();
    for net in &nets {
        let count = pads.get(net).copied().unwrap_or(0);
        checked += usize::from(count >= 2);
        let islands = copper.islands_without(net, skip);
        let pieces = pad_pieces(&islands);
        let missing = pieces.len().saturating_sub(1);
        let fills = fill_gaps(&islands);
        missing_total += missing;
        // Tracks and vias that reach no pad. KiCad counts them as missing
        // connections too, though nothing there needs joining.
        let with_pads: BTreeSet<usize> = islands.pad_root.iter().copied().collect();
        let loose: BTreeSet<usize> = islands.anchors.iter().map(|a| a.1).filter(|r| !with_pads.contains(r)).collect();
        loose_total += loose.len();
        if missing == 0 && fills.is_empty() && loose.is_empty() {
            continue;
        }
        split_total += usize::from(missing > 0);
        let list: Vec<Value> = pieces
            .iter()
            .take(PADS_SHOWN)
            .map(|(_, names)| {
                let mut piece = json!({ "pad_count": names.len(), "pads": names.iter().take(PADS_SHOWN).collect::<Vec<_>>() });
                if names.len() > PADS_SHOWN {
                    piece["pads_not_shown"] = json!(names.len() - PADS_SHOWN);
                }
                piece
            })
            .collect();
        let mut row = json!({ "net": net, "pads": count, "missing_connections": missing });
        if !loose.is_empty() {
            row["loose_copper"] = json!(loose.len());
        }
        if missing > 0 {
            row["pieces"] = json!(list);
            if pieces.len() > PADS_SHOWN {
                row["pieces_not_shown"] = json!(pieces.len() - PADS_SHOWN);
            }
        }
        if !fills.is_empty() {
            row["fill_piece_count"] = json!(fills.len());
            row["fill_pieces"] = json!(fills.into_iter().take(PADS_SHOWN).collect::<Vec<_>>());
        }
        rows.push((missing, row));
    }
    rows.sort_by_key(|(missing, _)| std::cmp::Reverse(*missing));
    let not_shown = rows.len().saturating_sub(limit);
    // An unfilled zone joins nothing here, though it will once filled.
    let unfilled: BTreeSet<String> = {
        let table = konnect_sexp::board::net_table(tree);
        let zones = tree.find_all("zone").into_iter();
        let zones = zones.filter(|z| z.find("keepout").is_none() && z.find("filled_polygon").is_none());
        zones.filter_map(|z| table.item_net(z)).filter(|n| !n.is_empty() && wanted(n)).collect()
    };
    Ok(json!({
        "nets_checked": checked,
        "missing_connections": missing_total,
        "loose_copper": loose_total,
        "nets_not_joined": split_total,
        "fills_left_out_on": skip,
        "nets": rows.into_iter().take(limit).map(|(_, row)| row).collect::<Vec<_>>(),
        "nets_not_shown": not_shown,
        "nets_with_unfilled_zones": unfilled,
        "equal_priority_overlaps": equal_priorities(tree),
        "approximations": approximations(tree),
    }))
}

/// What on this board is not read in its true shape, so that a count near it
/// can be wrong. Empty for most boards.
fn approximations(tree: &SexpNode) -> Vec<String> {
    let mut found = Vec::new();
    let mut note = |count: usize, what: &str| {
        if count > 0 {
            found.push(format!("{count} {what}"));
        }
    };
    let on_copper = |node: &&SexpNode| node.find_str("layer").is_some_and(|l| l.ends_with(".Cu"));
    let drawings = ["gr_line", "gr_arc", "gr_rect", "gr_circle", "gr_poly", "gr_curve"];
    let drawn: usize = drawings.iter().map(|kind| tree.find_all(kind).iter().filter(|n| on_copper(n)).count()).sum();
    note(drawn, "copper drawing(s) are not read: pads joined only by one count as apart");
    let pads: Vec<&SexpNode> = konnect_sexp::board::footprints(tree).into_iter().flat_map(|f| f.find_all("pad")).collect();
    let having = |nodes: &[&SexpNode], key: &str| nodes.iter().filter(|n| n.find(key).is_some()).count();
    note(having(&pads, "chamfer_ratio"), "pad(s) with cut corners are read with whole ones: copper at the corner alone counts as joined");
    let vias = tree.find_all("via");
    note(having(&pads, "padstack") + having(&vias, "padstack"), "pad(s) or via(s) differ by layer and are read as one size on all");
    let trimmed = |nodes: &[&SexpNode]| nodes.iter().filter(|n| n.find("remove_unused_layers").is_some_and(|r| r.get(1).and_then(|v| v.as_str()) != Some("no"))).count();
    note(trimmed(&pads) + trimmed(&vias), "pad(s) or via(s) drop their ring on unused layers and are read with it: a track that reaches only a dropped ring counts as joined");
    found
}

async fn handle_check_net_pieces(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let (nets, skip) = match (opt_str_list(args, "nets"), opt_str_list(args, "without_fills_on")) {
        (Ok(nets), Ok(skip)) => (nets, skip.unwrap_or_default()),
        (Err(e), _) | (_, Err(e)) => return Ok(e),
    };
    if let Some(bad) = skip.iter().find(|l| *l != "*" && !l.ends_with(".Cu")) {
        return Ok(invalid_arg("without_fills_on", &format!("'{bad}' is not a copper layer such as 'F.Cu', or '*'")));
    }
    let limit = args["limit"].as_u64().unwrap_or(30) as usize;
    on_board(args, ctx, "copper connectivity", move |tree| net_pieces(tree, nets.as_deref(), &skip, limit)).await
}

fn far_parts(tree: &SexpNode, grounds: &[String], rail_pads: usize, min_mm: f64, limit: usize) -> Value {
    let pads = super::fanout::copper_pads(tree);
    let mut parts: BTreeMap<&str, Vec<&CopperPad>> = BTreeMap::new();
    let mut nets: BTreeMap<&str, Vec<&CopperPad>> = BTreeMap::new();
    for pad in &pads {
        parts.entry(&pad.reference).or_default().push(pad);
        if let Some(net) = pad.net.as_deref().filter(|n| !n.is_empty()) {
            nets.entry(net).or_default().push(pad);
        }
    }
    // A resistor or capacitor is not what another one serves; an inductor, a
    // fuse or a two-pin connector can be.
    let is_small = |reference: &str| {
        parts[reference].len() == 2 && matches!(reference.trim_end_matches(|c: char| c.is_ascii_digit()), "R" | "C")
    };
    let distance = |a: &CopperPad, b: &CopperPad| (a.center.0 - b.center.0).hypot(a.center.1 - b.center.1);
    // The pad a part's pad serves: the nearest on its net on a larger part,
    // or on any other part when the net has no larger one.
    let served = |pad: &CopperPad| -> Option<&CopperPad> {
        let others = nets.get(pad.net.as_deref()?)?.iter().copied().filter(|p| p.reference != pad.reference);
        others.min_by(|a, b| {
            let size = is_small(&a.reference).cmp(&is_small(&b.reference));
            size.then_with(|| distance(pad, a).total_cmp(&distance(pad, b)))
        })
    };
    let is_ground = |pad: &CopperPad| pad.net.as_deref().is_some_and(|n| grounds.iter().any(|g| g == n));
    let is_rail = |pad: &CopperPad| pad.net.as_deref().and_then(|n| nets.get(n)).is_some_and(|p| p.len() >= rail_pads);

    let mut rows: Vec<(f64, Value)> = Vec::new();
    let mut compared = 0;
    for (reference, pads) in &parts {
        let [a, b] = pads[..] else { continue };
        if a.net == b.net {
            continue;
        }
        let ends: Vec<&CopperPad> = [a, b].into_iter().filter(|p| !is_ground(p) && !is_rail(p)).collect();
        // Rail to ground (a decoupling capacitor) serves the rail's pin.
        let ends = if ends.is_empty() { [a, b].into_iter().filter(|p| !is_ground(p)).collect() } else { ends };
        let found: Vec<(&CopperPad, &CopperPad)> = ends.into_iter().filter_map(|p| Some((p, served(p)?))).collect();
        let (extra, kind) = match found[..] {
            [(p, q)] => (distance(p, q), "to_pin"),
            [(p, q), (r, s)] => ((distance(p, q) + distance(r, s) + distance(a, b) - distance(q, s)).max(0.0), "detour"),
            _ => continue,
        };
        compared += 1;
        if extra < min_mm {
            continue;
        }
        let serves: Vec<Value> = found
            .iter()
            .map(|(p, q)| json!({ "net": p.net, "pad": pad_name(p), "pin": pad_name(q), "distance_mm": round3(distance(p, q)) }))
            .collect();
        rows.push((extra, json!({ "reference": reference, "extra_mm": round3(extra), "kind": kind, "serves": serves })));
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    let found = rows.len();
    json!({
        "parts_compared": compared,
        "parts_found": found,
        "parts": rows.into_iter().take(limit).map(|(_, row)| row).collect::<Vec<_>>(),
    })
}

async fn handle_list_far_parts(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let grounds = match opt_str_list(args, "grounds") {
        Ok(grounds) => grounds.unwrap_or_else(|| vec!["GND".to_string()]),
        Err(e) => return Ok(e),
    };
    let rail_pads = args["rail_pads"].as_u64().unwrap_or(8) as usize;
    let limit = args["limit"].as_u64().unwrap_or(30) as usize;
    let min_mm = args["min_mm"].as_f64().unwrap_or(0.0);
    on_board(args, ctx, "pad positions", move |tree| Ok(far_parts(tree, &grounds, rail_pads, min_mm, limit))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(reference: &str, pads: &[(&str, f64, f64, &str)]) -> String {
        let pads: String = pads
            .iter()
            .map(|(n, x, y, net)| format!("(pad \"{n}\" smd rect (at {x} {y}) (size 1 1) (layers \"F.Cu\") (net \"{net}\"))"))
            .collect();
        format!("(footprint \"F\" (layer \"F.Cu\") (at 0 0) (property \"Reference\" \"{reference}\") {pads})")
    }
    fn track(x1: f64, x2: f64, y: f64, net: &str) -> String {
        format!("(segment (start {x1} {y}) (end {x2} {y}) (width 0.2) (layer \"F.Cu\") (net \"{net}\"))")
    }
    /// A zone over x1..x2, y 0..10, filled with one rectangle per range.
    fn zone(net: &str, priority: u32, layer: &str, x1: f64, x2: f64, fills: &[(f64, f64)]) -> String {
        let rect = |a: f64, b: f64| format!("(pts (xy {a} 0) (xy {b} 0) (xy {b} 10) (xy {a} 10))");
        let fills: String = fills.iter().map(|(a, b)| format!("(filled_polygon (layer \"{layer}\") {})", rect(*a, *b))).collect();
        format!("(zone (net \"{net}\") (net_name \"{net}\") (layer \"{layer}\") (priority {priority}) (polygon {}) {fills})", rect(x1, x2))
    }
    fn board(items: &[String]) -> SexpNode {
        parse_sexp(&format!(
            "(kicad_pcb (version 20241229) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (2 \"B.Cu\" signal)) {})",
            items.concat()
        ))
        .unwrap()
    }
    fn pieces(tree: &SexpNode, skip: &[&str]) -> Value {
        let skip: Vec<String> = skip.iter().map(|s| s.to_string()).collect();
        net_pieces(tree, None, &skip, 30).unwrap()
    }

    #[test]
    fn missing_connections_are_counted_per_net() {
        let tree = board(&[
            part("U1", &[("1", 0.0, 0.0, "A"), ("2", 0.0, 5.0, "B"), ("3", 0.0, 9.0, "LONE")]),
            part("U2", &[("1", 10.0, 0.0, "A"), ("2", 10.0, 5.0, "B")]),
            part("U3", &[("1", 20.0, 0.0, "A")]),
            track(0.0, 10.0, 0.0, "A"),
            track(0.0, 9.0, 5.0, "B"),
            track(3.0, 6.0, 8.0, "B"),
            track(3.0, 6.0, 9.0, "LONE"),
            track(3.0, 6.0, 12.0, "NO_PADS"),
        ]);
        let body = pieces(&tree, &[]);
        assert_eq!((&body["nets_checked"], &body["missing_connections"]), (&json!(2), &json!(2)), "{body}");
        assert_eq!(body["loose_copper"], 3, "{body}");
        let a = body["nets"].as_array().unwrap().iter().find(|n| n["net"] == "A").unwrap();
        assert_eq!(a["pieces"][0]["pads"], json!(["U1.1", "U2.1"]));
        assert_eq!(a["pieces"][1]["pads"], json!(["U3.1"]));
        assert!(net_pieces(&tree, Some(&["NOPE".to_string()]), &[], 30).is_err());
    }

    /// Copper that KiCad leaves apart must not count as joined.
    #[test]
    fn copper_that_only_abuts_is_apart() {
        let missing = |track_end: f64| {
            let tree = board(&[part("U1", &[("1", 0.0, 0.0, "A")]), part("U2", &[("1", 10.0, 0.0, "A")]), track(0.0, track_end, 0.0, "A")]);
            pieces(&tree, &[])["missing_connections"].clone()
        };
        // The pad starts at 9.5; the track's round end reaches 0.1 further.
        assert_eq!(missing(9.41), 0);
        assert_eq!(missing(9.4), 1, "abutting");
        assert_eq!(missing(9.3995), 1, "half a micrometre short");
        // An exposed pad with a tab on its edge, as on the TPS2561: one piece.
        let tab = "(footprint \"F\" (layer \"F.Cu\") (at 0 0) (property \"Reference\" \"U3\") (pad \"11\" smd rect (at 0 0) (size 1.65 2.4) (layers \"F.Cu\") (net \"A\")) (pad \"11\" smd rect (at -0.25 -1.55) (size 0.28 0.7) (layers \"F.Cu\") (net \"A\")))";
        assert_eq!(pieces(&board(&[tab.to_string()]), &[])["missing_connections"], 0);
    }

    /// A half circle of 15 mm radius: eight chords stray 0.29 mm from it.
    #[test]
    fn an_arc_is_followed_closely() {
        let arc = "(arc (start -15 0) (mid 0 -15) (end 15 0) (width 0.2) (layer \"F.Cu\") (net \"A\"))".to_string();
        let angle = std::f64::consts::PI / 16.0; // midway along the first of eight chords
        let at = |r: f64| (-r * angle.cos(), -r * angle.sin());
        let missing = |r: f64| {
            let (x, y) = at(r);
            let stray = format!("(segment (start {x} {y}) (end {} {}) (width 0.02) (layer \"F.Cu\") (net \"A\"))", x * 1.2, y * 1.2);
            let pad = part("U2", &[("1", x * 1.2, y * 1.2, "A")]);
            let tree = board(&[part("U1", &[("1", -15.0, 0.0, "A")]), arc.clone(), stray, pad]);
            pieces(&tree, &[])["missing_connections"].clone()
        };
        assert_eq!(missing(15.05), 0);
        assert_eq!(missing(15.2), 1);
    }

    #[test]
    fn names_layers_and_shapes_it_cannot_take_literally_are_handled() {
        let tree = board(&[
            part("U1", &[("1", 0.0, 0.0, "/A{slash}B"), ("2", 5.0, 0.0, "/A{slash}B")]),
            "(gr_line (start 0 0) (end 5 0) (stroke (width 0.2) (type solid)) (layer \"F.Cu\") (net \"/A{slash}B\"))".to_string(),
        ]);
        let body = net_pieces(&tree, Some(&["/A/B".to_string()]), &[], 30).unwrap();
        assert_eq!(body["nets_checked"], 1);
        assert!(body["approximations"][0].as_str().unwrap().contains("copper drawing"), "{body}");
        assert!(net_pieces(&tree, None, &["Foo.Cu".to_string()], 30).is_err());
        let plain = board(&[part("U1", &[("1", 0.0, 0.0, "A")])]);
        assert_eq!(pieces(&plain, &[])["approximations"], json!([]));
    }

    #[tokio::test]
    async fn a_file_that_is_no_board_is_refused() {
        use crate::{router::ToolRouter, tools::ServerConfig};
        let file = tempfile::NamedTempFile::new().unwrap();
        let ctx = ToolContext::new(ServerConfig::default(), std::sync::Arc::new(ToolRouter::new()));
        for text in ["hello", "(kicad_sch (version 1))", "(kicad_pcb (version 20171130) (module R (layer F.Cu)))"] {
            std::fs::write(file.path(), text).unwrap();
            let args = json!({ "board": file.path(), "board_source": "saved" });
            assert!(handle_check_net_pieces(&args, &ctx).await.unwrap().is_error, "{text}");
            assert!(handle_list_far_parts(&args, &ctx).await.unwrap().is_error, "{text}");
        }
    }

    /// More open nets than KiCad lists.
    #[test]
    fn the_count_has_no_ceiling() {
        let items: Vec<String> = (0..600)
            .map(|i| {
                let (net, x) = (format!("N{i}"), i as f64 * 3.0);
                part(&format!("R{i}"), &[("1", x, 0.0, &net), ("2", x, 5.0, &net)])
            })
            .collect();
        let body = pieces(&board(&items), &[]);
        assert_eq!(body["missing_connections"], 600);
        assert_eq!(body["nets_not_shown"], 570);
    }

    #[test]
    fn a_plane_in_two_pieces_says_where_they_come_closest() {
        let pads = part("U1", &[("1", 2.0, 5.0, "+3V3"), ("2", 18.0, 5.0, "+3V3")]);
        let split = board(&[pads.clone(), zone("+3V3", 0, "F.Cu", 0.0, 20.0, &[(0.0, 9.0), (9.4, 20.0)])]);
        let body = pieces(&split, &[]);
        let net = &body["nets"][0];
        assert_eq!(net["missing_connections"], 1, "{body}");
        assert_eq!(net["fill_piece_count"], 2);
        assert_eq!(net["fill_pieces"][1]["closest"]["gap_mm"], 0.4);
        assert_eq!(net["fill_pieces"][1]["closest"]["to"]["x"], 9.4);

        let whole = board(&[pads, zone("+3V3", 0, "F.Cu", 0.0, 20.0, &[(0.0, 20.0)])]);
        assert_eq!(pieces(&whole, &[])["missing_connections"], 0);
        // Only the outer pour joins them.
        assert_eq!(pieces(&whole, &["F.Cu"])["missing_connections"], 1);
        assert_eq!(pieces(&whole, &["*"])["missing_connections"], 1);
        assert_eq!(pieces(&whole, &["B.Cu"])["missing_connections"], 0);
    }

    /// The quick test must agree with the measured distance, or a net is
    /// called joined or open by its shape.
    #[test]
    fn the_quick_contact_test_agrees_with_the_distance() {
        use crate::tools::fanout::polygon_distance;
        let mut seed = 7u64;
        let mut random = |scale: f64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 40) as f64 / (1u64 << 24) as f64 * scale
        };
        let (mut met, mut apart) = (0, 0);
        for _ in 0..3000 {
            let mut shape = || -> Vec<Pt> {
                let (cx, cy, size) = (random(10.0), random(10.0), 0.2 + random(4.0));
                // A via is one point three times, a track there and back.
                match random(6.0) as usize {
                    0 => return vec![(cx, cy); 3],
                    1 => return vec![(cx, cy), (cx + size, cy + size / 2.0), (cx, cy)],
                    _ => {}
                }
                let corners = 3 + random(6.0) as usize;
                (0..corners)
                    .map(|k| {
                        let (angle, r) = (std::f64::consts::TAU * k as f64 / corners as f64, size * (0.4 + random(0.6)));
                        (cx + r * angle.cos(), cy + r * angle.sin())
                    })
                    .collect()
            };
            let (a, b) = (shape(), shape());
            let reach = random(0.5);
            let distance = polygon_distance(&a, &b);
            assert_eq!(outlines_meet(&a, &b, reach), distance <= reach, "{a:?} {b:?} {reach} {distance}");
            assert!(!outlines_meet(&a, &b, -reach - 1e-9));
            if distance > 0.0 {
                let mut gap = None;
                narrow_gap(&mut gap, &a, &b, "F.Cu");
                assert!((gap.unwrap().0 - distance).abs() < 1e-9);
                apart += 1;
            } else {
                met += 1;
            }
        }
        assert!(met > 300 && apart > 300, "{met} {apart}");
    }

    #[test]
    fn an_unfilled_zone_is_named() {
        let tree = board(&[part("U1", &[("1", 2.0, 5.0, "GND"), ("2", 18.0, 5.0, "GND")]), zone("GND", 0, "F.Cu", 0.0, 20.0, &[])]);
        assert_eq!(pieces(&tree, &[])["nets_with_unfilled_zones"], json!(["GND"]));
    }

    #[test]
    fn only_overlaps_kicad_settles_at_random_are_listed() {
        let overlaps = |second: String| {
            let tree = board(&[zone("A", 1, "In1.Cu", 0.0, 10.0, &[]), second]);
            equal_priorities(&tree).len()
        };
        assert_eq!(overlaps(zone("B", 1, "In1.Cu", 5.0, 15.0, &[])), 1);
        assert_eq!(overlaps(zone("B", 2, "In1.Cu", 5.0, 15.0, &[])), 0, "another priority");
        assert_eq!(overlaps(zone("B", 1, "F.Cu", 5.0, 15.0, &[])), 0, "another layer");
        assert_eq!(overlaps(zone("B", 1, "In1.Cu", 11.0, 15.0, &[])), 0, "apart");
        assert_eq!(overlaps(zone("A", 1, "In1.Cu", 5.0, 15.0, &[])), 0, "one net");
    }

    #[test]
    fn far_parts_are_measured_to_the_pin_they_serve() {
        let tree = board(&[
            part("U1", &[("1", 0.0, 0.0, "VCC"), ("2", 0.0, 2.0, "FB"), ("3", 0.0, 4.0, "GND"), ("4", 0.0, 6.0, "OUT")]),
            part("U2", &[("1", 40.0, 6.0, "IN"), ("2", 40.0, 8.0, "VCC"), ("3", 40.0, 9.0, "GND")]),
            // Decoupling, 3 mm from U1.1.
            part("C1", &[("1", 3.0, 0.0, "VCC"), ("2", 4.0, 0.0, "GND")]),
            // Feedback, 10 mm from U1.2; its rail end does not count.
            part("R1", &[("1", 10.0, 2.0, "FB"), ("2", 11.0, 2.0, "VCC")]),
            // In line between U1.4 and U2.1: no detour.
            part("R2", &[("1", 20.0, 6.0, "OUT"), ("2", 21.0, 6.0, "IN")]),
        ]);
        let body = far_parts(&tree, &["GND".to_string()], 4, 0.0, 30);
        let rows: Vec<(&str, f64)> = body["parts"].as_array().unwrap().iter().map(|p| (p["reference"].as_str().unwrap(), p["extra_mm"].as_f64().unwrap())).collect();
        assert_eq!(rows, [("R1", 10.0), ("C1", 3.0), ("R2", 0.0)], "{body}");
        assert_eq!(body["parts"][0]["serves"][0]["pin"], "U1.2");
        assert_eq!(far_parts(&tree, &["GND".to_string()], 4, 5.0, 30)["parts_found"], 1);
    }
}
