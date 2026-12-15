//! The extent of a board's items, measured the way KiCad measures them (#688).
//!
//! KiCad answers `GetBoundingBox` for a live board item by item, in
//! `BBM_ITEM_ONLY` mode. This module computes the same boxes from a saved
//! `.kicad_pcb`, so that a read of the saved board means the same thing as a
//! read of the live one. Each rule below reproduces KiCad 10's own code and was
//! checked item by item against KiCad 10.0.5's live answers on its demo boards:
//! the goldens under `tests/fixtures/board_bounds/` are those answers.
//!
//! - **Tracks:** the segment's box, inflated by half the width.
//! - **Arc tracks:** the arc's exact extent inflated by the **full** width.
//!   KiCad inflates the arc's effective shape, which already carries half the
//!   width, by half the width again (`PCB_TRACK::GetBoundingBox`).
//! - **Vias:** the centre inflated by half the largest diameter on any layer.
//! - **Graphic shapes:** the geometry's box inflated by half the stroke width.
//! - **Text boxes:** the same, on the box's corners, as `start`/`end` or as the
//!   four `pts` KiCad writes for a turned one. The stroke counts with or
//!   without a drawn border, and text that overflows the box does not.
//! - **Zones:** the outline, arcs included. Fill is not part of the box.
//! - **Footprints** (`FOOTPRINT::GetBoundingBox` without text): the anchor
//!   inflated by 0.25 mm, merged with every pad, zone and point, and with every
//!   graphic and text box except those on `Cmts.User`, `Dwgs.User`,
//!   `Eco1.User`, `Eco2.User` or a private layer. Text, fields and dimensions
//!   are left out.
//!
//! What a saved file cannot be measured against without KiCad's own font and
//! layout code — text, dimensions, and the classes no KiCad sample exercises —
//! is counted in [`BoardItemBounds::not_measured`] rather than guessed at or
//! dropped without a word.

use crate::parser::SexpNode;
use std::collections::BTreeMap;

/// `(min_x, min_y, max_x, max_y)` in millimetres.
pub type Bbox = (f64, f64, f64, f64);

/// The kinds of board item this module measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemClass {
    Footprint,
    Shape,
    Track,
    Arc,
    Via,
    Zone,
    TextBox,
}

impl ItemClass {
    /// The name a response reports this class under.
    pub fn key(self) -> &'static str {
        match self {
            ItemClass::Footprint => "footprints",
            ItemClass::Shape => "shapes",
            ItemClass::Track => "tracks",
            ItemClass::Arc => "arcs",
            ItemClass::Via => "vias",
            ItemClass::Zone => "zones",
            ItemClass::TextBox => "text_boxes",
        }
    }
}

/// One measured board item.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemBox {
    pub class: ItemClass,
    /// The item's `(uuid …)`, which is also its KiCad KIID.
    pub uuid: Option<String>,
    pub bbox: Bbox,
}

/// Every top-level item of a board, measured or accounted for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoardItemBounds {
    /// The items that were measured.
    pub items: Vec<ItemBox>,
    /// Items of a measured class that could not be read (a missing or
    /// non-finite coordinate), counted rather than guessed at.
    pub skipped: usize,
    /// What the board carries that this read did not measure, by name.
    pub not_measured: BTreeMap<&'static str, usize>,
}

impl BoardItemBounds {
    /// The union of every measured item; `None` when nothing was measured.
    pub fn union(&self) -> Option<Bbox> {
        self.items
            .iter()
            .fold(None, |acc, item| Some(merge(acc, item.bbox)))
    }

    /// How many items of each class were measured, by [`ItemClass::key`].
    pub fn measured(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for item in &self.items {
            *counts.entry(item.class.key()).or_insert(0) += 1;
        }
        counts
    }
}

/// Board-level items whose extent needs KiCad's own font or layout code, or
/// that no KiCad sample exercises, by the name a response reports them under.
const NOT_MEASURED: [(&str, &str); 6] = [
    ("gr_text", "text"),
    ("dimension", "dimensions"),
    ("barcode", "barcodes"),
    ("image", "reference_images"),
    ("table", "tables"),
    ("target", "targets"),
];

/// Measure every top-level item of `tree`, a parsed `(kicad_pcb …)`.
pub fn board_item_bounds(tree: &SexpNode) -> BoardItemBounds {
    let mut out = BoardItemBounds::default();
    for child in tree.children().unwrap_or(&[]) {
        let Some(head) = child.head() else { continue };
        let measured = match head {
            "footprint" => Some((ItemClass::Footprint, footprint_bbox(child, &mut out))),
            "gr_line" | "gr_rect" | "gr_circle" | "gr_arc" | "gr_poly" | "gr_curve" => {
                Some((ItemClass::Shape, shape_bbox(child, None)))
            }
            "segment" => Some((ItemClass::Track, track_bbox(child))),
            "arc" => Some((ItemClass::Arc, arc_track_bbox(child))),
            "via" => Some((ItemClass::Via, via_bbox(child))),
            "zone" => Some((ItemClass::Zone, zone_bbox(child))),
            "gr_text_box" => Some((ItemClass::TextBox, shape_bbox(child, None))),
            _ => None,
        };
        match measured {
            Some((class, Some(bbox))) => out.items.push(ItemBox {
                class,
                uuid: child.find_str("uuid").map(str::to_owned),
                bbox,
            }),
            Some((_, None)) => out.skipped += 1,
            None => {
                if let Some((_, name)) = NOT_MEASURED.iter().find(|(tag, _)| *tag == head) {
                    *out.not_measured.entry(name).or_insert(0) += 1;
                }
            }
        }
    }
    out
}

// ─── Items ───────────────────────────────────────────────────────────────────

fn track_bbox(node: &SexpNode) -> Option<Bbox> {
    let (x1, y1) = point(node, "start")?;
    let (x2, y2) = point(node, "end")?;
    let width = finite(node.find_f64("width")?)?;
    Some(inflate(
        (x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)),
        width / 2.0,
    ))
}

fn arc_track_bbox(node: &SexpNode) -> Option<Bbox> {
    let arc = crate::geometry::arc_bbox(
        point(node, "start")?,
        point(node, "mid")?,
        point(node, "end")?,
    );
    // The full width, not half: see the module documentation.
    Some(inflate(arc, finite(node.find_f64("width")?)?))
}

fn via_bbox(node: &SexpNode) -> Option<Bbox> {
    let (x, y) = point(node, "at")?;
    // A via with per-layer sizes is as wide as its widest layer.
    let mut diameter = finite(node.find_f64("size")?)?;
    if let Some(stack) = node.find("padstack") {
        for layer in stack.find_all("layer") {
            if let Some(size) = layer.find("size") {
                diameter = diameter.max(finite(size.get_f64(1)?)?);
            }
        }
    }
    Some(inflate((x, y, x, y), diameter / 2.0))
}

/// A zone's outline, arcs included. KiCad stores a footprint's zones in board
/// coordinates, so the same reading serves both.
fn zone_bbox(node: &SexpNode) -> Option<Bbox> {
    let mut acc = None;
    for polygon in node.find_all("polygon") {
        acc = Some(merge(acc, pts_bbox(polygon.find("pts")?, None)?));
    }
    acc
}

/// A `gr_*`, `fp_*` or pad-primitive graphic: its geometry inflated by half
/// its stroke width. `to_board` places footprint- or pad-local coordinates.
fn shape_bbox(node: &SexpNode, to_board: Option<&dyn Fn(f64, f64) -> (f64, f64)>) -> Option<Bbox> {
    let place = |p: (f64, f64)| match to_board {
        Some(f) => f(p.0, p.1),
        None => p,
    };
    let head = node.head()?;
    let kind = head.split_once('_').map_or(head, |(_, kind)| kind);
    let geometry = match kind {
        "line" => hull([place(point(node, "start")?), place(point(node, "end")?)]),
        "rect" => {
            let (x1, y1) = point(node, "start")?;
            let (x2, y2) = point(node, "end")?;
            hull([(x1, y1), (x2, y1), (x2, y2), (x1, y2)].map(place))
        }
        "circle" => {
            let (cx, cy) = place(point(node, "center")?);
            let (ex, ey) = place(point(node, "end")?);
            let r = (ex - cx).hypot(ey - cy);
            (cx - r, cy - r, cx + r, cy + r)
        }
        "arc" => crate::geometry::arc_bbox(
            place(point(node, "start")?),
            place(point(node, "mid")?),
            place(point(node, "end")?),
        ),
        "poly" | "curve" => pts_bbox(node.find("pts")?, to_board)?,
        "text_box" => match node.find("pts") {
            Some(pts) => pts_bbox(pts, to_board)?,
            None => {
                let (x1, y1) = point(node, "start")?;
                let (x2, y2) = point(node, "end")?;
                hull([(x1, y1), (x2, y1), (x2, y2), (x1, y2)].map(place))
            }
        },
        _ => return None,
    };
    // KiCad writes a hairline as a tiny negative width; its integer half is 0.
    Some(inflate(geometry, (stroke_width(node)? / 2.0).max(0.0)))
}

/// The stroke width, from `(stroke (width w))` or the older bare `(width w)`.
/// A shape that states neither has none.
fn stroke_width(node: &SexpNode) -> Option<f64> {
    match node
        .find("stroke")
        .and_then(|stroke| stroke.find("width"))
        .or_else(|| node.find("width"))
    {
        Some(width) => finite(width.get_f64(1)?),
        None => Some(0.0),
    }
}

/// The box of a `(pts …)` list: its vertices, and the exact extent of any
/// `(arc …)` segment in it.
///
/// A Bézier `gr_curve` stores its control points here. Their hull contains the
/// curve, so it bounds it from outside; KiCad measures its flattened curve,
/// which no KiCad sample exercises, so this is the one shape rule that is a
/// superset rather than a reproduction.
fn pts_bbox(pts: &SexpNode, to_board: Option<&dyn Fn(f64, f64) -> (f64, f64)>) -> Option<Bbox> {
    let place = |p: (f64, f64)| match to_board {
        Some(f) => f(p.0, p.1),
        None => p,
    };
    let mut acc = None;
    for element in pts.children()?.iter().skip(1) {
        let bb = match element.head() {
            Some("xy") => {
                let p = place(pair(element)?);
                (p.0, p.1, p.0, p.1)
            }
            Some("arc") => crate::geometry::arc_bbox(
                place(point(element, "start")?),
                place(point(element, "mid")?),
                place(point(element, "end")?),
            ),
            _ => return None,
        };
        acc = Some(merge(acc, bb));
    }
    acc
}

// ─── Footprints and pads ─────────────────────────────────────────────────────

/// Layers whose footprint graphics KiCad leaves out of a footprint's box.
const ANNOTATION_LAYERS: [&str; 4] = ["Cmts.User", "Dwgs.User", "Eco1.User", "Eco2.User"];

/// A footprint's box as `FOOTPRINT::GetBoundingBox(false)` computes it.
///
/// What it cannot reproduce is counted on `out`: a footprint text box, a pad
/// with per-layer shapes beyond its default one, and a footprint with no
/// graphic, pad or zone at all (KiCad then measures its text instead).
fn footprint_bbox(fp: &SexpNode, out: &mut BoardItemBounds) -> Option<Bbox> {
    let at = fp.find("at")?;
    let (fx, fy) = (finite(at.get_f64(1)?)?, finite(at.get_f64(2)?)?);
    let rot = optional_finite_child(at, 3, 0.0)?;
    let to_board = move |x: f64, y: f64| crate::geometry::transform_pad(x, y, fx, fy, rot);

    let private: Vec<&str> = fp
        .find("private_layers")
        .map(|layers| {
            layers
                .children()
                .unwrap_or(&[])
                .iter()
                .skip(1)
                .filter_map(SexpNode::as_str)
                .collect()
        })
        .unwrap_or_default();

    let mut bbox = inflate((fx, fy, fx, fy), 0.25);
    let mut geometry = false;
    for child in fp.children().unwrap_or(&[]) {
        let Some(head) = child.head() else { continue };
        let bb = match head {
            "fp_line" | "fp_rect" | "fp_circle" | "fp_arc" | "fp_poly" | "fp_curve"
            | "fp_text_box" => {
                geometry = true;
                let layer = child.find_str("layer");
                if layer.is_some_and(|l| ANNOTATION_LAYERS.contains(&l) || private.contains(&l)) {
                    continue;
                }
                shape_bbox(child, Some(&to_board))?
            }
            "pad" => {
                geometry = true;
                if child
                    .find("padstack")
                    .is_some_and(|s| s.find("layer").is_some())
                {
                    *out.not_measured.entry("pad_layer_shapes").or_insert(0) += 1;
                }
                pad_bbox(child, fx, fy, rot)?
            }
            "zone" => {
                geometry = true;
                zone_bbox(child)?
            }
            // KiCad writes a footprint's points in board coordinates, as it
            // does its zones: measured against KiCad on pic_programmer, where
            // reading them as footprint-local moves seven footprints by metres.
            "point" => {
                let (x, y) = point(child, "at")?;
                let size = match child.find("size") {
                    None => 1.0,
                    Some(size) => finite(size.get_f64(1)?)?,
                };
                inflate((x, y, x, y), size / 2.0)
            }
            // Drawings KiCad leaves out of the box, but whose presence still
            // keeps it from falling back to measuring the footprint's text.
            "fp_text" | "dimension" | "image" | "barcode" => {
                geometry = true;
                continue;
            }
            _ => continue,
        };
        bbox = merge(Some(bbox), bb);
    }
    if !geometry {
        *out.not_measured.entry("text_only_footprints").or_insert(0) += 1;
    }
    Some(bbox)
}

/// Where a pad is, the one computation every reader of pad copper shares
/// (review F-PAD1 / C-M2).
///
/// KiCad keeps a pad's hole at the pad position and draws its copper at the
/// pad position plus the shape offset `(drill … (offset x y))`, rotated by
/// the pad's orientation: `PAD::ShapePos` returns `m_pos + RotatePoint(offset,
/// GetOrientation())`, every copper shape is built at `ShapePos`, and the
/// hole segment is built around `m_pos` (KiCad 10.0.8 `pcbnew/pad.cpp`
/// lines 1586-1598, 1182 and 1161; `docs/raw/kicad-10-0-8-pad.cpp`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PadFrame {
    /// The pad position on the board (KiCad's `m_pos`): the hole's centre.
    pub anchor: (f64, f64),
    /// The copper's centre on the board (KiCad's `ShapePos`).
    pub copper_center: (f64, f64),
    /// The pad's board-space angle in degrees (the file stores it with the
    /// footprint's rotation included).
    pub angle: f64,
    /// The pad size in its own frame.
    pub size: (f64, f64),
    /// The shape offset in the pad's own frame.
    pub offset: (f64, f64),
}

impl PadFrame {
    /// A point given in the copper's own frame (origin at the copper
    /// centre, the pad's axes) on the board.
    pub fn place(&self, x: f64, y: f64) -> (f64, f64) {
        crate::geometry::transform_pad(x + self.offset.0, y + self.offset.1, self.anchor.0, self.anchor.1, self.angle)
    }

    /// A point given in the hole's own frame (origin at the pad position)
    /// on the board.
    pub fn place_at_anchor(&self, x: f64, y: f64) -> (f64, f64) {
        crate::geometry::transform_pad(x, y, self.anchor.0, self.anchor.1, self.angle)
    }
}

/// The [`PadFrame`] of a pad in a footprint at `(fx, fy)` rotated
/// `footprint_rot` degrees. `None` for a pad without a finite position or
/// size.
pub fn pad_frame(pad: &SexpNode, fx: f64, fy: f64, footprint_rot: f64) -> Option<PadFrame> {
    let at = pad.find("at")?;
    let (px, py) = (finite(at.get_f64(1)?)?, finite(at.get_f64(2)?)?);
    let angle = optional_finite_child(at, 3, 0.0)?;
    let anchor = crate::geometry::transform_pad(px, py, fx, fy, footprint_rot);
    let size = pad.find("size")?;
    let size = (finite(size.get_f64(1)?)?, finite(size.get_f64(2)?)?);
    let offset = match pad.find("drill").and_then(|drill| drill.find("offset")) {
        Some(offset) => pair(offset)?,
        None => (0.0, 0.0),
    };
    let copper_center = crate::geometry::transform_pad(offset.0, offset.1, anchor.0, anchor.1, angle);
    Some(PadFrame { anchor, copper_center, angle, size, offset })
}

/// A pad's copper outline and hole in board coordinates, built on its
/// [`PadFrame`] (review F-PAD1: the one pad-geometry helper; fan-out,
/// design-intent, plane, routability, route-quality, DSN and pin-swap
/// checks all read pads through it).
#[derive(Debug, Clone, PartialEq)]
pub struct PadGeometry {
    pub frame: PadFrame,
    /// KiCad's pad shape (`rect`, `circle`, `oval`, `roundrect`,
    /// `trapezoid`, `chamfered_rect`, `custom`).
    pub shape: String,
    /// `roundrect_rratio` (KiCad's default 0.25 when absent).
    pub roundrect_ratio: f64,
    /// `rect_delta` of a trapezoid.
    pub rect_delta: (f64, f64),
    /// The anchor shape of a custom pad (`circle` unless `rect`).
    pub custom_anchor: Option<String>,
    /// A custom pad's primitives as points in the copper's own frame
    /// (circles and stroke widths sampled; Bézier curves by their control
    /// points, which contain them).
    pub primitive_points: Vec<(f64, f64)>,
    /// The hole as a slot: its two centre-line ends (the same point for a
    /// round hole) and its radius. At the pad position, whatever the shape
    /// offset (KiCad `PAD::BuildEffectiveShapes`, pad.cpp 1145-1163).
    pub hole: Option<((f64, f64), (f64, f64), f64)>,
}

impl PadGeometry {
    /// The copper outline, convex: circle, oval and roundrect sampled with
    /// quarter arcs (6 chords each), trapezoid by its four corners, a
    /// custom pad by the convex hull of its anchor shape and primitives,
    /// everything else (rect, chamfered_rect) as its rectangle.
    pub fn outline(&self) -> Vec<(f64, f64)> {
        let (w, h) = (self.frame.size.0 / 2.0, self.frame.size.1 / 2.0);
        let arc = |cx: f64, cy: f64, r: f64, from: f64, steps: usize| -> Vec<(f64, f64)> {
            (0..=steps)
                .map(|i| {
                    let a = from + std::f64::consts::FRAC_PI_2 * i as f64 / steps as f64;
                    (cx + r * a.cos(), cy + r * a.sin())
                })
                .collect()
        };
        let rounded = |r: f64| -> Vec<(f64, f64)> {
            let r = r.min(w).min(h).max(0.0);
            let half_pi = std::f64::consts::FRAC_PI_2;
            let mut pts = Vec::new();
            pts.extend(arc(w - r, h - r, r, 0.0, 6));
            pts.extend(arc(-w + r, h - r, r, half_pi, 6));
            pts.extend(arc(-w + r, -h + r, r, 2.0 * half_pi, 6));
            pts.extend(arc(w - r, -h + r, r, 3.0 * half_pi, 6));
            pts
        };
        let rect = vec![(-w, -h), (w, -h), (w, h), (-w, h)];
        let local: Vec<(f64, f64)> = match self.shape.as_str() {
            "circle" | "oval" => rounded(w.min(h)),
            "roundrect" => rounded(self.roundrect_ratio * 2.0 * w.min(h)),
            "trapezoid" => {
                // KiCad 10.0.8 `PAD::BuildEffectiveShapes` (pad.cpp,
                // TRAPEZOID, trap_delta = rect_delta / 2, y down): the
                // `+y` edge is widened by `dx`, the `-x` edge by `dy`.
                let (dx, dy) = self.rect_delta;
                vec![
                    (-w - dy / 2.0, h + dx / 2.0),
                    (w + dy / 2.0, h - dx / 2.0),
                    (w - dy / 2.0, -h + dx / 2.0),
                    (-w + dy / 2.0, -h - dx / 2.0),
                ]
            }
            "custom" => {
                // KiCad's custom pad is the anchor shape merged with its
                // primitives (`PAD::addPadPrimitivesToPolygon`); taken here
                // as their convex hull, which contains it.
                let mut pts = if self.custom_anchor.as_deref() == Some("rect") { rect } else { rounded(w.min(h)) };
                pts.extend(self.primitive_points.iter().copied());
                convex_hull(pts)
            }
            _ => rect,
        };
        local.into_iter().map(|(x, y)| self.frame.place(x, y)).collect()
    }

    /// The pad's rectangle (its size, at the copper centre) on the board.
    pub fn corners(&self) -> [(f64, f64); 4] {
        let (w, h) = (self.frame.size.0 / 2.0, self.frame.size.1 / 2.0);
        [(-w, -h), (w, -h), (w, h), (-w, h)].map(|(x, y)| self.frame.place(x, y))
    }
}

/// The [`PadGeometry`] of a pad in a footprint at `(fx, fy)` rotated
/// `footprint_rot` degrees.
pub fn pad_geometry(pad: &SexpNode, fx: f64, fy: f64, footprint_rot: f64) -> Option<PadGeometry> {
    let frame = pad_frame(pad, fx, fy, footprint_rot)?;
    let shape = pad.get(3).and_then(SexpNode::as_str).unwrap_or("rect").to_string();
    let roundrect_ratio = pad.find("roundrect_rratio").and_then(|n| n.get_f64(1)).filter(|v| v.is_finite()).unwrap_or(0.25);
    let rect_delta = pad.find("rect_delta").and_then(pair).unwrap_or((0.0, 0.0));
    let custom_anchor = pad.find("options").and_then(|o| o.find_str("anchor")).map(str::to_string);
    let primitive_points = match pad.find("primitives").and_then(SexpNode::children) {
        Some(children) if shape == "custom" => children.iter().skip(1).flat_map(primitive_points).collect(),
        _ => Vec::new(),
    };
    Some(PadGeometry { hole: pad_hole(pad, &frame), frame, shape, roundrect_ratio, rect_delta, custom_anchor, primitive_points })
}

/// Points that contain a custom-pad primitive (`gr_line`, `gr_rect`,
/// `gr_circle`, `gr_arc`, `gr_poly`, `gr_curve`), stroke width included, in
/// the pad's own frame. An unreadable primitive gives none.
fn primitive_points(node: &SexpNode) -> Vec<(f64, f64)> {
    let ring = |(cx, cy): (f64, f64), r: f64| -> Vec<(f64, f64)> {
        (0..16).map(|i| {
            let a = std::f64::consts::TAU * i as f64 / 16.0;
            // Outside the circle: the polygon's edges must not cut it.
            let r = r / (std::f64::consts::PI / 16.0).cos();
            (cx + r * a.cos(), cy + r * a.sin())
        }).collect()
    };
    let Some(head) = node.head() else { return Vec::new() };
    let width = stroke_width(node).unwrap_or(0.0).max(0.0);
    let core: Vec<(f64, f64)> = match head.split_once('_').map_or(head, |(_, kind)| kind) {
        "line" => [point(node, "start"), point(node, "end")].into_iter().flatten().collect(),
        "rect" => match (point(node, "start"), point(node, "end")) {
            (Some((x1, y1)), Some((x2, y2))) => vec![(x1, y1), (x2, y1), (x2, y2), (x1, y2)],
            _ => Vec::new(),
        },
        "circle" => match (point(node, "center"), point(node, "end")) {
            (Some(c), Some(e)) => return ring(c, (e.0 - c.0).hypot(e.1 - c.1) + width / 2.0),
            _ => Vec::new(),
        },
        "arc" => match (point(node, "start"), point(node, "mid"), point(node, "end")) {
            (Some(a), Some(m), Some(b)) => {
                let (x0, y0, x1, y1) = crate::geometry::arc_bbox(a, m, b);
                vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
            }
            _ => Vec::new(),
        },
        "poly" | "curve" => node
            .find("pts")
            .and_then(SexpNode::children)
            .map(|pts| pts.iter().filter(|p| p.head() == Some("xy")).filter_map(|p| Some((p.get_f64(1)?, p.get_f64(2)?))).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    if width > 0.0 {
        core.into_iter().flat_map(|p| ring(p, width / 2.0)).collect()
    } else {
        core
    }
}

/// The convex hull of `points` (Andrew's monotone chain), counter-clockwise
/// in the file's y-down frame.
fn convex_hull(mut points: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    points.retain(|p| p.0.is_finite() && p.1.is_finite());
    points.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    points.dedup();
    if points.len() < 3 {
        return points;
    }
    let cross = |o: (f64, f64), a: (f64, f64), b: (f64, f64)| (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0);
    let mut hull: Vec<(f64, f64)> = Vec::with_capacity(points.len() * 2);
    for pass in [points.clone(), points.into_iter().rev().collect()] {
        let start = hull.len();
        for p in pass {
            while hull.len() >= start + 2 && cross(hull[hull.len() - 2], hull[hull.len() - 1], p) <= 0.0 {
                hull.pop();
            }
            hull.push(p);
        }
        hull.pop();
    }
    hull
}

/// A pad's drill as a slot on the board: `(drill D)` is round, `(drill
/// oval W H)` a slot along its longer side, centred on the pad position
/// (the shape offset moves the copper, never the hole). `None` for an
/// undrilled pad.
fn pad_hole(pad: &SexpNode, frame: &PadFrame) -> Option<((f64, f64), (f64, f64), f64)> {
    let drill = pad.find("drill")?;
    let nums: Vec<f64> = drill.children()?.iter().skip(1).filter_map(|c| c.as_str()?.parse::<f64>().ok()).collect();
    let (w, h) = match nums.as_slice() {
        [d, ..] if drill.get(1).and_then(SexpNode::as_str) != Some("oval") => (*d, *d),
        [w, h, ..] => (*w, *h),
        [d] => (*d, *d),
        _ => return None,
    };
    if w <= 0.0 && h <= 0.0 {
        return None;
    }
    let half = (w.max(h) - w.min(h)) / 2.0;
    let (a, b) = if w >= h { ((-half, 0.0), (half, 0.0)) } else { ((0.0, -half), (0.0, half)) };
    Some((frame.place_at_anchor(a.0, a.1), frame.place_at_anchor(b.0, b.1), w.min(h) / 2.0))
}

/// A pad's box in board coordinates.
///
/// The pad's `(at x y angle)` places its centre in the footprint frame, and its
/// angle is already the board-space angle: the file stores pad rotation with
/// the footprint's included.
pub fn pad_bbox(pad: &SexpNode, fx: f64, fy: f64, footprint_rot: f64) -> Option<Bbox> {
    let frame = pad_frame(pad, fx, fy, footprint_rot)?;
    let (w, h) = frame.size;
    let place = move |x: f64, y: f64| frame.place(x, y);
    let rect = [
        (-w / 2.0, -h / 2.0),
        (w / 2.0, -h / 2.0),
        (w / 2.0, h / 2.0),
        (-w / 2.0, h / 2.0),
    ];
    let circle = |(x, y): (f64, f64), r: f64| inflate((x, y, x, y), r);

    match pad.get(3)?.as_str()? {
        "circle" => Some(circle(place(0.0, 0.0), w / 2.0)),
        "rect" => Some(hull(rect.map(|(x, y)| place(x, y)))),
        "oval" => {
            let r = w.min(h) / 2.0;
            let (a, b) = if w >= h {
                ((-(w / 2.0 - r), 0.0), (w / 2.0 - r, 0.0))
            } else {
                ((0.0, -(h / 2.0 - r)), (0.0, h / 2.0 - r))
            };
            Some(merge(
                Some(circle(place(a.0, a.1), r)),
                circle(place(b.0, b.1), r),
            ))
        }
        "roundrect" => {
            let ratio = match pad.find("roundrect_rratio") {
                None => 0.25,
                Some(node) => finite(node.get_f64(1)?)?,
            };
            let r = ratio * w.min(h);
            let mut acc = None;
            for (x, y) in rect {
                let corner = (x - x.signum() * r, y - y.signum() * r);
                acc = Some(merge(acc, circle(place(corner.0, corner.1), r)));
            }
            acc
        }
        "trapezoid" => {
            let (dx, dy) = match pad.find("rect_delta") {
                Some(delta) => pair(delta)?,
                None => (0.0, 0.0),
            };
            // As `PadGeometry::outline` (KiCad's corner order).
            let corners = [
                (-w / 2.0 - dy / 2.0, h / 2.0 + dx / 2.0),
                (w / 2.0 + dy / 2.0, h / 2.0 - dx / 2.0),
                (w / 2.0 - dy / 2.0, -h / 2.0 + dx / 2.0),
                (-w / 2.0 + dy / 2.0, -h / 2.0 - dx / 2.0),
            ];
            Some(hull(corners.map(|(x, y)| place(x, y))))
        }
        "custom" => {
            // The anchor shape, then every primitive in the pad's frame.
            let anchor = pad.find("options").and_then(|o| o.find_str("anchor"));
            let mut acc = Some(match anchor {
                Some("rect") => hull(rect.map(|(x, y)| place(x, y))),
                _ => circle(place(0.0, 0.0), w / 2.0),
            });
            if let Some(primitives) = pad.find("primitives") {
                for primitive in primitives.children()?.iter().skip(1) {
                    acc = Some(merge(acc, shape_bbox(primitive, Some(&place))?));
                }
            }
            acc
        }
        _ => None,
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

fn finite(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

/// Read an optional numeric child without treating malformed present data as
/// omitted. KiCad omits optional angles when they are zero; a present value
/// that is not finite numeric data makes the containing item unmeasurable.
fn optional_finite_child(node: &SexpNode, index: usize, default: f64) -> Option<f64> {
    match node.get(index) {
        None => Some(default),
        Some(value) => finite(value.as_str()?.parse().ok()?),
    }
}

fn pair(node: &SexpNode) -> Option<(f64, f64)> {
    Some((finite(node.get_f64(1)?)?, finite(node.get_f64(2)?)?))
}

fn point(node: &SexpNode, tag: &str) -> Option<(f64, f64)> {
    pair(node.find(tag)?)
}

fn inflate((x0, y0, x1, y1): Bbox, d: f64) -> Bbox {
    (x0 - d, y0 - d, x1 + d, y1 + d)
}

fn merge(acc: Option<Bbox>, bb: Bbox) -> Bbox {
    match acc {
        None => bb,
        Some((x0, y0, x1, y1)) => (x0.min(bb.0), y0.min(bb.1), x1.max(bb.2), y1.max(bb.3)),
    }
}

fn hull<const N: usize>(points: [(f64, f64); N]) -> Bbox {
    points
        .iter()
        .fold(None, |acc, &(x, y)| Some(merge(acc, (x, y, x, y))))
        .expect("at least one point")
}
