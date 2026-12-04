//! The `overlay` mode of `render_board_png` (Pass 36): courtyard, fab and
//! Edge.Cuts outlines drawn over the copper, optional reference labels in a
//! stroke font (the PNG rasteriser refuses `<text>`), net highlighting with
//! the rest dimmed, and courtyards coloured by the 3D-model fit verdict.
//!
//! Everything is drawn in board millimetres inside one
//! `<g transform="translate(-origin)">`, so the reply's `px_per_mm` and
//! `region_mm` still map pixels to board coordinates.

use crate::mcp::protocol::CallToolResult;
use crate::tools::invalid_arg;
use crate::tools::model_fit::Verdict;
use konnect_sexp::geometry::transform_pad;
use konnect_sexp::SexpNode;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

pub(crate) const NET_COLOURS: &[&str] = &["#ffd84a", "#4ad9ff", "#ff6bd6", "#7dff6b", "#ff9a3c", "#b28cff", "#ffffff", "#ff5c5c"];
const COURTYARD: &str = "#d38cff";
const FAB: &str = "#8fb3d9";
const EDGE: &str = "#f2d544";
const FIT_FAIL: &str = "#ff3030";
const FIT_STAND_IN: &str = "#ff9f1c";
const FIT_UNVERIFIED: &str = "#4fc3f7";
const LABEL: &str = "#f4f4f4";

pub(crate) fn schema() -> Value {
    json!({
        "type": ["boolean", "object"],
        "description": "Draw outlines over the copper. true = the default outlines (courtyard, fab, edge); an object picks them, any key turns the overlay on and omitted keys use their defaults.",
        "properties": {
            "courtyard": { "type": "boolean", "default": true, "description": "Footprint courtyards" },
            "fab": { "type": "boolean", "default": true, "description": "Footprint fab outlines (the part's body)" },
            "edge": { "type": "boolean", "default": true, "description": "Edge.Cuts" },
            "labels": { "type": "boolean", "default": false, "description": "Reference designators at each footprint" },
            "nets": { "type": "array", "items": { "type": "string" }, "maxItems": 8, "description": "Highlight these nets' tracks, vias, pads and zone fills in distinct colours; everything else is dimmed" },
            "model_fit": { "type": "boolean", "default": false, "description": "Run check_model_fit and colour courtyards: red = the model does not fit or is missing/unreadable, orange = a declared stand-in, light blue = fits but its source is not declared (undeclared) or it has no STEP to check (unsupported)" },
            "model_vars": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Path variables for model_fit, as check_model_fit's model_vars" }
        },
        "additionalProperties": false
    })
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    pub courtyard: bool,
    pub fab: bool,
    pub edge: bool,
    pub labels: bool,
    pub nets: Vec<String>,
    pub model_fit: bool,
    pub model_vars: BTreeMap<String, String>,
}

/// `None` when the call asks for no overlay.
pub(crate) fn parse(args: &Value) -> Result<Option<Options>, CallToolResult> {
    let o = match args.get("overlay") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Bool(true)) => return Ok(Some(Options { courtyard: true, fab: true, edge: true, ..Default::default() })),
        Some(Value::Object(o)) => o,
        Some(_) => return Err(invalid_arg("overlay", "must be an object (or true for the default outlines)")),
    };
    let known = ["courtyard", "fab", "edge", "labels", "nets", "model_fit", "model_vars"];
    if let Some(k) = o.keys().find(|k| !known.contains(&k.as_str())) {
        return Err(invalid_arg("overlay", &format!("unknown key '{k}'; known: {}", known.join(", "))));
    }
    let flag = |k: &str, d: bool| o.get(k).and_then(Value::as_bool).unwrap_or(d);
    let nets: Vec<String> = match o.get("nets") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Some(_) => return Err(invalid_arg("overlay", "nets must be an array of net names")),
    };
    if nets.len() > NET_COLOURS.len() {
        return Err(invalid_arg("overlay", &format!("at most {} nets can be told apart", NET_COLOURS.len())));
    }
    let mut model_vars = BTreeMap::new();
    match o.get("model_vars") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            for (k, v) in m {
                let Some(s) = v.as_str() else {
                    return Err(invalid_arg("overlay", &format!("model_vars.{k} must be a string (a directory)")));
                };
                model_vars.insert(k.clone(), s.to_string());
            }
        }
        Some(_) => return Err(invalid_arg("overlay", "model_vars must be an object of variable -> directory")),
    }
    Ok(Some(Options {
        courtyard: flag("courtyard", true),
        fab: flag("fab", true),
        edge: flag("edge", true),
        labels: flag("labels", false),
        nets,
        model_fit: flag("model_fit", false),
        model_vars,
    }))
}

// ─── Geometry helpers ───────────────────────────────────────────────────────

fn pt(node: &SexpNode, tag: &str) -> Option<(f64, f64)> {
    let p = node.find(tag)?;
    Some((p.get_f64(1)?, p.get_f64(2)?))
}

/// Points along the arc start → mid → end (KiCad's three-point arc).
pub(crate) fn arc_points(s: (f64, f64), m: (f64, f64), e: (f64, f64)) -> Vec<(f64, f64)> {
    let d = 2.0 * (s.0 * (m.1 - e.1) + m.0 * (e.1 - s.1) + e.0 * (s.1 - m.1));
    if d.abs() < 1e-12 {
        return vec![s, e];
    }
    let sq = |p: (f64, f64)| p.0 * p.0 + p.1 * p.1;
    let cx = (sq(s) * (m.1 - e.1) + sq(m) * (e.1 - s.1) + sq(e) * (s.1 - m.1)) / d;
    let cy = (sq(s) * (e.0 - m.0) + sq(m) * (s.0 - e.0) + sq(e) * (m.0 - s.0)) / d;
    let r = (s.0 - cx).hypot(s.1 - cy);
    let ang = |p: (f64, f64)| (p.1 - cy).atan2(p.0 - cx);
    let (a0, am, a1) = (ang(s), ang(m), ang(e));
    let tau = std::f64::consts::TAU;
    let norm = |a: f64| a.rem_euclid(tau);
    // Sweep from a0 towards a1 in the direction that passes am.
    let ccw = norm(am - a0) < norm(a1 - a0);
    let sweep = if ccw { norm(a1 - a0) } else { -norm(a0 - a1) };
    let n = ((sweep.abs() / tau) * 48.0).ceil().max(2.0) as usize;
    (0..=n).map(|i| {
        let a = a0 + sweep * i as f64 / n as f64;
        (cx + r * a.cos(), cy + r * a.sin())
    }).collect()
}

fn circle_points(c: (f64, f64), r: f64) -> Vec<(f64, f64)> {
    (0..=48).map(|i| {
        let a = std::f64::consts::TAU * i as f64 / 48.0;
        (c.0 + r * a.cos(), c.1 + r * a.sin())
    }).collect()
}

/// Polylines of one graphic item (`fp_*` or `gr_*`), in its own frame.
fn graphic_polylines(item: &SexpNode) -> Vec<Vec<(f64, f64)>> {
    let head = item.head().unwrap_or_default();
    let kind = head.trim_start_matches("fp_").trim_start_matches("gr_");
    match kind {
        "line" => match (pt(item, "start"), pt(item, "end")) {
            (Some(a), Some(b)) => vec![vec![a, b]],
            _ => vec![],
        },
        "rect" => match (pt(item, "start"), pt(item, "end")) {
            (Some(a), Some(b)) => vec![vec![a, (b.0, a.1), b, (a.0, b.1), a]],
            _ => vec![],
        },
        "arc" => match (pt(item, "start"), pt(item, "mid"), pt(item, "end")) {
            (Some(s), Some(m), Some(e)) => vec![arc_points(s, m, e)],
            _ => vec![],
        },
        "circle" => match (pt(item, "center"), pt(item, "end")) {
            (Some(c), Some(e)) => vec![circle_points(c, (e.0 - c.0).hypot(e.1 - c.1))],
            _ => vec![],
        },
        "poly" => {
            let pts: Vec<(f64, f64)> = item
                .find("pts")
                .map(|l| l.find_all("xy").into_iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect())
                .unwrap_or_default();
            if pts.len() < 2 {
                vec![]
            } else {
                let mut closed = pts.clone();
                closed.push(pts[0]);
                vec![closed]
            }
        }
        _ => vec![],
    }
}

fn path_d(lines: &[Vec<(f64, f64)>]) -> String {
    let mut d = String::new();
    for l in lines {
        for (i, p) in l.iter().enumerate() {
            let _ = write!(d, "{}{:.4} {:.4} ", if i == 0 { "M" } else { "L" }, p.0, p.1);
        }
    }
    d
}

// ─── Stroke font ────────────────────────────────────────────────────────────

/// A small stroke font on a 4 × 6 grid (Y down): reference designators only.
fn glyph(c: char) -> &'static str {
    match c.to_ascii_uppercase() {
        '0' => "0,0 4,0 4,6 0,6 0,0;0,6 4,0",
        '1' => "1,1 2,0 2,6;1,6 3,6",
        '2' => "0,1 1,0 3,0 4,1 4,2 0,6 4,6",
        '3' => "0,0 4,0 2,2 3,2 4,3 4,5 3,6 1,6 0,5",
        '4' => "3,6 3,0 0,4 4,4",
        '5' => "4,0 0,0 0,3 3,3 4,4 4,5 3,6 0,6",
        '6' => "4,0 1,0 0,1 0,5 1,6 3,6 4,5 4,4 3,3 0,3",
        '7' => "0,0 4,0 1,6",
        '8' => "1,0 3,0 4,1 4,2 3,3 1,3 0,2 0,1 1,0;1,3 0,4 0,5 1,6 3,6 4,5 4,4 3,3",
        '9' => "4,3 1,3 0,2 0,1 1,0 3,0 4,1 4,5 3,6 0,6",
        'A' => "0,6 0,2 2,0 4,2 4,6;0,4 4,4",
        'B' => "0,0 0,6 3,6 4,5 4,4 3,3 0,3;0,0 3,0 4,1 4,2 3,3",
        'C' => "4,0 1,0 0,1 0,5 1,6 4,6",
        'D' => "0,0 0,6 2,6 4,4 4,2 2,0 0,0",
        'E' => "4,0 0,0 0,6 4,6;0,3 3,3",
        'F' => "4,0 0,0 0,6;0,3 3,3",
        'G' => "4,1 3,0 1,0 0,1 0,5 1,6 3,6 4,5 4,3 2,3",
        'H' => "0,0 0,6;4,0 4,6;0,3 4,3",
        'I' => "1,0 3,0;2,0 2,6;1,6 3,6",
        'J' => "4,0 4,5 3,6 1,6 0,5",
        'K' => "0,0 0,6;4,0 0,4;1,3 4,6",
        'L' => "0,0 0,6 4,6",
        'M' => "0,6 0,0 2,3 4,0 4,6",
        'N' => "0,6 0,0 4,6 4,0",
        'O' => "1,0 3,0 4,1 4,5 3,6 1,6 0,5 0,1 1,0",
        'P' => "0,6 0,0 3,0 4,1 4,2 3,3 0,3",
        'Q' => "1,0 3,0 4,1 4,5 3,6 1,6 0,5 0,1 1,0;2,4 4,6",
        'R' => "0,6 0,0 3,0 4,1 4,2 3,3 0,3;2,3 4,6",
        'S' => "4,1 3,0 1,0 0,1 0,2 1,3 3,3 4,4 4,5 3,6 1,6 0,5",
        'T' => "0,0 4,0;2,0 2,6",
        'U' => "0,0 0,5 1,6 3,6 4,5 4,0",
        'V' => "0,0 2,6 4,0",
        'W' => "0,0 1,6 2,3 3,6 4,0",
        'X' => "0,0 4,6;4,0 0,6",
        'Y' => "0,0 2,3 4,0;2,3 2,6",
        'Z' => "0,0 4,0 0,6 4,6",
        '-' => "1,3 3,3",
        '+' => "0,3 4,3;2,1 2,5",
        '_' => "0,6 4,6",
        '.' => "2,5.4 2,6",
        '/' => "0,6 4,0",
        ' ' => "",
        _ => "0,1 1,0 3,0 4,1 4,2 2,3 2,4;2,5.4 2,6",
    }
}

/// SVG path data for `text` centred on `at`, cap height `h` mm.
pub(crate) fn text_path(text: &str, at: (f64, f64), h: f64) -> String {
    let s = h / 6.0;
    let advance = 5.5 * s;
    let width = advance * text.chars().count() as f64 - 1.5 * s;
    let (x0, y0) = (at.0 - width / 2.0, at.1 - h / 2.0);
    let mut lines = Vec::new();
    for (i, c) in text.chars().enumerate() {
        let gx = x0 + advance * i as f64;
        for stroke in glyph(c).split(';').filter(|s| !s.is_empty()) {
            let pts: Vec<(f64, f64)> = stroke
                .split_whitespace()
                .filter_map(|p| {
                    let (x, y) = p.split_once(',')?;
                    Some((gx + x.parse::<f64>().ok()? * s, y0 + y.parse::<f64>().ok()? * s))
                })
                .collect();
            lines.push(pts);
        }
    }
    path_d(&lines)
}

// ─── The overlay ────────────────────────────────────────────────────────────

fn pad_shape_svg(pad: &SexpNode, fp_at: (f64, f64), fp_rot: f64, fill: &str) -> Option<String> {
    let at = pad.find("at")?;
    let (lx, ly) = (at.get_f64(1)?, at.get_f64(2)?);
    let angle = at.get_f64(3).unwrap_or(0.0);
    let size = pad.find("size")?;
    let (w, h) = (size.get_f64(1)?, size.get_f64(2)?);
    let (x, y) = transform_pad(lx, ly, fp_at.0, fp_at.1, fp_rot);
    let shape = pad.get(3).and_then(SexpNode::as_str).unwrap_or("rect");
    let r = match shape {
        "circle" => w / 2.0,
        "oval" => w.min(h) / 2.0,
        "roundrect" => w.min(h) * pad.find("roundrect_rratio").and_then(|n| n.get_f64(1)).unwrap_or(0.25),
        _ => 0.0,
    };
    // KiCad angles turn counter-clockwise on a Y-down screen; SVG's turn clockwise.
    Some(format!(
        "<rect x=\"{:.4}\" y=\"{:.4}\" width=\"{w:.4}\" height=\"{h:.4}\" rx=\"{r:.4}\" fill=\"{fill}\" transform=\"rotate({:.3} {x:.4} {y:.4})\"/>",
        x - w / 2.0,
        y - h / 2.0,
        -angle
    ))
}

/// Build the overlay's SVG fragment and its legend.
pub(crate) fn build(
    tree: &SexpNode,
    origin: (f64, f64),
    view: (f64, f64, f64, f64),
    px_per_mm: f64,
    opts: &Options,
    verdicts: &HashMap<String, Verdict>,
) -> (String, Value) {
    let line = |px: f64, min_mm: f64| (px / px_per_mm).max(min_mm);
    let mut out = format!("\n<g id=\"konnect-overlay\" transform=\"translate({:.4} {:.4})\" fill=\"none\" stroke-linecap=\"round\" stroke-linejoin=\"round\">", -origin.0, -origin.1);
    let mut legend = serde_json::Map::new();
    let nets = konnect_sexp::board::net_table(tree);

    // Net highlighting: dim everything drawn so far, then repaint the nets.
    if !opts.nets.is_empty() {
        let _ = write!(out, "<rect x=\"{:.4}\" y=\"{:.4}\" width=\"{:.4}\" height=\"{:.4}\" fill=\"#0b1626\" fill-opacity=\"0.72\"/>", view.0 + origin.0, view.1 + origin.1, view.2, view.3);
        let colour: HashMap<&str, &str> = opts.nets.iter().map(String::as_str).zip(NET_COLOURS.iter().copied()).collect();
        let mut counts: BTreeMap<&str, [usize; 4]> = opts.nets.iter().map(|n| (n.as_str(), [0; 4])).collect();
        for z in tree.find_all("zone") {
            let Some(net) = nets.item_net(z) else { continue };
            let Some(&c) = colour.get(net.as_str()) else { continue };
            for fp in z.find_all("filled_polygon") {
                let lines = graphic_polylines_from_pts(fp);
                if !lines.is_empty() {
                    let _ = write!(out, "<path d=\"{}\" fill=\"{c}\" fill-opacity=\"0.35\" stroke=\"none\"/>", path_d(&lines));
                    counts.get_mut(net.as_str()).map(|v| v[3] += 1);
                }
            }
        }
        for item in tree.children().unwrap_or(&[]) {
            let head = item.head().unwrap_or_default();
            if !matches!(head, "segment" | "arc" | "via") {
                continue;
            }
            let Some(net) = nets.item_net(item) else { continue };
            let Some(&c) = colour.get(net.as_str()) else { continue };
            match head {
                "via" => {
                    if let (Some(a), Some(s)) = (pt(item, "at"), item.find("size").and_then(|n| n.get_f64(1))) {
                        let _ = write!(out, "<circle cx=\"{:.4}\" cy=\"{:.4}\" r=\"{:.4}\" fill=\"{c}\" stroke=\"none\"/>", a.0, a.1, s / 2.0);
                        counts.get_mut(net.as_str()).map(|v| v[1] += 1);
                    }
                }
                _ => {
                    let w = item.find("width").and_then(|n| n.get_f64(1)).unwrap_or(0.2);
                    let lines = if head == "arc" {
                        match (pt(item, "start"), pt(item, "mid"), pt(item, "end")) {
                            (Some(s), Some(m), Some(e)) => vec![arc_points(s, m, e)],
                            _ => vec![],
                        }
                    } else {
                        match (pt(item, "start"), pt(item, "end")) {
                            (Some(a), Some(b)) => vec![vec![a, b]],
                            _ => vec![],
                        }
                    };
                    let back = item.find_str("layer").is_some_and(|l| l.starts_with("B."));
                    let _ = write!(out, "<path d=\"{}\" stroke=\"{c}\" stroke-width=\"{w:.4}\"{}/>", path_d(&lines), if back { " stroke-opacity=\"0.7\"" } else { "" });
                    counts.get_mut(net.as_str()).map(|v| v[0] += 1);
                }
            }
        }
        for fp in konnect_sexp::board::footprints(tree) {
            let Some(at) = fp.find("at") else { continue };
            let (Some(fx), Some(fy)) = (at.get_f64(1), at.get_f64(2)) else { continue };
            let rot = at.get_f64(3).unwrap_or(0.0);
            for pad in fp.find_all("pad") {
                let Some(net) = nets.item_net(pad) else { continue };
                let Some(&c) = colour.get(net.as_str()) else { continue };
                if let Some(s) = pad_shape_svg(pad, (fx, fy), rot, c) {
                    out.push_str(&s);
                    counts.get_mut(net.as_str()).map(|v| v[2] += 1);
                }
            }
        }
        legend.insert(
            "nets".into(),
            json!(opts.nets.iter().map(|n| {
                let c = counts.get(n.as_str()).copied().unwrap_or([0; 4]);
                json!({"net": n, "colour": colour[n.as_str()], "tracks": c[0], "vias": c[1], "pads": c[2], "zone_fills": c[3], "found": c.iter().sum::<usize>() > 0})
            }).collect::<Vec<_>>()),
        );
        legend.insert("dimmed".into(), json!("everything not on the highlighted nets"));
    }

    // Board outline.
    if opts.edge {
        let mut lines = Vec::new();
        for item in tree.children().unwrap_or(&[]) {
            if item.head().is_some_and(|h| h.starts_with("gr_")) && item.find_str("layer") == Some("Edge.Cuts") {
                lines.extend(graphic_polylines(item));
            }
        }
        let _ = write!(out, "<path d=\"{}\" stroke=\"{EDGE}\" stroke-width=\"{:.4}\"/>", path_d(&lines), line(1.6, 0.05));
        legend.insert("edge".into(), json!(EDGE));
    }

    // Footprint outlines and labels.
    let (mut fails, mut stand_ins, mut unverified) = (Vec::new(), Vec::new(), Vec::new());
    let mut labels = String::new();
    for fp in konnect_sexp::board::footprints(tree) {
        let Some(at) = fp.find("at") else { continue };
        let (Some(fx), Some(fy)) = (at.get_f64(1), at.get_f64(2)) else { continue };
        let rot = at.get_f64(3).unwrap_or(0.0);
        let back = fp.find_str("layer") == Some("B.Cu");
        let (crt_layer, fab_layer) = if back { ("B.CrtYd", "B.Fab") } else { ("F.CrtYd", "F.Fab") };
        let reference = fp
            .find_all("property")
            .into_iter()
            .find(|p| p.get(1).and_then(SexpNode::as_str) == Some("Reference"))
            .and_then(|p| p.get(2).and_then(SexpNode::as_str))
            .unwrap_or_default()
            .to_string();
        let to_board = |l: Vec<Vec<(f64, f64)>>| -> Vec<Vec<(f64, f64)>> {
            l.into_iter().map(|pl| pl.into_iter().map(|(x, y)| transform_pad(x, y, fx, fy, rot)).collect()).collect()
        };
        let mut crt = Vec::new();
        let mut fab = Vec::new();
        for item in fp.children().unwrap_or(&[]) {
            if !item.head().is_some_and(|h| h.starts_with("fp_")) {
                continue;
            }
            match item.find_str("layer") {
                Some(l) if l == crt_layer => crt.extend(to_board(graphic_polylines(item))),
                Some(l) if l == fab_layer => fab.extend(to_board(graphic_polylines(item))),
                _ => {}
            }
        }
        let verdict = verdicts.get(&reference).copied();
        let (crt_colour, crt_px) = match verdict {
            Some(Verdict::Fail | Verdict::Missing | Verdict::Unreadable) => {
                fails.push(reference.clone());
                (FIT_FAIL, 2.6)
            }
            Some(Verdict::StandIn) => {
                stand_ins.push(reference.clone());
                (FIT_STAND_IN, 2.2)
            }
            Some(Verdict::Undeclared | Verdict::Unsupported) => {
                unverified.push(reference.clone());
                (FIT_UNVERIFIED, 1.8)
            }
            _ => (COURTYARD, 1.0),
        };
        let back_dash = if back { format!(" stroke-dasharray=\"{:.4} {:.4}\"", line(5.0, 0.2), line(3.0, 0.12)) } else { String::new() };
        if opts.fab && !fab.is_empty() {
            let _ = write!(out, "<path d=\"{}\" stroke=\"{FAB}\" stroke-width=\"{:.4}\"{back_dash}/>", path_d(&fab), line(1.0, 0.03));
        }
        if (opts.courtyard || crt_colour != COURTYARD) && !crt.is_empty() {
            let _ = write!(out, "<path d=\"{}\" stroke=\"{crt_colour}\" stroke-width=\"{:.4}\"{back_dash}/>", path_d(&crt), line(crt_px, 0.03));
        }
        if opts.labels && !reference.is_empty() {
            let pts: Vec<(f64, f64)> = crt.iter().chain(fab.iter()).flatten().copied().collect();
            let (cx, cy, span) = if pts.is_empty() {
                (fx, fy, 2.0)
            } else {
                let (x0, x1) = pts.iter().fold((f64::MAX, f64::MIN), |a, p| (a.0.min(p.0), a.1.max(p.0)));
                let (y0, y1) = pts.iter().fold((f64::MAX, f64::MIN), |a, p| (a.0.min(p.1), a.1.max(p.1)));
                ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0).min(y1 - y0))
            };
            let h = (span * 0.45).clamp(10.0 / px_per_mm, 1.2).max(8.0 / px_per_mm);
            let d = text_path(&reference, (cx, cy), h);
            let colour = if crt_colour == COURTYARD { LABEL } else { crt_colour };
            let _ = write!(labels, "<path d=\"{d}\" stroke=\"#000000\" stroke-opacity=\"0.85\" stroke-width=\"{:.4}\"/><path d=\"{d}\" stroke=\"{colour}\" stroke-width=\"{:.4}\"/>", h * 0.32, h * 0.12);
        }
    }
    out.push_str(&labels);
    out.push_str("</g>\n");
    if opts.courtyard {
        legend.insert("courtyard".into(), json!(COURTYARD));
    }
    if opts.fab {
        legend.insert("fab".into(), json!(FAB));
    }
    legend.insert("back_side".into(), json!("dashed outlines"));
    if opts.model_fit {
        legend.insert("model_fit".into(), json!({"fail_or_missing": FIT_FAIL, "stand_in": FIT_STAND_IN, "undeclared_or_unchecked": FIT_UNVERIFIED, "failing": fails, "stand_ins": stand_ins, "undeclared_or_unchecked_refs": unverified}));
    }
    (out, Value::Object(legend))
}

fn graphic_polylines_from_pts(node: &SexpNode) -> Vec<Vec<(f64, f64)>> {
    let pts: Vec<(f64, f64)> = node
        .find("pts")
        .map(|l| l.find_all("xy").into_iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect())
        .unwrap_or_default();
    if pts.len() < 3 {
        return vec![];
    }
    let mut closed = pts.clone();
    closed.push(pts[0]);
    vec![closed]
}

/// Put the overlay just before the SVG's closing tag.
pub(crate) fn insert(svg: &str, fragment: &str) -> String {
    match svg.rfind("</svg>") {
        Some(i) => format!("{}{}{}", &svg[..i], fragment, &svg[i..]),
        None => format!("{svg}{fragment}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arc_points_follow_the_mid_point() {
        // Upper half circle from (-1,0) through (0,-1) to (1,0), Y down.
        let p = arc_points((-1.0, 0.0), (0.0, -1.0), (1.0, 0.0));
        assert!(p.iter().all(|q| q.1 <= 1e-9), "stays on the mid point's side");
        let p = arc_points((-1.0, 0.0), (0.0, 1.0), (1.0, 0.0));
        assert!(p.iter().all(|q| q.1 >= -1e-9));
        assert!((p.last().unwrap().0 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn text_is_paths_not_text_elements() {
        let d = text_path("U6", (0.0, 0.0), 1.2);
        assert!(d.starts_with('M') && d.contains('L'));
        let xs: Vec<f64> = d.split(|c: char| c == 'M' || c == 'L').filter_map(|s| s.split_whitespace().next()?.parse().ok()).collect();
        let (lo, hi) = xs.iter().fold((f64::MAX, f64::MIN), |a, x| (a.0.min(*x), a.1.max(*x)));
        assert!((lo + hi).abs() < 1e-6, "centred: {lo} {hi}");
    }

    #[test]
    fn parse_refuses_unknown_keys_and_too_many_nets() {
        assert!(parse(&json!({})).unwrap().is_none());
        assert!(parse(&json!({"overlay": true})).unwrap().unwrap().courtyard);
        assert!(parse(&json!({"overlay": {"silk": true}})).is_err());
        let many: Vec<String> = (0..9).map(|i| format!("N{i}")).collect();
        assert!(parse(&json!({"overlay": {"nets": many}})).is_err());
        let o = parse(&json!({"overlay": {"labels": true, "courtyard": false}})).unwrap().unwrap();
        assert!(o.labels && !o.courtyard && o.fab && o.edge);
    }

    /// Fix round L5: the schema declares what parse accepts, and a
    /// non-string model_vars value is refused, not read as "".
    #[test]
    fn schema_allows_true_and_model_vars_must_be_strings() {
        let validator = jsonschema::validator_for(&json!({"type": "object", "properties": {"overlay": schema()}})).unwrap();
        assert!(validator.is_valid(&json!({"overlay": true})));
        assert!(validator.is_valid(&json!({"overlay": {"fab": false}})));
        assert!(!validator.is_valid(&json!({"overlay": 3})));
        assert!(parse(&json!({"overlay": {"model_fit": true, "model_vars": {"KICAD10_3DMODEL_DIR": 1}}})).is_err());
        assert!(parse(&json!({"overlay": {"model_vars": "dir"}})).is_err());
        let o = parse(&json!({"overlay": {"model_vars": {"A": "/x"}}})).unwrap().unwrap();
        assert_eq!(o.model_vars.get("A").map(String::as_str), Some("/x"));
    }
}
