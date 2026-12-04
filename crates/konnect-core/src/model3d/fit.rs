//! Does a 3D model sit where its footprint says the part is? (Pass 36)
//!
//! Numbers, not pictures: the pin tips of the model against the pad centres,
//! and the model body's footprint-plane bounding box against the fab outline
//! and the courtyard.
//!
//! # Frames
//!
//! KiCad places a model with (KiCad 10.0.8 `RENDER_3D_OPENGL::get3dModelsFromFootprint`
//! and `RENDER_3D_RAYTRACE_BASE::load3DModels`, docdb `kicad-10-0-8-render-3d-opengl`
//! and `kicad-10-0-8-render-3d-raytrace-base`):
//!
//! ```text
//! world = T(x, -y, z_side) · Rz(orientation) · [flip: Ry(π)·Rz(π)] · T(offset) · Rz(-rz) · Ry(-ry) · Rx(-rx) · S(scale)
//! ```
//!
//! in a Y-up 3D frame, with the file's `(offset)` in mm and `(rotate)` in
//! degrees used as written (`pcb_io_kicad_sexpr_parser.cpp`). The fit works in
//! the **footprint 3D frame**: everything right of the flip. There the
//! seating plane is z = 0 on both sides, and "below the seating plane" means
//! through the board. A point (X, Y) of that frame is footprint-local board
//! coordinate (X, −Y) on the front; on the back the flip `Ry(π)·Rz(π)`
//! maps (X, Y, Z) to (X, −Y, −Z), so it is (X, Y). Footprint children are
//! stored already flipped in the board file (`konnect_sexp::board::FootprintCourtyard`),
//! so pads, fab and courtyard are compared in that local frame as written.

use super::step::{Shape, Xform};
use std::collections::HashMap;

/// A pin is "below the seating plane" (through the board) below this z, mm.
pub const BELOW_SEAT_MM: f64 = 0.05;
/// Contact faces: horizontal planes within this of the lowest one, mm.
pub const SEAT_LEVEL_TOL_MM: f64 = 0.01;
/// The model may pass the courtyard by this much (rounding), mm.
pub const COURTYARD_TOL_MM: f64 = 0.05;
/// The model may be smaller than the fab outline by this much per side, mm.
pub const FAB_INSET_MAX_MM: f64 = 0.5;
/// An SMD-only part's lowest face may float above or sink below the board by
/// this much, mm.
pub const SEAT_FLOAT_MAX_MM: f64 = 0.1;

/// Where the thresholds come from, quoted in every reply.
// Sources (docdb): klc-f5-2-fab-layer, klc-f5-3-courtyard (the KLC repository's text;
// klc.kicad.org itself was not reachable), IPC-7351B for the land-pattern principle.
pub const THRESHOLD_SOURCES: &[(&str, &str)] = &[
    ("pin_on_pad", "Each model contact's centre must lie on its land: inside the pad copper for SMD pads, inside the drilled hole for through-hole and NPTH pads. A footprint is the land pattern for the part's terminals (IPC-7351B builds each land from the terminal plus toe, heel and side fillets), so a terminal centre off its land means model and footprint disagree; a pin outside its hole cannot be inserted. Every numbered copper pad must receive a contact."),
    ("courtyard", "The model's footprint-plane bounding box must stay inside the courtyard (KLC F5.3: the courtyard encloses the component body and its pads with clearance), with 0.05 mm for rounding."),
    ("fab_inset", "No side of the model may sit more than 0.5 mm inside the fab outline (KLC F5.2: the fab outline is the nominal body outline). 0.5 mm is above typical body tolerances (±0.1–0.3 mm on connectors). Leads may extend past the fab outline: that is checked by the courtyard."),
    ("seating", "An SMD-only part's lowest horizontal face must be within 0.1 mm of the board surface (a floating or sunk model misleads a render as much as a shifted one)."),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Front,
    Back,
}

/// A model entry's placement on its footprint, as written in the board.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub offset: [f64; 3],
    pub rotation_deg: [f64; 3],
    pub scale: [f64; 3],
}

impl Default for Placement {
    fn default() -> Self {
        Placement { offset: [0.0; 3], rotation_deg: [0.0; 3], scale: [1.0; 3] }
    }
}

fn rot_z(deg: f64) -> [[f64; 3]; 3] {
    let (s, c) = deg.to_radians().sin_cos();
    [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]]
}
fn rot_y(deg: f64) -> [[f64; 3]; 3] {
    let (s, c) = deg.to_radians().sin_cos();
    [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]]
}
fn rot_x(deg: f64) -> [[f64; 3]; 3] {
    let (s, c) = deg.to_radians().sin_cos();
    [[1.0, 0.0, 0.0], [0.0, c, -s], [0.0, s, c]]
}
fn mat(r: [[f64; 3]; 3]) -> Xform {
    Xform { r, t: [0.0; 3] }
}

impl Placement {
    /// Model frame → footprint 3D frame: `T(offset)·Rz(-rz)·Ry(-ry)·Rx(-rx)·S`.
    pub fn xform(&self) -> Xform {
        let s = Xform {
            r: [[self.scale[0], 0.0, 0.0], [0.0, self.scale[1], 0.0], [0.0, 0.0, self.scale[2]]],
            t: [0.0; 3],
        };
        let r = mat(rot_z(-self.rotation_deg[2]))
            .then_after(&mat(rot_y(-self.rotation_deg[1])))
            .then_after(&mat(rot_x(-self.rotation_deg[0])))
            .then_after(&s);
        Xform { r: r.r, t: self.offset }
    }
}

/// Footprint-3D-frame point → footprint-local board coordinates.
pub fn to_local(p: [f64; 3], side: Side) -> (f64, f64) {
    match side {
        Side::Front => (p[0], -p[1]),
        Side::Back => (p[0], p[1]),
    }
}

/// A footprint-local translation → the model offset that produces it.
pub fn local_shift_to_offset(dx: f64, dy: f64, side: Side) -> (f64, f64) {
    match side {
        Side::Front => (dx, -dy),
        Side::Back => (dx, dy),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadKind {
    Smd,
    Thru,
    Npth,
    Connect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadShape {
    Circle,
    Rect,
    Oval,
    RoundRect,
    Other,
}

/// One pad of the footprint, in footprint-local board coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Pad {
    pub number: String,
    pub kind: PadKind,
    pub shape: PadShape,
    pub at: (f64, f64),
    /// Local angle, degrees, KiCad's screen-CCW sense (the stored pad angle
    /// minus the footprint's).
    pub angle_deg: f64,
    pub size: (f64, f64),
    pub drill: Option<(f64, f64)>,
    /// Has copper on some layer (paste-only aperture pads do not).
    pub copper: bool,
}

impl Pad {
    fn has_hole(&self) -> bool {
        matches!(self.kind, PadKind::Thru | PadKind::Npth)
    }
    /// A pad a contact must reach: a numbered copper pad.
    fn required(&self) -> bool {
        self.copper && !self.number.is_empty() && self.kind != PadKind::Npth
    }
    /// Is (x, y) on this pad's land: the hole for drilled pads, else copper.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        let (dx, dy) = (x - self.at.0, y - self.at.1);
        // Into the pad frame: rotate by −angle (screen-CCW, Y-down).
        let (u, v) = konnect_sexp::geometry::transform_pad(dx, dy, 0.0, 0.0, -self.angle_deg);
        let eps = 1e-6;
        if self.has_hole() {
            let (w, h) = self.drill.unwrap_or(self.size);
            return in_stadium(u, v, w, h, eps);
        }
        let (w, h) = self.size;
        match self.shape {
            PadShape::Circle => u.hypot(v) <= w / 2.0 + eps,
            PadShape::Oval => in_stadium(u, v, w, h, eps),
            _ => u.abs() <= w / 2.0 + eps && v.abs() <= h / 2.0 + eps,
        }
    }
}

fn in_stadium(u: f64, v: f64, w: f64, h: f64, eps: f64) -> bool {
    if (w - h).abs() < 1e-9 {
        return u.hypot(v) <= w / 2.0 + eps;
    }
    if w > h {
        let half = (w - h) / 2.0;
        let cu = u.abs().min(half);
        (u.abs() - cu).hypot(v) <= h / 2.0 + eps
    } else {
        let half = (h - w) / 2.0;
        let cv = v.abs().min(half);
        u.hypot(v.abs() - cv) <= w / 2.0 + eps
    }
}

/// Axis-aligned rectangle in footprint-local coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    pub fn centre(&self) -> (f64, f64) {
        ((self.x0 + self.x1) / 2.0, (self.y0 + self.y1) / 2.0)
    }
    fn union(&self, o: &Rect) -> Rect {
        Rect { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }
    fn touches(&self, o: &Rect) -> bool {
        self.x0 <= o.x1 + 1e-6 && o.x0 <= self.x1 + 1e-6 && self.y0 <= o.y1 + 1e-6 && o.y0 <= self.y1 + 1e-6
    }
    fn strictly_contains(&self, (x, y): (f64, f64)) -> bool {
        self.x0 < x && x < self.x1 && self.y0 < y && y < self.y1
    }
    fn of_points<'a>(pts: impl IntoIterator<Item = &'a (f64, f64)>) -> Option<Rect> {
        let mut r: Option<Rect> = None;
        for &(x, y) in pts {
            let p = Rect { x0: x, y0: y, x1: x, y1: y };
            r = Some(match r {
                None => p,
                Some(a) => a.union(&p),
            });
        }
        r
    }
}

/// What the footprint offers the model.
#[derive(Debug, Clone, PartialEq)]
pub struct FootprintGeometry {
    pub side: Side,
    pub pads: Vec<Pad>,
    pub fab: Option<Rect>,
    pub courtyard: Option<Rect>,
}

impl FootprintGeometry {
    /// No drilled pad: the part only sits on the surface.
    pub fn smd_only(&self) -> bool {
        !self.pads.iter().any(|p| p.has_hole())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactKind {
    /// Geometry below the seating plane: a pin through the board.
    Through,
    /// A horizontal face at the seating plane: an SMD terminal (or a standoff).
    Surface,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Contact {
    pub kind: ContactKind,
    pub bbox: Rect,
}

/// Contacts of a shape already in the footprint 3D frame, in local coords,
/// and the seating level (lowest horizontal face at or above −0.05 mm).
pub fn contacts(shape: &Shape, side: Side) -> (Vec<Contact>, Option<f64>) {
    let mut out = Vec::new();
    // Through pins: connected components of the geometry below the plane.
    let key = |p: &[f64; 3]| ((p[0] * 1e4).round() as i64, (p[1] * 1e4).round() as i64, (p[2] * 1e4).round() as i64);
    let mut index: HashMap<(i64, i64, i64), usize> = HashMap::new();
    let mut pts: Vec<[f64; 3]> = Vec::new();
    let mut parent: Vec<usize> = Vec::new();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut id_of = |p: &[f64; 3], pts: &mut Vec<[f64; 3]>, parent: &mut Vec<usize>| -> usize {
        *index.entry(key(p)).or_insert_with(|| {
            pts.push(*p);
            parent.push(parent.len());
            parent.len() - 1
        })
    };
    let mut links: Vec<(usize, usize)> = Vec::new();
    for e in &shape.edges {
        let mut prev: Option<usize> = None;
        for p in e {
            if p[2] < -BELOW_SEAT_MM {
                let i = id_of(p, &mut pts, &mut parent);
                if let Some(j) = prev {
                    links.push((i, j));
                }
                prev = Some(i);
            } else {
                prev = None;
            }
        }
    }
    for f in &shape.faces {
        let all_below = f.edges.iter().flat_map(|&e| shape.edges[e].iter()).all(|p| p[2] < -BELOW_SEAT_MM);
        if !all_below {
            continue;
        }
        let ids: Vec<usize> = f
            .edges
            .iter()
            .flat_map(|&e| shape.edges[e].iter())
            .map(|p| id_of(p, &mut pts, &mut parent))
            .collect();
        for w in ids.windows(2) {
            links.push((w[0], w[1]));
        }
    }
    for (a, b) in links {
        let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
        if ra != rb {
            parent[ra] = rb;
        }
    }
    let mut groups: HashMap<usize, Vec<(f64, f64)>> = HashMap::new();
    for i in 0..pts.len() {
        let r = root(&mut parent, i);
        groups.entry(r).or_default().push(to_local(pts[i], side));
    }
    let mut through: Vec<Contact> = groups
        .values()
        .filter_map(|g| Rect::of_points(g.iter()))
        .map(|bbox| Contact { kind: ContactKind::Through, bbox })
        .collect();
    through.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0).then(a.bbox.y0.total_cmp(&b.bbox.y0)));
    out.extend(through);

    // Surface contacts: horizontal planar faces at the seating level.
    let mut horizontal: Vec<(f64, Rect)> = Vec::new();
    for f in &shape.faces {
        let Some(n) = f.plane_normal else { continue };
        if (n[2].abs() - 1.0).abs() > 1e-6 {
            continue;
        }
        let ps: Vec<&[f64; 3]> = f.edges.iter().flat_map(|&e| shape.edges[e].iter()).collect();
        if ps.is_empty() {
            continue;
        }
        let (zmin, zmax) = ps.iter().fold((f64::MAX, f64::MIN), |(a, b), p| (a.min(p[2]), b.max(p[2])));
        if zmax - zmin > 1e-4 || zmin < -BELOW_SEAT_MM {
            continue;
        }
        let local: Vec<(f64, f64)> = ps.iter().map(|p| to_local(**p, side)).collect();
        if let Some(r) = Rect::of_points(local.iter()) {
            horizontal.push((zmin, r));
        }
    }
    let seat = horizontal.iter().map(|(z, _)| *z).fold(None, |a: Option<f64>, z| Some(a.map_or(z, |a| a.min(z))));
    if let Some(seat) = seat {
        let boxes: Vec<Rect> = horizontal.iter().filter(|(z, _)| *z <= seat + SEAT_LEVEL_TOL_MM).map(|(_, r)| *r).collect();
        let mut par: Vec<usize> = (0..boxes.len()).collect();
        for i in 0..boxes.len() {
            for j in (i + 1)..boxes.len() {
                if boxes[i].touches(&boxes[j]) {
                    let (ri, rj) = (root(&mut par, i), root(&mut par, j));
                    if ri != rj {
                        par[ri] = rj;
                    }
                }
            }
        }
        let mut merged: HashMap<usize, Rect> = HashMap::new();
        for (i, b) in boxes.iter().enumerate() {
            let r = root(&mut par, i);
            merged.entry(r).and_modify(|a| *a = a.union(b)).or_insert(*b);
        }
        let mut list: Vec<Rect> = merged.into_values().collect();
        list.sort_by(|a, b| a.x0.total_cmp(&b.x0).then(a.y0.total_cmp(&b.y0)));
        let centres: Vec<(f64, f64)> = list.iter().map(Rect::centre).collect();
        for (i, r) in list.iter().enumerate() {
            // A face around another contact is the package's underside.
            if centres.iter().enumerate().any(|(j, c)| j != i && r.strictly_contains(*c)) {
                continue;
            }
            out.push(Contact { kind: ContactKind::Surface, bbox: *r });
        }
    }
    (out, seat)
}

/// Per-side distance by which the model passes an outline: positive =
/// the model extends beyond it, negative = the model is inside.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Sides {
    /// Footprint-local −x side.
    pub x_min: f64,
    /// Footprint-local +x side.
    pub x_max: f64,
    /// Footprint-local −y side (up in the footprint editor).
    pub y_min: f64,
    /// Footprint-local +y side.
    pub y_max: f64,
}

impl Sides {
    fn of(model: &Rect, outline: &Rect) -> Sides {
        Sides { x_min: outline.x0 - model.x0, x_max: model.x1 - outline.x1, y_min: outline.y0 - model.y0, y_max: model.y1 - outline.y1 }
    }
    fn max(&self) -> f64 {
        self.x_min.max(self.x_max).max(self.y_min).max(self.y_max)
    }
    fn min(&self) -> f64 {
        self.x_min.min(self.x_max).min(self.y_min).min(self.y_max)
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PadMatch {
    pub pad: String,
    pub residual_mm: f64,
    pub pad_at: (f64, f64),
    pub contact_at: (f64, f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PinGeometry {
    /// The model has distinguishable contacts.
    Contacts,
    /// One underside face covers several pads (a plain box model, an LGA
    /// module): pins cannot be told apart, so only the body is checked.
    BodyOnly,
    /// No contact faces and nothing below the board.
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FitReport {
    pub pin_geometry: PinGeometry,
    /// Matched pads, worst residual first.
    pub matched: Vec<PadMatch>,
    pub unmatched_pads: Vec<String>,
    /// Through-board pins on no hole, local coordinates.
    pub unmatched_through: Vec<(f64, f64)>,
    /// Seating-plane faces on no SMD pad (standoffs, body feet): information.
    pub unmatched_surface: usize,
    pub contacts: usize,
    pub body: Rect,
    pub z_range: (f64, f64),
    pub seat_z: Option<f64>,
    pub vs_fab: Option<Sides>,
    pub vs_courtyard: Option<Sides>,
    pub reasons: Vec<String>,
}

impl FitReport {
    pub fn pass(&self) -> bool {
        self.reasons.is_empty()
    }
    pub fn max_residual(&self) -> Option<f64> {
        self.matched.iter().map(|m| m.residual_mm).fold(None, |a: Option<f64>, r| Some(a.map_or(r, |a| a.max(r))))
    }
    pub fn mean_residual(&self) -> Option<f64> {
        (!self.matched.is_empty()).then(|| self.matched.iter().map(|m| m.residual_mm).sum::<f64>() / self.matched.len() as f64)
    }
    /// Severity for sorting (larger = worse).
    pub fn severity(&self) -> (usize, usize, f64) {
        let over = [self.vs_courtyard.map(|s| s.max()).unwrap_or(0.0), self.vs_fab.map(|s| -s.min()).unwrap_or(0.0)]
            .into_iter()
            .fold(0.0f64, f64::max);
        (self.unmatched_pads.len() + self.unmatched_through.len(), self.reasons.len(), over.max(self.max_residual().unwrap_or(0.0)))
    }
}

/// Fit of a shape already in the footprint 3D frame.
pub fn evaluate(shape: &Shape, fp: &FootprintGeometry) -> FitReport {
    let (contacts, seat) = contacts(shape, fp.side);
    evaluate_contacts(shape, &contacts, seat, fp, (0.0, 0.0))
}

fn evaluate_contacts(shape: &Shape, contacts: &[Contact], seat: Option<f64>, fp: &FootprintGeometry, shift: (f64, f64)) -> FitReport {
    let mv = |r: &Rect| Rect { x0: r.x0 + shift.0, y0: r.y0 + shift.1, x1: r.x1 + shift.0, y1: r.y1 + shift.1 };
    let contacts: Vec<Contact> = contacts.iter().map(|c| Contact { kind: c.kind, bbox: mv(&c.bbox) }).collect();
    let smd_pads: Vec<usize> = (0..fp.pads.len()).filter(|&i| !fp.pads[i].has_hole() && fp.pads[i].copper).collect();
    // A single underside face over several pads: no pins to tell apart.
    // Stacked pads (USB-C A1/B12 share one land) count once.
    let body_only = contacts.iter().any(|c| {
        let mut sites: Vec<(f64, f64)> = Vec::new();
        for &i in &smd_pads {
            let at = fp.pads[i].at;
            if c.kind == ContactKind::Surface && c.bbox.strictly_contains(at) && !sites.iter().any(|s| (s.0 - at.0).hypot(s.1 - at.1) < 0.01) {
                sites.push(at);
            }
        }
        sites.len() >= 2
    });
    let mut assigned: HashMap<usize, Rect> = HashMap::new();
    let mut unmatched_through = Vec::new();
    let mut unmatched_surface = 0usize;
    if !body_only {
        for c in &contacts {
            let centre = c.bbox.centre();
            let fits = |p: &Pad| match c.kind {
                ContactKind::Through => p.has_hole(),
                ContactKind::Surface => !p.has_hole() && p.copper,
            };
            let best = fp
                .pads
                .iter()
                .enumerate()
                .filter(|(_, p)| fits(p) && p.contains(centre.0, centre.1))
                .min_by(|(_, a), (_, b)| {
                    let da = (a.at.0 - centre.0).hypot(a.at.1 - centre.1);
                    let db = (b.at.0 - centre.0).hypot(b.at.1 - centre.1);
                    da.total_cmp(&db)
                });
            match best {
                Some((i, _)) => {
                    // Stacked pads (one land, two numbers) share the contact.
                    let at = fp.pads[i].at;
                    for (j, q) in fp.pads.iter().enumerate() {
                        if j == i || (fits(q) && (q.at.0 - at.0).hypot(q.at.1 - at.1) < 0.01) {
                            assigned.entry(j).and_modify(|r| *r = r.union(&c.bbox)).or_insert(c.bbox);
                        }
                    }
                }
                None => match c.kind {
                    ContactKind::Through => unmatched_through.push((r4(centre.0), r4(centre.1))),
                    ContactKind::Surface => unmatched_surface += 1,
                },
            }
        }
    }
    let mut matched = Vec::new();
    let mut unmatched_pads = Vec::new();
    for (i, p) in fp.pads.iter().enumerate() {
        match assigned.get(&i) {
            Some(r) => {
                let c = r.centre();
                matched.push(PadMatch {
                    pad: if p.number.is_empty() { "(npth)".to_string() } else { p.number.clone() },
                    residual_mm: r4((c.0 - p.at.0).hypot(c.1 - p.at.1)),
                    pad_at: (r4(p.at.0), r4(p.at.1)),
                    contact_at: (r4(c.0), r4(c.1)),
                });
            }
            None if p.required() && !body_only => {
                // A pad another contact of the same number reached is covered.
                let sibling = fp.pads.iter().enumerate().any(|(j, q)| j != i && q.number == p.number && assigned.contains_key(&j));
                if !sibling && !unmatched_pads.contains(&p.number) {
                    unmatched_pads.push(p.number.clone());
                }
            }
            None => {}
        }
    }
    matched.sort_by(|a, b| b.residual_mm.total_cmp(&a.residual_mm).then(a.pad.cmp(&b.pad)));
    // Body box in local coordinates, shifted like the contacts.
    let local: Vec<(f64, f64)> = shape.edges.iter().flatten().map(|p| to_local(*p, fp.side)).collect();
    let body = Rect::of_points(local.iter()).map(|r| mv(&r)).unwrap_or(Rect { x0: 0.0, y0: 0.0, x1: 0.0, y1: 0.0 });
    let z_range = shape.bbox().map(|(lo, hi)| (r4(lo[2]), r4(hi[2]))).unwrap_or((0.0, 0.0));
    let round_sides = |s: Sides| Sides { x_min: r4(s.x_min), x_max: r4(s.x_max), y_min: r4(s.y_min), y_max: r4(s.y_max) };
    let vs_fab = fp.fab.map(|f| round_sides(Sides::of(&body, &f)));
    let vs_courtyard = fp.courtyard.map(|c| round_sides(Sides::of(&body, &c)));
    let pin_geometry = if body_only {
        PinGeometry::BodyOnly
    } else if contacts.is_empty() {
        PinGeometry::None
    } else {
        PinGeometry::Contacts
    };
    let mut reasons = Vec::new();
    if !unmatched_pads.is_empty() {
        reasons.push(format!("{} pad(s) with no model pin on them: {}", unmatched_pads.len(), list(&unmatched_pads)));
    }
    if !unmatched_through.is_empty() {
        reasons.push(format!("{} model pin(s) through the board outside every hole", unmatched_through.len()));
    }
    if pin_geometry == PinGeometry::None && fp.pads.iter().any(Pad::required) {
        reasons.push("the model has no contact faces at the seating plane and nothing below it".to_string());
    }
    if let Some(s) = vs_courtyard {
        if s.max() > COURTYARD_TOL_MM {
            reasons.push(format!("model passes the courtyard by {:.3} mm ({})", s.max(), worst_side(&s, true)));
        }
    }
    if let Some(s) = vs_fab {
        if -s.min() > FAB_INSET_MAX_MM {
            reasons.push(format!("model sits {:.3} mm inside the fab outline ({})", -s.min(), worst_side(&s, false)));
        }
    }
    if fp.smd_only() {
        if let Some(z) = seat {
            if z.abs() > SEAT_FLOAT_MAX_MM {
                reasons.push(format!("model's lowest face is {z:.3} mm from the board surface"));
            }
        }
    }
    FitReport {
        pin_geometry,
        matched,
        unmatched_pads,
        unmatched_through,
        unmatched_surface,
        contacts: contacts.len(),
        body: Rect { x0: r4(body.x0), y0: r4(body.y0), x1: r4(body.x1), y1: r4(body.y1) },
        z_range,
        seat_z: seat.map(r4),
        vs_fab,
        vs_courtyard,
        reasons,
    }
}

fn worst_side(s: &Sides, max: bool) -> &'static str {
    let v = [(s.x_min, "local -x side"), (s.x_max, "local +x side"), (s.y_min, "local -y side"), (s.y_max, "local +y side")];
    let pick = if max {
        v.iter().max_by(|a, b| a.0.total_cmp(&b.0))
    } else {
        v.iter().min_by(|a, b| a.0.total_cmp(&b.0))
    };
    pick.map(|p| p.1).unwrap_or("")
}

fn list(v: &[String]) -> String {
    let mut s = v.iter().take(12).cloned().collect::<Vec<_>>().join(", ");
    if v.len() > 12 {
        s.push_str(&format!(" and {} more", v.len() - 12));
    }
    s
}

pub fn r4(v: f64) -> f64 {
    let r = (v * 1e4).round() / 1e4;
    if r == 0.0 { 0.0 } else { r }
}

/// One candidate placement the solver tried.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub rotation_z: f64,
    pub placement: Placement,
    pub report: FitReport,
}

/// The pin-matched placement of a model on a footprint.
#[derive(Debug, Clone, PartialEq)]
pub struct Solution {
    pub best: Candidate,
    /// Every rotation's best candidate, best first.
    pub candidates: Vec<Candidate>,
    /// Rotations that fit equally well (a symmetric pin pattern).
    pub ambiguous_rotations: Vec<f64>,
    /// How the rotation was chosen.
    pub rotation_basis: String,
}

/// Solver ranking: fewer unmatched pads and pins, fewer failed rules, more
/// matched pads. A body-only reading matched nothing, so it counts every
/// required pad as unmatched (it must not beat a rotation whose pins land).
fn score_with(r: &FitReport, fp: &FootprintGeometry) -> (usize, usize, usize) {
    let unmatched = if r.pin_geometry == PinGeometry::BodyOnly {
        fp.pads.iter().filter(|p| p.required()).count()
    } else {
        r.unmatched_pads.len() + r.unmatched_through.len()
    };
    (unmatched, r.reasons.len(), usize::MAX - r.matched.len())
}

/// Find the rotation (0/90/180/270 about z) and offset that put the model's
/// contacts on the footprint's pads. `hint_rz` breaks ties between rotations
/// a symmetric pin pattern cannot tell apart.
pub fn solve(model: &Shape, fp: &FootprintGeometry, hint_rz: Option<f64>) -> Solution {
    let mut candidates = Vec::new();
    for rz in [0.0, 90.0, 180.0, 270.0] {
        let rotated = model.transformed(&Placement { rotation_deg: [0.0, 0.0, rz], ..Placement::default() }.xform());
        // SMD-only parts are seated on the board: lift or drop to z = 0.
        let (_, seat0) = contacts(&rotated, fp.side);
        let dz = if fp.smd_only() { seat0.map(|z| -z).unwrap_or(0.0) } else { 0.0 };
        let shape = rotated.transformed(&Xform { r: Xform::IDENTITY.r, t: [0.0, 0.0, dz] });
        let (cs, seat) = contacts(&shape, fp.side);
        // Hypotheses: put one contact's centre on one compatible pad's centre.
        let mut tried: std::collections::HashSet<(i64, i64)> = std::collections::HashSet::new();
        let mut best: Option<(FitReport, (f64, f64))> = None;
        let mut consider = |shift: (f64, f64), best: &mut Option<(FitReport, (f64, f64))>| {
            let k = ((shift.0 * 1000.0).round() as i64, (shift.1 * 1000.0).round() as i64);
            if !tried.insert(k) {
                return;
            }
            let r = evaluate_contacts(&shape, &cs, seat, fp, shift);
            let better = match best {
                None => true,
                Some((b, _)) => {
                    let (sa, sb) = (score_with(&r, fp), score_with(b, fp));
                    sa < sb || (sa == sb && r.mean_residual().unwrap_or(0.0) < b.mean_residual().unwrap_or(0.0) - 1e-9)
                }
            };
            if better {
                *best = Some((r, shift));
            }
        };
        for c in &cs {
            let cc = c.bbox.centre();
            for p in &fp.pads {
                let ok = match c.kind {
                    ContactKind::Through => p.has_hole(),
                    ContactKind::Surface => !p.has_hole() && p.copper,
                };
                if ok {
                    consider((p.at.0 - cc.0, p.at.1 - cc.1), &mut best);
                }
            }
        }
        if cs.is_empty() || best.is_none() {
            // No contacts to pair: centre the body on the fab outline (or the pads).
            let body: Vec<(f64, f64)> = shape.edges.iter().flatten().map(|p| to_local(*p, fp.side)).collect();
            if let (Some(b), Some(target)) = (
                Rect::of_points(body.iter()),
                fp.fab.or_else(|| Rect::of_points(fp.pads.iter().map(|p| &p.at))),
            ) {
                let (bc, tc) = (b.centre(), target.centre());
                consider((tc.0 - bc.0, tc.1 - bc.1), &mut best);
            }
        }
        let Some((report, shift)) = best else { continue };
        // Refine: the mean pad-minus-contact vector, through-hole pads only
        // when there are any (a pin in a hole pins the part; an SMD land is
        // longer than its terminal toward the toe).
        let is_hole = |m: &PadMatch| fp.pads.iter().any(|p| (p.number == m.pad || (p.number.is_empty() && m.pad == "(npth)")) && p.has_hole());
        let any_thru = report.matched.iter().any(is_hole);
        let use_set: Vec<(f64, f64)> = report
            .matched
            .iter()
            .filter(|m| !any_thru || is_hole(m))
            .map(|m| (m.pad_at.0 - m.contact_at.0, m.pad_at.1 - m.contact_at.1))
            .collect();
        let mut final_shift = shift;
        if !use_set.is_empty() && report.pin_geometry == PinGeometry::Contacts {
            let n = use_set.len() as f64;
            let dx = use_set.iter().map(|d| d.0).sum::<f64>() / n;
            let dy = use_set.iter().map(|d| d.1).sum::<f64>() / n;
            let refined = (shift.0 + dx, shift.1 + dy);
            let r = evaluate_contacts(&shape, &cs, seat, fp, refined);
            if score_with(&r, fp) <= score_with(&report, fp) {
                final_shift = refined;
            }
        }
        let (ox, oy) = local_shift_to_offset(final_shift.0, final_shift.1, fp.side);
        let placement = Placement { offset: [r4(ox), r4(oy), r4(dz)], rotation_deg: [0.0, 0.0, rz], scale: [1.0; 3] };
        // Re-evaluate exactly as the fit check will see the written placement.
        let placed = model.transformed(&placement.xform());
        let report = evaluate(&placed, fp);
        candidates.push(Candidate { rotation_z: rz, placement, report });
    }
    candidates.sort_by(|a, b| {
        score_with(&a.report, fp)
            .cmp(&score_with(&b.report, fp))
            .then(a.report.mean_residual().unwrap_or(0.0).total_cmp(&b.report.mean_residual().unwrap_or(0.0)))
    });
    let top = candidates[0].clone();
    let ties: Vec<f64> = candidates
        .iter()
        .filter(|c| {
            score_with(&c.report, fp) == score_with(&top.report, fp)
                && (c.report.mean_residual().unwrap_or(0.0) - top.report.mean_residual().unwrap_or(0.0)).abs() <= 0.02
        })
        .map(|c| c.rotation_z)
        .collect();
    let (best, basis) = if ties.len() <= 1 {
        (top, "geometry: one rotation fits best".to_string())
    } else {
        let norm = |a: f64| a.rem_euclid(360.0);
        match hint_rz.and_then(|h| candidates.iter().find(|c| ties.contains(&c.rotation_z) && (norm(c.rotation_z) - norm(h)).abs() < 1e-6)) {
            Some(c) => (c.clone(), format!("geometry ties {ties:?}; the source's declared orientation picks {}", c.rotation_z)),
            None => {
                let pick = candidates.iter().find(|c| c.rotation_z == 0.0 && ties.contains(&0.0)).unwrap_or(&candidates[0]).clone();
                (pick.clone(), format!("geometry ties {ties:?} and no orientation hint applies; {} chosen (pin 1 may face another way)", pick.rotation_z))
            }
        }
    };
    Solution { best, candidates, ambiguous_rotations: if ties.len() > 1 { ties } else { Vec::new() }, rotation_basis: basis }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect_pad(n: &str, x: f64, y: f64, w: f64, h: f64) -> Pad {
        Pad { number: n.into(), kind: PadKind::Smd, shape: PadShape::Rect, at: (x, y), angle_deg: 0.0, size: (w, h), drill: None, copper: true }
    }

    #[test]
    fn rotated_rect_pad_contains_by_its_own_frame() {
        let mut p = rect_pad("1", 1.0, 1.0, 2.0, 0.4);
        assert!(p.contains(1.9, 1.0));
        p.angle_deg = 90.0;
        assert!(!p.contains(1.9, 1.0));
        assert!(p.contains(1.0, 1.9));
    }

    #[test]
    fn oval_hole_is_a_stadium() {
        let p = Pad { number: "SH".into(), kind: PadKind::Thru, shape: PadShape::Oval, at: (0.0, 0.0), angle_deg: 0.0, size: (1.0, 2.0), drill: Some((0.6, 1.6)), copper: true };
        assert!(p.contains(0.0, 0.75));
        assert!(!p.contains(0.29, 0.75));
        assert!(p.contains(0.29, 0.0));
    }

    #[test]
    fn placement_matches_kicads_negated_rotation() {
        // rotate z = +90 in the file turns the model clockwise seen from above.
        let x = Placement { rotation_deg: [0.0, 0.0, 90.0], ..Placement::default() }.xform();
        let p = x.apply([1.0, 0.0, 0.0]);
        assert!((p[0]).abs() < 1e-12 && (p[1] + 1.0).abs() < 1e-12);
        // offset is added after the rotation.
        let x = Placement { offset: [1.0, 2.0, 3.0], rotation_deg: [0.0, 0.0, 90.0], ..Placement::default() }.xform();
        let p = x.apply([1.0, 0.0, 0.0]);
        assert!((p[0] - 1.0).abs() < 1e-12 && (p[1] - 1.0).abs() < 1e-12 && (p[2] - 3.0).abs() < 1e-12);
    }

    #[test]
    fn local_frame_flips_y_on_the_front_only() {
        assert_eq!(to_local([1.0, 2.0, 0.0], Side::Front), (1.0, -2.0));
        assert_eq!(to_local([1.0, 2.0, 0.0], Side::Back), (1.0, 2.0));
        assert_eq!(local_shift_to_offset(1.0, 2.0, Side::Front), (1.0, -2.0));
        assert_eq!(local_shift_to_offset(1.0, 2.0, Side::Back), (1.0, 2.0));
    }
}
