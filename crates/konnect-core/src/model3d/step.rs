//! A minimal ISO 10303-21 (STEP) reader for 3D-model fit checks (Pass 36).
//!
//! # Why a minimal reader, not a crate
//!
//! The fit check needs only the *shape* of a part: the edges of its B-rep
//! faces (to find pin tips below the seating plane and the body's bounding
//! box) and which faces are horizontal planes (to find the contact faces at
//! the seating plane). That is a small slice of AP214:
//!
//! - the exchange syntax itself (ISO 10303-21: `#id = NAME(params);`, complex
//!   instances `#id = ( A(...) B(...) );`, strings with `''` escapes, enums
//!   `.T.`, `$` and `*`);
//! - `CARTESIAN_POINT`, `DIRECTION`, `AXIS2_PLACEMENT_3D`, `VERTEX_POINT`,
//!   `EDGE_CURVE`, `ORIENTED_EDGE`, `EDGE_LOOP`/`POLY_LOOP`/`VERTEX_LOOP`,
//!   `FACE_BOUND`/`FACE_OUTER_BOUND`, `ADVANCED_FACE`/`FACE_SURFACE`/`FACE`,
//!   shells and solids, `LINE`/`CIRCLE`/`ELLIPSE` (other curves contribute
//!   their end vertices), `PLANE`;
//! - placement: `*SHAPE_REPRESENTATION`, `(SHAPE_)REPRESENTATION_RELATIONSHIP`
//!   with `REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION` and
//!   `ITEM_DEFINED_TRANSFORMATION` (the AP214 assembly pattern KiCad's
//!   StepUp/FreeCAD libraries and EasyEDA's SolidWorks/Creo exports use), and
//!   `MAPPED_ITEM`/`REPRESENTATION_MAP`;
//! - the length unit of each representation context (`SI_UNIT` with or
//!   without a prefix, or a `CONVERSION_BASED_UNIT` such as INCH).
//!
//! The Rust STEP crates either generate a full EXPRESS schema binding
//! (`ruststep`: heavy, AP214 not covered out of the box) or triangulate whole
//! solids (`foxtrot`'s `step`/`triangulate`, not published for our toolchain).
//! Both are far more than a pin-tip check needs, and the workspace pins its
//! dependencies tightly (`deny.toml`). About 600 lines of reader keep the
//! dependency surface unchanged and are proven on the real files: the
//! HR911105A (Creo, one representation), KiCad's StepUp library models
//! (OpenCASCADE, nested assemblies) and EasyEDA's SolidWorks exports.
//!
//! Sources: ISO 10303-21 exchange structure as used by the files themselves;
//! the CAx-IF "Recommended Practices for AP203/AP214 assembly structure"
//! convention that `REPRESENTATION_RELATIONSHIP.rep_1` is the component and
//! `rep_2` the assembly, with `ITEM_DEFINED_TRANSFORMATION(item_1 in the
//! component, item_2 in the assembly)`, checked against KiCad's
//! `DFN-10-1EP_3x3mm` model (NAUO `#58` relates product `#5` to `#27`, and
//! `#55` relates the matching representations `#32` → `#10`).

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};

/// One parameter of an entity instance.
#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Ref(u64),
    Num(f64),
    Str(String),
    Enum(String),
    List(Vec<Param>),
    /// A typed parameter such as `LENGTH_MEASURE(25.4)`.
    Typed(String, Vec<Param>),
    /// `$`
    Unset,
    /// `*`
    Derived,
}

impl Param {
    fn as_ref(&self) -> Option<u64> {
        match self {
            Param::Ref(r) => Some(*r),
            _ => None,
        }
    }
    fn as_num(&self) -> Option<f64> {
        match self {
            Param::Num(n) => Some(*n),
            Param::Typed(_, inner) => inner.first().and_then(Param::as_num),
            _ => None,
        }
    }
    fn as_list(&self) -> &[Param] {
        match self {
            Param::List(items) => items,
            _ => &[],
        }
    }
    fn refs_into(&self, out: &mut Vec<u64>) {
        match self {
            Param::Ref(r) => out.push(*r),
            Param::List(items) | Param::Typed(_, items) => {
                for p in items {
                    p.refs_into(out);
                }
            }
            _ => {}
        }
    }
}

/// One entity instance: a simple instance has one part, a complex instance
/// (`( A(...) B(...) )`) several.
#[derive(Debug, Clone)]
pub struct Entity {
    pub parts: Vec<(String, Vec<Param>)>,
}

impl Entity {
    fn name(&self) -> &str {
        self.parts.first().map(|(n, _)| n.as_str()).unwrap_or("")
    }
    fn part(&self, name: &str) -> Option<&[Param]> {
        self.parts
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, p)| p.as_slice())
    }
    fn simple(&self, name: &str) -> Option<&[Param]> {
        (self.parts.len() == 1 && self.parts[0].0 == name).then(|| self.parts[0].1.as_slice())
    }
}

/// The parsed DATA section.
pub struct StepFile {
    pub entities: HashMap<u64, Entity>,
}

// ─── Exchange-structure parser ───────────────────────────────────────────────

struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
    /// List nesting, bounded: a recursive descent must not overflow the
    /// stack on a hostile file (Pass 36 fix round, H1).
    depth: usize,
}

/// Deepest list nesting accepted. Real AP203/AP214 files nest 3–4 deep.
pub const MAX_NESTING: usize = 64;

impl<'a> Lexer<'a> {
    fn skip_ws(&mut self) {
        loop {
            while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
            if self.s.get(self.i..).is_some_and(|r| r.starts_with(b"/*")) {
                match find(&self.s[self.i + 2..], b"*/") {
                    Some(end) => self.i += 2 + end + 2,
                    None => self.i = self.s.len(),
                }
                continue;
            }
            break;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.s.get(self.i).copied()
    }
    fn expect(&mut self, c: u8) -> Result<()> {
        match self.peek() {
            Some(x) if x == c => {
                self.i += 1;
                Ok(())
            }
            other => bail!(
                "expected '{}' at byte {}, found {:?}",
                c as char,
                self.i,
                other.map(|b| b as char)
            ),
        }
    }
    fn keyword(&mut self) -> Result<String> {
        self.skip_ws();
        let start = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_' || self.s[self.i] == b'!')
        {
            self.i += 1;
        }
        if start == self.i {
            bail!("expected a keyword at byte {start}");
        }
        Ok(String::from_utf8_lossy(&self.s[start..self.i]).to_ascii_uppercase())
    }
    fn params(&mut self) -> Result<Vec<Param>> {
        if self.depth >= MAX_NESTING {
            bail!("lists nest deeper than {MAX_NESTING} levels at byte {}", self.i);
        }
        self.depth += 1;
        let r = self.params_inner();
        self.depth -= 1;
        r
    }
    fn params_inner(&mut self) -> Result<Vec<Param>> {
        self.expect(b'(')?;
        let mut out = Vec::new();
        if self.peek() == Some(b')') {
            self.i += 1;
            return Ok(out);
        }
        loop {
            out.push(self.param()?);
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b')') => {
                    self.i += 1;
                    return Ok(out);
                }
                other => bail!("expected ',' or ')' at byte {}, found {:?}", self.i, other.map(|b| b as char)),
            }
        }
    }
    fn param(&mut self) -> Result<Param> {
        match self.peek() {
            Some(b'#') => {
                self.i += 1;
                let start = self.i;
                while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                let n: u64 = std::str::from_utf8(&self.s[start..self.i])?.parse().context("entity reference")?;
                Ok(Param::Ref(n))
            }
            Some(b'\'') => {
                self.i += 1;
                let mut text = Vec::new();
                loop {
                    match self.s.get(self.i) {
                        None => bail!("unterminated string"),
                        Some(b'\'') if self.s.get(self.i + 1) == Some(&b'\'') => {
                            text.push(b'\'');
                            self.i += 2;
                        }
                        Some(b'\'') => {
                            self.i += 1;
                            break;
                        }
                        Some(&c) => {
                            text.push(c);
                            self.i += 1;
                        }
                    }
                }
                Ok(Param::Str(String::from_utf8_lossy(&text).into_owned()))
            }
            Some(b'"') => {
                // Binary literal: kept as a string, never interpreted.
                self.i += 1;
                let start = self.i;
                while self.i < self.s.len() && self.s[self.i] != b'"' {
                    self.i += 1;
                }
                if self.i >= self.s.len() {
                    bail!("unterminated binary literal at byte {start}");
                }
                let v = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
                self.i += 1;
                Ok(Param::Str(v))
            }
            Some(b'.') => {
                self.i += 1;
                let start = self.i;
                while self.i < self.s.len() && self.s[self.i] != b'.' {
                    self.i += 1;
                }
                if self.i >= self.s.len() {
                    bail!("unterminated enumeration at byte {start}");
                }
                let v = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
                self.i += 1;
                Ok(Param::Enum(v))
            }
            Some(b'$') => {
                self.i += 1;
                Ok(Param::Unset)
            }
            Some(b'*') => {
                self.i += 1;
                Ok(Param::Derived)
            }
            Some(b'(') => Ok(Param::List(self.params()?)),
            Some(c) if c == b'-' || c == b'+' || c.is_ascii_digit() => {
                let start = self.i;
                self.i += 1;
                while self.i < self.s.len()
                    && (self.s[self.i].is_ascii_digit()
                        || matches!(self.s[self.i], b'.' | b'E' | b'e' | b'-' | b'+'))
                {
                    self.i += 1;
                }
                let text = std::str::from_utf8(&self.s[start..self.i])?;
                let n: f64 = text
                    .parse()
                    .or_else(|_| text.replace(".E", ".0E").replace(".e", ".0e").parse())
                    .with_context(|| format!("number '{text}'"))?;
                Ok(Param::Num(n))
            }
            Some(c) if c.is_ascii_alphabetic() => {
                let name = self.keyword()?;
                Ok(Param::Typed(name, self.params()?))
            }
            None => bail!("the file ends inside an entity at byte {} (truncated?)", self.i),
            Some(c) => bail!("unexpected {:?} at byte {}", c as char, self.i),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The byte after the `DATA;` keyword: the first `DATA` that is a keyword
/// (not inside a string or comment, not part of a longer word) followed by
/// `;` or `(` (ISO 10303-21 allows `DATA(...)` parameters). L3: a header
/// string such as `'METADATA;'` is not the section.
fn data_section(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\'' {
                        if b.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = find(&b[i + 2..], b"*/").map_or(b.len(), |e| i + 2 + e + 2);
            }
            b'D' if b[i..].starts_with(b"DATA") && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) => {
                let mut j = i + 4;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                match b.get(j) {
                    Some(b';') => return Some(j + 1),
                    Some(b'(') => {
                        // DATA('name', (schema)); : skip to the ';'.
                        let k = find(&b[j..], b";")?;
                        return Some(j + k + 1);
                    }
                    _ => i += 4,
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Parse the DATA section of a STEP file.
pub fn parse(text: &str) -> Result<StepFile> {
    let bytes = text.as_bytes();
    if !text.trim_start().starts_with("ISO-10303-21") {
        bail!("not a STEP file (no ISO-10303-21 header)");
    }
    let data = data_section(bytes).context("STEP file has no DATA section")?;
    let mut lx = Lexer { s: bytes, i: data, depth: 0 };
    let mut entities = HashMap::new();
    loop {
        match lx.peek() {
            None => break,
            Some(b'#') => {}
            Some(_) => {
                // ENDSEC; and anything after the data section.
                break;
            }
        }
        lx.i += 1;
        let start = lx.i;
        while lx.i < bytes.len() && bytes[lx.i].is_ascii_digit() {
            lx.i += 1;
        }
        let id: u64 = std::str::from_utf8(&bytes[start..lx.i])?.parse().context("entity id")?;
        lx.expect(b'=')?;
        let parts = if lx.peek() == Some(b'(') {
            lx.i += 1;
            let mut parts = Vec::new();
            while lx.peek() != Some(b')') {
                let name = lx.keyword()?;
                parts.push((name, lx.params()?));
            }
            lx.i += 1;
            if parts.is_empty() {
                bail!("entity #{id} is an empty complex entity");
            }
            parts
        } else {
            let name = lx.keyword()?;
            vec![(name, lx.params()?)]
        };
        lx.expect(b';').with_context(|| format!("entity #{id}"))?;
        entities.insert(id, Entity { parts });
    }
    if entities.is_empty() {
        bail!("STEP DATA section holds no entities");
    }
    Ok(StepFile { entities })
}

// ─── Geometry ────────────────────────────────────────────────────────────────

/// A rigid transform: 3×3 rotation (row-major) plus translation, in mm.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Xform {
    pub r: [[f64; 3]; 3],
    pub t: [f64; 3],
}

impl Xform {
    pub const IDENTITY: Xform = Xform { r: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], t: [0.0; 3] };
    pub fn apply(&self, p: [f64; 3]) -> [f64; 3] {
        let mut out = self.t;
        for (i, row) in self.r.iter().enumerate() {
            out[i] += row[0] * p[0] + row[1] * p[1] + row[2] * p[2];
        }
        out
    }
    pub fn rotate(&self, v: [f64; 3]) -> [f64; 3] {
        let mut out = [0.0; 3];
        for (i, row) in self.r.iter().enumerate() {
            out[i] = row[0] * v[0] + row[1] * v[1] + row[2] * v[2];
        }
        out
    }
    /// `self ∘ other`: apply `other` first.
    pub fn then_after(&self, other: &Xform) -> Xform {
        let mut r = [[0.0; 3]; 3];
        for (i, row) in r.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().enumerate() {
                *cell = (0..3).map(|k| self.r[i][k] * other.r[k][j]).sum();
            }
        }
        Xform { r, t: self.apply(other.t) }
    }
    pub fn inverse(&self) -> Xform {
        let mut r = [[0.0; 3]; 3];
        for (i, row) in r.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().enumerate() {
                *cell = self.r[j][i];
            }
        }
        let inv = Xform { r, t: [0.0; 3] };
        let t = inv.rotate(self.t);
        Xform { r, t: [-t[0], -t[1], -t[2]] }
    }
}

/// A face's outer and inner bound edges, and its plane normal when planar.
#[derive(Debug, Clone)]
pub struct Face {
    pub edges: Vec<usize>,
    pub plane_normal: Option<[f64; 3]>,
}

/// The shape of a model: edge polylines and faces, in mm, in the model's own
/// frame (all assembly placements applied).
#[derive(Debug, Clone, Default)]
pub struct Shape {
    pub edges: Vec<Vec<[f64; 3]>>,
    pub faces: Vec<Face>,
    /// Number of solid/shell items read.
    pub solids: usize,
    pub warnings: Vec<String>,
}

impl Shape {
    /// The same shape under a transform.
    pub fn transformed(&self, x: &Xform) -> Shape {
        Shape {
            edges: self.edges.iter().map(|e| e.iter().map(|p| x.apply(*p)).collect()).collect(),
            faces: self
                .faces
                .iter()
                .map(|f| Face { edges: f.edges.clone(), plane_normal: f.plane_normal.map(|n| x.rotate(n)) })
                .collect(),
            solids: self.solids,
            warnings: self.warnings.clone(),
        }
    }
    pub fn bbox(&self) -> Option<([f64; 3], [f64; 3])> {
        let mut it = self.edges.iter().flatten();
        let first = *it.next()?;
        let (mut lo, mut hi) = (first, first);
        for p in it {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        Some((lo, hi))
    }
}

struct Reader<'a> {
    f: &'a StepFile,
    /// Local (representation-frame, mm) polyline per EDGE_CURVE, cached.
    edge_cache: HashMap<u64, Vec<[f64; 3]>>,
    warnings: HashSet<String>,
    /// Points emitted so far, bounded (a small file can instance a large
    /// part many times).
    points: usize,
    max_points: usize,
    /// Representation items visited so far, bounded: shells, solids and
    /// mapped items may list one child many times, so a chain of them with
    /// no faces costs no points but grows exponentially (re-check RH1).
    items: usize,
    max_items: usize,
}

/// Most points a model may expand to (about 1 GB of edges at the cap).
pub const MAX_POINTS: usize = 20_000_000;

/// Most representation-item visits (faces, shells, solids, mapped items,
/// once per instance) a model may expand to. Every drawn face also costs
/// points, so a model under [`MAX_POINTS`] draws far fewer faces than this
/// (Pass 36 fix round 2 measured kicad-packages3D models: see FORK_CHANGES).
pub const MAX_ITEMS: usize = 5_000_000;

const ARC_SEGMENTS_PER_TURN: f64 = 32.0;

impl<'a> Reader<'a> {
    fn ent(&self, id: u64) -> Result<&'a Entity> {
        self.f.entities.get(&id).with_context(|| format!("dangling reference #{id}"))
    }
    fn point(&self, id: u64, unit: f64) -> Result<[f64; 3]> {
        let e = self.ent(id)?;
        let p = e.simple("CARTESIAN_POINT").with_context(|| format!("#{id} is not a CARTESIAN_POINT"))?;
        let c = p.get(1).map(Param::as_list).unwrap_or(&[]);
        let v = |k: usize| c.get(k).and_then(Param::as_num).unwrap_or(0.0);
        if c.is_empty() {
            bail!("#{id}: CARTESIAN_POINT without coordinates");
        }
        Ok([v(0) * unit, v(1) * unit, v(2) * unit])
    }
    fn direction(&self, id: u64) -> Result<[f64; 3]> {
        let e = self.ent(id)?;
        let p = e.simple("DIRECTION").with_context(|| format!("#{id} is not a DIRECTION"))?;
        let c = p.get(1).map(Param::as_list).unwrap_or(&[]);
        let v = |k: usize| c.get(k).and_then(Param::as_num).unwrap_or(0.0);
        normalize([v(0), v(1), v(2)]).with_context(|| format!("#{id}: zero DIRECTION"))
    }
    /// AXIS2_PLACEMENT_3D as a transform from its local frame.
    fn axis(&self, id: u64, unit: f64) -> Result<Xform> {
        let e = self.ent(id)?;
        let p = e
            .simple("AXIS2_PLACEMENT_3D")
            .with_context(|| format!("#{id} is not an AXIS2_PLACEMENT_3D"))?;
        let o = self.point(p.get(1).and_then(Param::as_ref).context("axis location")?, unit)?;
        let z = match p.get(2).and_then(Param::as_ref) {
            Some(d) => self.direction(d)?,
            None => [0.0, 0.0, 1.0],
        };
        let xr = match p.get(3).and_then(Param::as_ref) {
            Some(d) => self.direction(d)?,
            None => if z[0].abs() < 0.9 { [1.0, 0.0, 0.0] } else { [0.0, 1.0, 0.0] },
        };
        // Orthogonalise x against z (ISO 10303-42 first_proj_axis).
        let d = dot(xr, z);
        let x = normalize([xr[0] - d * z[0], xr[1] - d * z[1], xr[2] - d * z[2]]).context("axis x parallel to z")?;
        let y = cross(z, x);
        Ok(Xform { r: [[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]], t: o })
    }

    fn vertex(&self, id: u64, unit: f64) -> Result<[f64; 3]> {
        let e = self.ent(id)?;
        let p = e.simple("VERTEX_POINT").with_context(|| format!("#{id} is not a VERTEX_POINT"))?;
        self.point(p.get(1).and_then(Param::as_ref).context("vertex point")?, unit)
    }

    /// Unwrap SURFACE_CURVE / SEAM_CURVE / TRIMMED_CURVE to the 3D curve.
    fn basis_curve(&self, mut id: u64) -> Result<u64> {
        for _ in 0..8 {
            let e = self.ent(id)?;
            let next = match e.name() {
                "SURFACE_CURVE" | "SEAM_CURVE" | "INTERSECTION_CURVE" | "TRIMMED_CURVE" => {
                    e.parts[0].1.get(1).and_then(Param::as_ref)
                }
                _ => None,
            };
            match next {
                Some(n) => id = n,
                None => return Ok(id),
            }
        }
        Ok(id)
    }

    fn edge(&mut self, id: u64, unit: f64) -> Result<Vec<[f64; 3]>> {
        if let Some(p) = self.edge_cache.get(&id) {
            return Ok(p.clone());
        }
        let e = self.ent(id)?;
        let p = e.simple("EDGE_CURVE").with_context(|| format!("#{id} is not an EDGE_CURVE"))?;
        let v1id = p.get(1).and_then(Param::as_ref).context("edge start")?;
        let v2id = p.get(2).and_then(Param::as_ref).context("edge end")?;
        let p1 = self.vertex(v1id, unit)?;
        let p2 = self.vertex(v2id, unit)?;
        let curve = self.basis_curve(p.get(3).and_then(Param::as_ref).context("edge curve")?)?;
        let same_sense = !matches!(p.get(4), Some(Param::Enum(s)) if s == "F");
        let ce = self.ent(curve)?;
        let conic = match ce.name() {
            "CIRCLE" => {
                let a = &ce.parts[0].1;
                let ax = self.axis(a.get(1).and_then(Param::as_ref).context("circle axis")?, unit)?;
                let r = a.get(2).and_then(Param::as_num).context("circle radius")? * unit;
                Some((ax, r, r))
            }
            "ELLIPSE" => {
                let a = &ce.parts[0].1;
                let ax = self.axis(a.get(1).and_then(Param::as_ref).context("ellipse axis")?, unit)?;
                let r1 = a.get(2).and_then(Param::as_num).context("ellipse semi-axis 1")? * unit;
                let r2 = a.get(3).and_then(Param::as_num).context("ellipse semi-axis 2")? * unit;
                Some((ax, r1, r2))
            }
            "LINE" => None,
            other => {
                self.warnings.insert(format!("{other} edges are read by their end vertices"));
                None
            }
        };
        let poly = match conic {
            None => vec![p1, p2],
            Some((ax, r1, r2)) => {
                let inv = ax.inverse();
                let param = |p: [f64; 3]| {
                    let q = inv.apply(p);
                    (q[1] / r2).atan2(q[0] / r1)
                };
                let (mut t0, mut t1) = if v1id == v2id {
                    (0.0, std::f64::consts::TAU)
                } else if same_sense {
                    (param(p1), param(p2))
                } else {
                    (param(p2), param(p1))
                };
                if v1id != v2id {
                    while t1 <= t0 {
                        t1 += std::f64::consts::TAU;
                    }
                    if t1 - t0 > std::f64::consts::TAU {
                        t0 = t1 - std::f64::consts::TAU;
                    }
                }
                let n = (((t1 - t0) / std::f64::consts::TAU) * ARC_SEGMENTS_PER_TURN).ceil().max(2.0) as usize;
                (0..=n)
                    .map(|k| {
                        let t = t0 + (t1 - t0) * k as f64 / n as f64;
                        ax.apply([r1 * t.cos(), r2 * t.sin(), 0.0])
                    })
                    .collect()
            }
        };
        self.edge_cache.insert(id, poly.clone());
        Ok(poly)
    }

    /// Edges of one bound (FACE_BOUND / FACE_OUTER_BOUND).
    fn bound_edges(&mut self, id: u64, unit: f64, out: &mut Vec<Vec<[f64; 3]>>) -> Result<()> {
        let e = self.ent(id)?;
        let lp = e.parts[0].1.get(1).and_then(Param::as_ref).context("bound loop")?;
        let le = self.ent(lp)?;
        match le.name() {
            "EDGE_LOOP" => {
                let list = le.parts[0].1.get(1).map(Param::as_list).unwrap_or(&[]).to_vec();
                for oe in list {
                    let oe = oe.as_ref().context("oriented edge")?;
                    let o = self.ent(oe)?;
                    let ec = match o.name() {
                        "ORIENTED_EDGE" => o.parts[0].1.get(3).and_then(Param::as_ref).context("oriented edge element")?,
                        "EDGE_CURVE" => oe,
                        other => bail!("#{oe}: unexpected {other} in an EDGE_LOOP"),
                    };
                    out.push(self.edge(ec, unit)?);
                }
            }
            "POLY_LOOP" => {
                let pts: Vec<[f64; 3]> = le.parts[0].1.get(1).map(Param::as_list).unwrap_or(&[]).iter()
                    .filter_map(Param::as_ref)
                    .map(|p| self.point(p, unit))
                    .collect::<Result<_>>()?;
                for k in 0..pts.len() {
                    out.push(vec![pts[k], pts[(k + 1) % pts.len()]]);
                }
            }
            "VERTEX_LOOP" => {
                let v = le.parts[0].1.get(1).and_then(Param::as_ref).context("vertex loop")?;
                let p = self.vertex(v, unit)?;
                out.push(vec![p]);
            }
            other => bail!("#{lp}: unexpected loop type {other}"),
        }
        Ok(())
    }

    /// Append a face (in its representation frame) to the shape under `x`.
    fn face(&mut self, id: u64, unit: f64, x: &Xform, shape: &mut Shape) -> Result<()> {
        let e = self.ent(id)?;
        let p = &e.parts[0].1;
        let bounds: Vec<u64> = p.get(1).map(Param::as_list).unwrap_or(&[]).iter().filter_map(Param::as_ref).collect();
        let normal = match p.get(2).and_then(Param::as_ref) {
            Some(s) => {
                let se = self.ent(s)?;
                if se.name() == "PLANE" {
                    let ax = self.axis(se.parts[0].1.get(1).and_then(Param::as_ref).context("plane axis")?, unit)?;
                    Some(x.rotate(ax.rotate([0.0, 0.0, 1.0])))
                } else {
                    None
                }
            }
            None => None,
        };
        let mut polys = Vec::new();
        for b in bounds {
            self.bound_edges(b, unit, &mut polys)?;
        }
        if polys.is_empty() {
            // A face with no bounds draws nothing.
            return Ok(());
        }
        let mut idx = Vec::with_capacity(polys.len());
        for poly in polys {
            self.points += poly.len();
            if self.points > self.max_points {
                bail!("the model expands to more than {} edge points", self.max_points);
            }
            idx.push(shape.edges.len());
            shape.edges.push(poly.into_iter().map(|q| x.apply(q)).collect());
        }
        shape.faces.push(Face { edges: idx, plane_normal: normal });
        Ok(())
    }

    /// Walk a representation item (solid, shell, face, mapped item).
    fn item(&mut self, id: u64, unit: f64, x: &Xform, shape: &mut Shape, depth: usize) -> Result<()> {
        if depth > 32 {
            bail!("representation items nest deeper than 32 levels");
        }
        self.items += 1;
        if self.items > self.max_items {
            bail!("the model expands to more than {} representation items (shells or mapped items listing their children many times)", self.max_items);
        }
        let e = self.ent(id)?;
        match e.name() {
            "MANIFOLD_SOLID_BREP" | "FACETED_BREP" => {
                shape.solids += 1;
                let s = e.parts[0].1.get(1).and_then(Param::as_ref).context("solid shell")?;
                self.item(s, unit, x, shape, depth + 1)
            }
            "BREP_WITH_VOIDS" => {
                shape.solids += 1;
                let mut refs = Vec::new();
                for p in e.parts[0].1.get(1..).unwrap_or(&[]) {
                    p.refs_into(&mut refs);
                }
                for r in refs {
                    self.item(r, unit, x, shape, depth + 1)?;
                }
                Ok(())
            }
            "SHELL_BASED_SURFACE_MODEL" => {
                shape.solids += 1;
                let mut refs = Vec::new();
                if let Some(p) = e.parts[0].1.get(1) {
                    p.refs_into(&mut refs);
                }
                for r in refs {
                    self.item(r, unit, x, shape, depth + 1)?;
                }
                Ok(())
            }
            "CLOSED_SHELL" | "OPEN_SHELL" | "ORIENTED_CLOSED_SHELL" | "CONNECTED_FACE_SET" => {
                let mut refs = Vec::new();
                for p in e.parts[0].1.get(1..).unwrap_or(&[]) {
                    p.refs_into(&mut refs);
                }
                for f in refs {
                    self.item(f, unit, x, shape, depth + 1)?;
                }
                Ok(())
            }
            "ADVANCED_FACE" | "FACE_SURFACE" | "FACE" => self.face(id, unit, x, shape),
            "MAPPED_ITEM" => {
                let p = &e.parts[0].1;
                let map = self.ent(p.get(1).and_then(Param::as_ref).context("mapping source")?)?;
                let mp = map.simple("REPRESENTATION_MAP").context("MAPPED_ITEM without REPRESENTATION_MAP")?;
                let rep = mp.get(1).and_then(Param::as_ref).context("mapped representation")?;
                let child_unit = self.rep_unit(rep);
                let origin = self.axis(mp.first().and_then(Param::as_ref).context("mapping origin")?, child_unit)?;
                let target = self.axis(p.get(2).and_then(Param::as_ref).context("mapping target")?, unit)?;
                let xc = x.then_after(&target.then_after(&origin.inverse()));
                self.representation(rep, &xc, shape, depth + 1)
            }
            // Placements, styles, curves and point sets carry no body faces.
            _ => Ok(()),
        }
    }

    fn rep_items(&self, rep: u64) -> Vec<u64> {
        let Ok(e) = self.ent(rep) else { return Vec::new() };
        let Some((_, p)) = e.parts.iter().find(|(n, _)| is_shape_rep(n)) else { return Vec::new() };
        p.get(1).map(Param::as_list).unwrap_or(&[]).iter().filter_map(Param::as_ref).collect()
    }

    /// Length unit (mm per model unit) of a representation's context.
    fn rep_unit(&self, rep: u64) -> f64 {
        let ctx = self.ent(rep).ok().and_then(|e| {
            e.parts.iter().find(|(n, _)| is_shape_rep(n)).and_then(|(_, p)| p.get(2).and_then(Param::as_ref))
        });
        ctx.and_then(|c| self.context_unit(c)).unwrap_or(1.0)
    }

    fn context_unit(&self, ctx: u64) -> Option<f64> {
        let e = self.ent(ctx).ok()?;
        let units = e.part("GLOBAL_UNIT_ASSIGNED_CONTEXT")?;
        let list = units.first()?.as_list();
        list.iter().filter_map(Param::as_ref).find_map(|u| self.length_unit(u, 0))
    }

    fn length_unit(&self, id: u64, depth: usize) -> Option<f64> {
        if depth > 4 {
            return None;
        }
        let e = self.ent(id).ok()?;
        e.part("LENGTH_UNIT")?;
        if let Some(si) = e.part("SI_UNIT") {
            let prefix = match si.first() {
                Some(Param::Enum(p)) => p.as_str(),
                _ => "",
            };
            let metre = match prefix {
                "" => 1.0,
                "MILLI" => 1e-3,
                "CENTI" => 1e-2,
                "DECI" => 1e-1,
                "MICRO" => 1e-6,
                "NANO" => 1e-9,
                "KILO" => 1e3,
                _ => return None,
            };
            return Some(metre * 1000.0);
        }
        if let Some(conv) = e.part("CONVERSION_BASED_UNIT") {
            let m = self.ent(conv.get(1)?.as_ref()?).ok()?;
            let mp = m.parts.iter().find(|(n, _)| n.contains("MEASURE_WITH_UNIT"))?.1.clone();
            let factor = mp.first()?.as_num()?;
            let unit = self.length_unit(mp.get(1)?.as_ref()?, depth + 1)?;
            return Some(factor * unit);
        }
        None
    }

    fn representation(&mut self, rep: u64, x: &Xform, shape: &mut Shape, depth: usize) -> Result<()> {
        let unit = self.rep_unit(rep);
        for item in self.rep_items(rep) {
            self.item(item, unit, x, shape, depth + 1)?;
        }
        Ok(())
    }
}

fn is_shape_rep(name: &str) -> bool {
    name.ends_with("SHAPE_REPRESENTATION") && name != "CONTEXT_DEPENDENT_SHAPE_REPRESENTATION"
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn normalize(v: [f64; 3]) -> Option<[f64; 3]> {
    let n = dot(v, v).sqrt();
    (n > 1e-12 && n.is_finite()).then(|| [v[0] / n, v[1] / n, v[2] / n])
}

/// [`read_shape`] that also turns a panic into an error, for untrusted
/// files (downloads, libraries): one bad model is one refusal or one
/// `unreadable` row, never a dead server. The reader itself has no known
/// panic and bounds its work (`MAX_NESTING`, the item depth, the instance,
/// item-visit and point caps); this is the second line.
pub fn read_shape_guarded(text: &str) -> Result<Shape> {
    match std::panic::catch_unwind(|| read_shape(text)) {
        Ok(r) => r,
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
            bail!("the STEP reader failed on this file ({msg})")
        }
    }
}

/// Read a STEP model's shape: every root representation and, through the
/// assembly relationships, every instance of its components, in mm.
pub fn read_shape(text: &str) -> Result<Shape> {
    read_shape_counted(text, MAX_POINTS, MAX_ITEMS).map(|(s, _)| s)
}

#[cfg(test)]
fn read_shape_within(text: &str, max_points: usize) -> Result<Shape> {
    read_shape_counted(text, max_points, MAX_ITEMS).map(|(s, _)| s)
}

/// [`read_shape`] with explicit caps; also returns (points, item visits).
pub(crate) fn read_shape_counted(text: &str, max_points: usize, max_items: usize) -> Result<(Shape, (usize, usize))> {
    let f = parse(text)?;
    let mut reps: Vec<u64> = f
        .entities
        .iter()
        .filter(|(_, e)| e.parts.iter().any(|(n, _)| is_shape_rep(n)))
        .map(|(id, _)| *id)
        .collect();
    reps.sort_unstable();
    // Relationships (ISO 10303-42/-43, CAx-IF assembly practice).
    // - With a transformation (`REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION`):
    //   rep_1 (the component) is placed in rep_2 (the assembly).
    // - Without one: the two representations are one shape (a part's
    //   `SHAPE_REPRESENTATION` tied to its B-rep), in either order. They are
    //   joined into one group, drawn wherever any member is placed (Pass 36
    //   fix round, M1: reading SRR(SR, ABSR) as child → parent dropped the
    //   assembly placement of the B-rep).
    let mut rd = Reader { f: &f, edge_cache: HashMap::new(), warnings: HashSet::new(), points: 0, max_points, items: 0, max_items };
    let mut parent: HashMap<u64, u64> = reps.iter().map(|r| (*r, *r)).collect();
    fn root_of(parent: &mut HashMap<u64, u64>, mut x: u64) -> u64 {
        let mut hops = 0;
        while let Some(&p) = parent.get(&x) {
            if p == x || hops > 1_000_000 {
                break;
            }
            x = p;
            hops += 1;
        }
        x
    }
    let mut placed: Vec<(u64, u64, Xform)> = Vec::new();
    let mut ids: Vec<&u64> = f.entities.keys().collect();
    ids.sort_unstable();
    for id in ids {
        let e = &f.entities[id];
        let rel = e
            .part("REPRESENTATION_RELATIONSHIP")
            .or_else(|| e.part("SHAPE_REPRESENTATION_RELATIONSHIP").filter(|p| p.len() >= 4));
        let Some(rel) = rel else { continue };
        let (Some(c), Some(p)) = (rel.get(2).and_then(Param::as_ref), rel.get(3).and_then(Param::as_ref)) else {
            continue;
        };
        if !parent.contains_key(&c) || !parent.contains_key(&p) {
            continue;
        }
        match e.part("REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION") {
            Some(t) => {
                let mut x = Xform::IDENTITY;
                if let Some(tid) = t.first().and_then(Param::as_ref) {
                    let te = rd.ent(tid)?;
                    if let Some(idt) = te.simple("ITEM_DEFINED_TRANSFORMATION") {
                        let a1 = rd.axis(idt.get(2).and_then(Param::as_ref).context("transform item 1")?, rd.rep_unit(c))?;
                        let a2 = rd.axis(idt.get(3).and_then(Param::as_ref).context("transform item 2")?, rd.rep_unit(p))?;
                        x = a2.then_after(&a1.inverse());
                    } else {
                        rd.warnings.insert(format!("{} placements are not read (identity used)", te.name()));
                    }
                }
                placed.push((c, p, x));
            }
            None => {
                let (a, b) = (root_of(&mut parent, c), root_of(&mut parent, p));
                if a != b {
                    parent.insert(a.max(b), a.min(b));
                }
            }
        }
    }
    let mut groups: HashMap<u64, Vec<u64>> = HashMap::new();
    for r in &reps {
        let g = root_of(&mut parent, *r);
        groups.entry(g).or_default().push(*r);
    }
    let mut children: HashMap<u64, Vec<(u64, Xform)>> = HashMap::new();
    let mut is_child: HashSet<u64> = HashSet::new();
    // A representation drawn through a MAPPED_ITEM is not a root of its own.
    for e in f.entities.values() {
        if let Some(rep) = e.simple("REPRESENTATION_MAP").and_then(|p| p.get(1)).and_then(Param::as_ref) {
            if parent.contains_key(&rep) {
                is_child.insert(root_of(&mut parent, rep));
            }
        }
    }
    for (c, p, x) in placed {
        let (gc, gp) = (root_of(&mut parent, c), root_of(&mut parent, p));
        if gc == gp {
            continue;
        }
        children.entry(gp).or_default().push((gc, x));
        is_child.insert(gc);
    }
    let mut group_ids: Vec<u64> = groups.keys().copied().collect();
    group_ids.sort_unstable();
    let roots: Vec<u64> = group_ids.iter().copied().filter(|g| !is_child.contains(g)).collect();
    let roots = if roots.is_empty() { group_ids.clone() } else { roots };
    let mut shape = Shape::default();
    let mut stack: Vec<(u64, Xform, usize, Vec<u64>)> = roots.into_iter().rev().map(|r| (r, Xform::IDENTITY, 0, vec![])).collect();
    let mut visits = 0usize;
    while let Some((group, x, depth, path)) = stack.pop() {
        visits += 1;
        if visits > 100_000 {
            bail!("STEP assembly expands to more than 100000 instances");
        }
        for rep in groups.get(&group).map(Vec::as_slice).unwrap_or(&[]) {
            rd.representation(*rep, &x, &mut shape, depth)?;
        }
        if let Some(kids) = children.get(&group) {
            for (c, cx) in kids.iter().rev() {
                if path.contains(c) || *c == group {
                    continue;
                }
                let mut p2 = path.clone();
                p2.push(group);
                stack.push((*c, x.then_after(cx), depth + 1, p2));
            }
        }
    }
    if shape.faces.is_empty() {
        bail!("no B-rep faces found (the model holds no solids or shells this reader understands)");
    }
    let mut w: Vec<String> = rd.warnings.into_iter().collect();
    w.sort();
    shape.warnings = w;
    Ok((shape, (rd.points, rd.items)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_complex_strings_and_comments() {
        let text = "ISO-10303-21;\nHEADER;\n/* c */\nENDSEC;\nDATA;\n#1=CARTESIAN_POINT('it''s',(1.,-2.5E0,3.E-1));\n/* note */\n#2 = ( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );\n#3=X($,*,#1,(#1,#2),LENGTH_MEASURE(2.));\nENDSEC;\nEND-ISO-10303-21;\n";
        let f = parse(text).unwrap();
        assert_eq!(f.entities.len(), 3);
        let p = f.entities[&1].simple("CARTESIAN_POINT").unwrap();
        assert_eq!(p[0], Param::Str("it's".into()));
        assert_eq!(p[1], Param::List(vec![Param::Num(1.0), Param::Num(-2.5), Param::Num(0.3)]));
        assert_eq!(f.entities[&2].parts.len(), 3);
        assert_eq!(f.entities[&2].part("SI_UNIT").unwrap()[0], Param::Enum("MILLI".into()));
        let x = f.entities[&3].simple("X").unwrap();
        assert_eq!(x[0], Param::Unset);
        assert_eq!(x[1], Param::Derived);
        assert_eq!(x[4], Param::Typed("LENGTH_MEASURE".into(), vec![Param::Num(2.0)]));
    }

    #[test]
    fn refuses_non_step_text() {
        assert!(parse("hello").is_err());
    }

    #[test]
    fn xform_inverse_round_trips() {
        let a = Xform { r: [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]], t: [1.0, 2.0, 3.0] };
        let p = [0.3, -0.7, 2.0];
        let q = a.inverse().apply(a.apply(p));
        for k in 0..3 {
            assert!((q[k] - p[k]).abs() < 1e-12);
        }
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    const HEAD: &str = "ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\n";

    /// A unit square face in a part representation `#41`, with a context `#21` in `unit`.
    fn part(unit: &str) -> String {
        format!(
            "#1=CARTESIAN_POINT('',(0.,0.,0.));\n#2=CARTESIAN_POINT('',(1.,0.,0.));\n#3=CARTESIAN_POINT('',(1.,1.,0.));\n#4=CARTESIAN_POINT('',(0.,1.,0.));\n\
#11=POLY_LOOP('',(#1,#2,#3,#4));\n#10=FACE_OUTER_BOUND('',#11,.T.);\n#12=FACE('',(#10));\n#13=CLOSED_SHELL('',(#12));\n#14=MANIFOLD_SOLID_BREP('',#13);\n\
{unit}\n#21=( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNIT_ASSIGNED_CONTEXT((#20)) REPRESENTATION_CONTEXT('','') );\n\
#30=CARTESIAN_POINT('',(0.,0.,0.));\n#31=AXIS2_PLACEMENT_3D('',#30,$,$);\n"
        )
    }
    const MM: &str = "#20=( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );";

    #[test]
    fn review_unterminated_enum_is_an_error_not_a_panic() {
        let r = std::panic::catch_unwind(|| parse("ISO-10303-21;\nDATA;\n#1=X(.T"));
        assert!(r.is_ok(), "parse panicked on a truncated file");
        assert!(r.unwrap().is_err());
    }

    #[test]
    fn review_empty_shell_is_an_error_not_a_panic() {
        let text = format!("{HEAD}#1=SHAPE_REPRESENTATION('',(#2),$);\n#2=MANIFOLD_SOLID_BREP('',#3);\n#3=CLOSED_SHELL();\nENDSEC;\n");
        let r = std::panic::catch_unwind(|| read_shape(&text));
        assert!(r.is_ok(), "read_shape panicked on CLOSED_SHELL()");
    }

    #[test]
    fn review_data_keyword_inside_a_header_string() {
        let text = "ISO-10303-21;\nHEADER;\nFILE_NAME('METADATA;x','',(''),(''),'','','');\nENDSEC;\nDATA;\n#1=CARTESIAN_POINT('',(1.,2.,3.));\nENDSEC;\n";
        let f = parse(text);
        assert!(f.is_ok(), "{:?}", f.err());
        assert_eq!(f.unwrap().entities.len(), 1);
    }

    #[test]
    fn review_inch_context_scales_to_mm() {
        let unit = "#20=( CONVERSION_BASED_UNIT('INCH',#22) LENGTH_UNIT() NAMED_UNIT(#23) );\n#22=LENGTH_MEASURE_WITH_UNIT(LENGTH_MEASURE(25.4),#24);\n#23=DIMENSIONAL_EXPONENTS(1.,0.,0.,0.,0.,0.,0.);\n#24=( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );";
        let text = format!("{HEAD}{}#41=ADVANCED_BREP_SHAPE_REPRESENTATION('p',(#14,#31),#21);\nENDSEC;\n", part(unit));
        let s = read_shape(&text).unwrap();
        let (lo, hi) = s.bbox().unwrap();
        assert!((hi[0] - lo[0] - 25.4).abs() < 1e-9, "{lo:?} {hi:?}");
    }

    /// Part SR #40 (axis only) linked to its B-rep #41 by a plain SRR(SR, ABSR),
    /// and placed in assembly #50 at x = 10 by an RR with transformation.
    #[test]
    fn review_srr_shape_to_brep_then_assembly_transform() {
        let mut bad: Vec<(&str, f64)> = Vec::new();
        for (order, srr) in [("SR,ABSR", "#42=SHAPE_REPRESENTATION_RELATIONSHIP('','',#40,#41);"), ("ABSR,SR", "#42=SHAPE_REPRESENTATION_RELATIONSHIP('','',#41,#40);")] {
            let text = format!(
                "{HEAD}{}#40=SHAPE_REPRESENTATION('part',(#31),#21);\n#41=ADVANCED_BREP_SHAPE_REPRESENTATION('part',(#14,#31),#21);\n{srr}\n\
#51=CARTESIAN_POINT('',(10.,0.,0.));\n#52=AXIS2_PLACEMENT_3D('',#51,$,$);\n#50=SHAPE_REPRESENTATION('asm',(#31,#52),#21);\n\
#53=ITEM_DEFINED_TRANSFORMATION('','',#31,#52);\n#54=( REPRESENTATION_RELATIONSHIP('','',#40,#50) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#53) SHAPE_REPRESENTATION_RELATIONSHIP() );\nENDSEC;\n",
                part(MM)
            );
            let s = read_shape(&text).unwrap();
            let (lo, hi) = s.bbox().unwrap();
            eprintln!("{order}: x {:.3}..{:.3}", lo[0], hi[0]);
            bad.push((order, lo[0]));
        }
        assert!(bad.iter().all(|b| (b.1 - 10.0).abs() < 1e-9), "the assembly transform was lost: {bad:?}");
    }

    /// Run alone: `cargo test review_deep_nesting -- --ignored`. A 2 MiB stack
    /// (tokio's blocking-thread default) and 100 000 nested lists.
    #[test]
    fn review_deep_nesting_overflows_a_2mib_stack() {
        let mut s = String::from("ISO-10303-21;\nDATA;\n#1=X(");
        s.push_str(&"(".repeat(100_000));
        s.push_str(&")".repeat(100_000));
        s.push_str(");\nENDSEC;\n");
        // Fix round (H1): the nesting limit makes this an error on a 2 MiB stack.
        let h = std::thread::Builder::new().stack_size(2 << 20).spawn(move || parse(&s).is_ok()).unwrap();
        assert_eq!(h.join().ok(), Some(false), "deep nesting must be a clean error");
    }

    /// Timing on a large real model (path from KONNECT_REVIEW_STEP).
    #[test]
    fn review_large_model_timing() {
        let Ok(p) = std::env::var("KONNECT_REVIEW_STEP") else { return };
        let text = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
        let t = std::time::Instant::now();
        let s = read_shape(&text).unwrap();
        eprintln!("{p}: {} bytes, {} edges, {} faces in {:?}", text.len(), s.edges.len(), s.faces.len(), t.elapsed());
    }
}

/// Fix round (2026-12-04): fuzz-style robustness and the transform paths the
/// review's mutations showed were untested (L1).
#[cfg(test)]
mod robustness_tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/model3d/sot3_fixture.step");
    const HEAD: &str = "ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\n";
    const CTX: &str = "#20=( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );\n#21=( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNIT_ASSIGNED_CONTEXT((#20)) REPRESENTATION_CONTEXT('','') );\n#30=CARTESIAN_POINT('',(0.,0.,0.));\n#31=AXIS2_PLACEMENT_3D('',#30,$,$);\n";
    /// A unit square face (0..1, 0..1, 0) in B-rep #14.
    const SQUARE: &str = "#1=CARTESIAN_POINT('',(0.,0.,0.));\n#2=CARTESIAN_POINT('',(1.,0.,0.));\n#3=CARTESIAN_POINT('',(1.,1.,0.));\n#4=CARTESIAN_POINT('',(0.,1.,0.));\n#11=POLY_LOOP('',(#1,#2,#3,#4));\n#10=FACE_OUTER_BOUND('',#11,.T.);\n#12=FACE('',(#10));\n#13=CLOSED_SHELL('',(#12));\n#14=MANIFOLD_SOLID_BREP('',#13);\n";

    fn no_panic(text: &str) -> bool {
        std::panic::catch_unwind(|| {
            let _ = read_shape(text);
        })
        .is_ok()
    }

    #[test]
    fn truncations_and_byte_damage_never_panic() {
        assert!(read_shape(FIXTURE).is_ok());
        let b = FIXTURE.as_bytes();
        let mut panics = Vec::new();
        for cut in (0..b.len()).step_by(3) {
            let t = String::from_utf8_lossy(&b[..cut]);
            if !no_panic(&t) {
                panics.push(format!("truncated at {cut}"));
            }
        }
        for (k, at) in (40..b.len()).step_by(11).enumerate() {
            let mut d = b.to_vec();
            d[at] = b"()'.#;0$*,\"="[k % 12];
            if !no_panic(&String::from_utf8_lossy(&d)) {
                panics.push(format!("byte {at} replaced"));
            }
        }
        assert!(panics.is_empty(), "{panics:?}");
        // The guarded entry point is an error, not a panic, on the same input.
        assert!(read_shape_guarded(&FIXTURE[..FIXTURE.len() / 2]).is_err());
    }

    #[test]
    fn empty_and_degenerate_entities_are_errors() {
        for body in [
            "#1=SHAPE_REPRESENTATION('',(#2),$);\n#2=MANIFOLD_SOLID_BREP('',#3);\n#3=CLOSED_SHELL();\n",
            "#1=();\n",
            "#1=SHAPE_REPRESENTATION('',(#2),$);\n#2=BREP_WITH_VOIDS();\n",
            "#1=SHAPE_REPRESENTATION('',(#2),$);\n#2=MAPPED_ITEM();\n",
            "#1=SHAPE_REPRESENTATION('',(#2),$);\n#2=FACE();\n",
            "#1=SHAPE_REPRESENTATION('',(#1),$);\n",
            "#1=X(\"0123\n",
            "#1=X('abc\n",
        ] {
            let text = format!("{HEAD}{body}ENDSEC;\n");
            let r = std::panic::catch_unwind(|| read_shape(&text));
            assert!(matches!(r, Ok(Err(_))), "{body:?} must be a clean error");
        }
    }

    #[test]
    fn the_point_budget_stops_an_expanding_model() {
        let n = read_shape(FIXTURE).unwrap().edges.iter().map(Vec::len).sum::<usize>();
        assert!(read_shape_within(FIXTURE, n).is_ok());
        let e = read_shape_within(FIXTURE, n - 1).unwrap_err().to_string();
        assert!(e.contains("more than"), "{e}");
    }

    #[test]
    fn data_section_must_be_the_keyword() {
        // A comment or a longer word holding DATA; is not the section.
        let t = "ISO-10303-21;\nHEADER;\n/* DATA; */\nFILE_DESCRIPTION(('X'),'2;1');\nMYDATA;\nENDSEC;\nDATA;\n#1=CARTESIAN_POINT('',(1.,2.,3.));\nENDSEC;\n";
        assert_eq!(parse(t).unwrap().entities.len(), 1);
        assert!(parse("ISO-10303-21;\nHEADER;\nFILE_NAME('DATA;');\nENDSEC;\n").is_err());
    }

    /// MAPPED_ITEM: the child appears at target ∘ origin⁻¹ (ISO 10303-43).
    #[test]
    fn mapped_item_uses_target_and_origin() {
        let text = format!(
            "{HEAD}{SQUARE}{CTX}#40=ADVANCED_BREP_SHAPE_REPRESENTATION('part',(#14,#42),#21);\n#41=CARTESIAN_POINT('',(1.,0.,0.));\n#42=AXIS2_PLACEMENT_3D('',#41,$,$);\n\
#43=REPRESENTATION_MAP(#42,#40);\n#44=CARTESIAN_POINT('',(5.,0.,0.));\n#46=DIRECTION('',(0.,0.,1.));\n#47=DIRECTION('',(0.,1.,0.));\n#45=AXIS2_PLACEMENT_3D('',#44,#46,#47);\n\
#48=MAPPED_ITEM('',#43,#45);\n#50=SHAPE_REPRESENTATION('asm',(#48),#21);\nENDSEC;\n"
        );
        let s = read_shape(&text).unwrap();
        let (lo, hi) = s.bbox().unwrap();
        // Origin at x = 1, target at x = 5 turned +90° about z: the square's
        // (0..1, 0..1) lands at x 4..5, y −1..0.
        assert!((lo[0] - 4.0).abs() < 1e-9 && (hi[0] - 5.0).abs() < 1e-9, "{lo:?} {hi:?}");
        assert!((lo[1] + 1.0).abs() < 1e-9 && hi[1].abs() < 1e-9, "{lo:?} {hi:?}");
    }

    /// ITEM_DEFINED_TRANSFORMATION(item1 in the child, item2 in the parent):
    /// the child's item1 frame goes onto the parent's item2 frame.
    #[test]
    fn item_defined_transformation_maps_item1_onto_item2() {
        let text = format!(
            "{HEAD}{SQUARE}{CTX}#40=ADVANCED_BREP_SHAPE_REPRESENTATION('part',(#14,#42),#21);\n#41=CARTESIAN_POINT('',(1.,0.,0.));\n#42=AXIS2_PLACEMENT_3D('',#41,$,$);\n\
#44=CARTESIAN_POINT('',(10.,0.,0.));\n#46=DIRECTION('',(0.,0.,1.));\n#47=DIRECTION('',(0.,1.,0.));\n#45=AXIS2_PLACEMENT_3D('',#44,#46,#47);\n\
#50=SHAPE_REPRESENTATION('asm',(#31,#45),#21);\n#53=ITEM_DEFINED_TRANSFORMATION('','',#42,#45);\n\
#54=( REPRESENTATION_RELATIONSHIP('','',#40,#50) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#53) SHAPE_REPRESENTATION_RELATIONSHIP() );\nENDSEC;\n"
        );
        let s = read_shape(&text).unwrap();
        let (lo, hi) = s.bbox().unwrap();
        // (x, y) → (10 − y, x − 1): x 9..10, y −1..0.
        assert!((lo[0] - 9.0).abs() < 1e-9 && (hi[0] - 10.0).abs() < 1e-9, "{lo:?} {hi:?}");
        assert!((lo[1] + 1.0).abs() < 1e-9 && hi[1].abs() < 1e-9, "{lo:?} {hi:?}");
    }

    /// M1 on a two-level assembly: plain SRRs in both orders, nested placements.
    #[test]
    fn plain_relationships_follow_their_partner_through_two_levels() {
        for srr in ["#42=SHAPE_REPRESENTATION_RELATIONSHIP('','',#39,#40);", "#42=SHAPE_REPRESENTATION_RELATIONSHIP('','',#40,#39);"] {
            let text = format!(
                "{HEAD}{SQUARE}{CTX}#39=SHAPE_REPRESENTATION('part',(#31),#21);\n#40=ADVANCED_BREP_SHAPE_REPRESENTATION('part',(#14,#31),#21);\n{srr}\n\
#51=CARTESIAN_POINT('',(10.,0.,0.));\n#52=AXIS2_PLACEMENT_3D('',#51,$,$);\n#50=SHAPE_REPRESENTATION('sub',(#31,#52),#21);\n\
#53=ITEM_DEFINED_TRANSFORMATION('','',#31,#52);\n#54=( REPRESENTATION_RELATIONSHIP('','',#39,#50) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#53) SHAPE_REPRESENTATION_RELATIONSHIP() );\n\
#61=CARTESIAN_POINT('',(0.,0.,3.));\n#62=AXIS2_PLACEMENT_3D('',#61,$,$);\n#60=SHAPE_REPRESENTATION('top',(#31,#62),#21);\n\
#63=ITEM_DEFINED_TRANSFORMATION('','',#31,#62);\n#64=( REPRESENTATION_RELATIONSHIP('','',#50,#60) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#63) SHAPE_REPRESENTATION_RELATIONSHIP() );\nENDSEC;\n"
            );
            let s = read_shape(&text).unwrap();
            let (lo, hi) = s.bbox().unwrap();
            assert_eq!(s.faces.len(), 1, "{srr}: the part is drawn once");
            assert!((lo[0] - 10.0).abs() < 1e-9 && (hi[2] - 3.0).abs() < 1e-9 && (lo[2] - 3.0).abs() < 1e-9, "{srr}: {lo:?} {hi:?}");
        }
    }
}

/// Pass 36 re-check (2026-12-04): counterexamples against the fix round.
#[cfg(test)]
mod recheck_tests {
    use super::*;

    const HEAD: &str = "ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\n";
    const CTX: &str = "#20=( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );\n#21=( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNIT_ASSIGNED_CONTEXT((#20)) REPRESENTATION_CONTEXT('','') );\n#30=CARTESIAN_POINT('',(0.,0.,0.));\n#31=AXIS2_PLACEMENT_3D('',#30,$,$);\n";
    const SQUARE: &str = "#1=CARTESIAN_POINT('',(0.,0.,0.));\n#2=CARTESIAN_POINT('',(1.,0.,0.));\n#3=CARTESIAN_POINT('',(1.,1.,0.));\n#4=CARTESIAN_POINT('',(0.,1.,0.));\n#11=POLY_LOOP('',(#1,#2,#3,#4));\n#10=FACE_OUTER_BOUND('',#11,.T.);\n#12=FACE('',(#10));\n#13=CLOSED_SHELL('',(#12));\n#14=MANIFOLD_SOLID_BREP('',#13);\n";

    /// Runs read_shape on a thread; Some(result is_ok) if it ends within `secs`.
    fn within(text: String, secs: u64) -> Option<bool> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(|| read_shape_guarded(&text).is_ok());
            let _ = tx.send(r.unwrap_or(false));
        });
        rx.recv_timeout(std::time::Duration::from_secs(secs)).ok()
    }

    /// A shell that lists itself eight times: items recurse to depth 32 with
    /// fan-out 8 and no faces, so neither the point budget nor the instance
    /// cap stops it (8^32 calls).
    #[test]
    fn recheck_a_self_listing_shell_ends() {
        let text = format!("{HEAD}#1=SHAPE_REPRESENTATION('',(#2),$);\n#2=CLOSED_SHELL('',(#2,#2,#2,#2,#2,#2,#2,#2));\nENDSEC;\n");
        assert!(within(text, 20).is_some(), "read_shape did not finish in 20 s on a 3-line file");
    }

    /// The same through MAPPED_ITEM: a representation that maps itself twice.
    #[test]
    fn recheck_a_self_mapping_representation_ends() {
        let text = format!(
            "{HEAD}{CTX}#40=SHAPE_REPRESENTATION('p',(#41,#42,#31),#21);\n#43=REPRESENTATION_MAP(#31,#40);\n#41=MAPPED_ITEM('',#43,#31);\n#42=MAPPED_ITEM('',#43,#31);\nENDSEC;\n"
        );
        assert!(within(text, 20).is_some(), "read_shape did not finish in 20 s");
    }


    /// A chain of 30 distinct shells, each listing the next one eight times,
    /// ending in an empty shell: no level passes the item depth limit (32)
    /// and no face is drawn, so neither the point budget nor the instance
    /// cap stops the 8^30 walk.
    #[test]
    fn recheck_a_fan_out_chain_of_shells_ends() {
        let mut t = String::from(HEAD);
        t.push_str("#1=SHAPE_REPRESENTATION('',(#100),$);\n");
        for k in 100..130 {
            let n = k + 1;
            t.push_str(&format!("#{k}=CLOSED_SHELL('',(#{n},#{n},#{n},#{n},#{n},#{n},#{n},#{n}));\n"));
        }
        t.push_str("#130=CLOSED_SHELL('',());\nENDSEC;\n");
        assert!(within(t, 20).is_some(), "read_shape did not finish in 20 s on a 33-line file");
    }

    /// The same through MAPPED_ITEM: 30 representations, each mapping the
    /// next twice (2^30 walks), no faces.
    #[test]
    fn recheck_a_fan_out_chain_of_mapped_items_ends() {
        let mut t = format!("{HEAD}{CTX}");
        // 15 levels (each MAPPED_ITEM level costs 2 of the 32 item depth), 8 items each: 8^15 walks.
        for k in 0..15 {
            let (r, n) = (1000 + 20 * k, 1000 + 20 * (k + 1));
            let items: Vec<String> = (1..=8).map(|j| format!("#{}", r + j)).collect();
            t.push_str(&format!("#{r}=SHAPE_REPRESENTATION('p',({},#31),#21);\n#{m}=REPRESENTATION_MAP(#31,#{n});\n", items.join(","), m = r + 10));
            for j in 1..=8 {
                t.push_str(&format!("#{}=MAPPED_ITEM('',#{},#31);\n", r + j, r + 10));
            }
        }
        t.push_str("#1300=SHAPE_REPRESENTATION('p',(#31),#21);\nENDSEC;\n");
        assert!(within(t, 20).is_some(), "read_shape did not finish in 20 s");
    }

    /// Fix round 2: the fan-out chain is refused by the item budget, with a
    /// clear error, and a budget one below a real model's need refuses it.
    #[test]
    fn fix2_the_item_budget_refuses_fan_out_and_counts_every_visit() {
        let mut t = String::from(HEAD);
        t.push_str("#1=SHAPE_REPRESENTATION('',(#100),$);\n");
        for k in 100..130 {
            let n = k + 1;
            t.push_str(&format!("#{k}=CLOSED_SHELL('',(#{n},#{n},#{n},#{n},#{n},#{n},#{n},#{n}));\n"));
        }
        t.push_str("#130=CLOSED_SHELL('',());\nENDSEC;\n");
        // On a thread with a deadline, so a missing budget fails, not hangs.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_shape_guarded(&t).map(|_| ()).map_err(|e| e.to_string()));
        });
        let e = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the fan-out read did not end within 20 s").unwrap_err();
        assert!(e.contains("more than 5000000 representation items"), "{e}");
        // A plain square: SR → brep → shell → face = 3 item visits.
        let sq = format!("{HEAD}{SQUARE}{CTX}#40=SHAPE_REPRESENTATION('',(#14,#31),#21);\nENDSEC;\n");
        let (_, (points, items)) = read_shape_counted(&sq, MAX_POINTS, MAX_ITEMS).unwrap();
        assert_eq!(items, 4, "brep, shell, face and the placement");
        assert!(points >= 4);
        assert!(read_shape_counted(&sq, MAX_POINTS, items).is_ok());
        let e = read_shape_counted(&sq, MAX_POINTS, items - 1).unwrap_err().to_string();
        assert!(e.contains(&format!("more than {} representation items", items - 1)), "{e}");
    }

    /// Measures (points, item visits, ms) of real models; not a check.
    /// `KONNECT_STEP_MEASURE=<dir> cargo test -p konnect-core --lib fix2_measure -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn fix2_measure_real_models() {
        let Ok(dir) = std::env::var("KONNECT_STEP_MEASURE") else { return };
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).collect();
        files.sort();
        for p in files {
            let Ok(b) = std::fs::read(&p) else { continue };
            let text = String::from_utf8_lossy(&b);
            let t0 = std::time::Instant::now();
            let r = read_shape_counted(&text, usize::MAX, usize::MAX);
            let ms = t0.elapsed().as_millis();
            match r {
                Ok((s, (points, items))) => {
                    let same = crate::model3d::fit::same_under_points(&s, crate::model3d::fit::SYMMETRY_TOL_MM);
                    println!("MEASURE\t{}\t{}\t{}\t{}\t{}\t{}\t{}", b.len(), s.faces.len(), points, items, same, ms, p.file_name().unwrap().to_string_lossy());
                }
                Err(e) => println!("MEASURE\t{}\terror {e}\t{}", b.len(), p.display()),
            }
        }
    }

    /// Fix round 2 (re-check RL3, mutations R4, R8): `DATA;` inside a header
    /// string is not the data section; an empty complex entity is refused.
    #[test]
    fn fix2_data_in_a_header_string_and_an_empty_complex_entity() {
        let t = "ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('x DATA; #9=FOO(1);'),'2;1');\nENDSEC;\nDATA;\n#1=CARTESIAN_POINT('',(1.,2.,3.));\nENDSEC;\n";
        let f = parse(t).unwrap();
        assert_eq!(f.entities.len(), 1);
        assert!(f.entities.contains_key(&1) && !f.entities.contains_key(&9));
        assert!(parse(&format!("{HEAD}#5=();\nENDSEC;\n")).is_err(), "an empty complex entity is refused");
    }

    /// M1 with two instances of one part (SRR(SR, ABSR) + two placements).
    #[test]
    fn recheck_srr_part_placed_twice() {
        let text = format!(
            "{HEAD}{SQUARE}{CTX}#39=SHAPE_REPRESENTATION('part',(#31),#21);\n#40=ADVANCED_BREP_SHAPE_REPRESENTATION('part',(#14,#31),#21);\n#42=SHAPE_REPRESENTATION_RELATIONSHIP('','',#39,#40);\n\
#51=CARTESIAN_POINT('',(10.,0.,0.));\n#52=AXIS2_PLACEMENT_3D('',#51,$,$);\n#55=CARTESIAN_POINT('',(20.,0.,0.));\n#56=AXIS2_PLACEMENT_3D('',#55,$,$);\n#50=SHAPE_REPRESENTATION('asm',(#31,#52,#56),#21);\n\
#53=ITEM_DEFINED_TRANSFORMATION('','',#31,#52);\n#54=( REPRESENTATION_RELATIONSHIP('','',#39,#50) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#53) SHAPE_REPRESENTATION_RELATIONSHIP() );\n\
#57=ITEM_DEFINED_TRANSFORMATION('','',#31,#56);\n#58=( REPRESENTATION_RELATIONSHIP('','',#39,#50) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#57) SHAPE_REPRESENTATION_RELATIONSHIP() );\nENDSEC;\n"
        );
        let s = read_shape(&text).unwrap();
        let (lo, hi) = s.bbox().unwrap();
        assert_eq!(s.faces.len(), 2, "two instances");
        assert!((lo[0] - 10.0).abs() < 1e-9 && (hi[0] - 21.0).abs() < 1e-9, "{lo:?} {hi:?}");
    }

    /// A STEP whose DATA section has parameters and a header comment with a quote.
    #[test]
    fn recheck_data_with_params_and_quote_in_comment() {
        let t = "ISO-10303-21;\nHEADER;\n/* it's */\nFILE_NAME('a''DATA;b');\nENDSEC;\nDATA('x',('S'));\n#1=CARTESIAN_POINT('',(1.,2.,3.));\nENDSEC;\n";
        assert_eq!(parse(t).unwrap().entities.len(), 1);
    }
}
