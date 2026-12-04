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
}

impl<'a> Lexer<'a> {
    fn skip_ws(&mut self) {
        loop {
            while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
            if self.s[self.i..].starts_with(b"/*") {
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
            other => bail!("unexpected {:?} at byte {}", other.map(|b| b as char), self.i),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Parse the DATA section of a STEP file.
pub fn parse(text: &str) -> Result<StepFile> {
    let bytes = text.as_bytes();
    if !text.trim_start().starts_with("ISO-10303-21") {
        bail!("not a STEP file (no ISO-10303-21 header)");
    }
    let data = find(bytes, b"DATA;").context("STEP file has no DATA section")?;
    let mut lx = Lexer { s: bytes, i: data + 5 };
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
}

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
        let mut idx = Vec::with_capacity(polys.len());
        for poly in polys {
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
                for p in &e.parts[0].1[1..] {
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
                for p in &e.parts[0].1[1..] {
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

/// Read a STEP model's shape: every root representation and, through the
/// assembly relationships, every instance of its components, in mm.
pub fn read_shape(text: &str) -> Result<Shape> {
    let f = parse(text)?;
    let mut reps: Vec<u64> = f
        .entities
        .iter()
        .filter(|(_, e)| e.parts.iter().any(|(n, _)| is_shape_rep(n)))
        .map(|(id, _)| *id)
        .collect();
    reps.sort_unstable();
    // Relationships: child (rep_1) → parent (rep_2), with the transform.
    let mut rd = Reader { f: &f, edge_cache: HashMap::new(), warnings: HashSet::new() };
    let mut children: HashMap<u64, Vec<(u64, Xform)>> = HashMap::new();
    let mut is_child: HashSet<u64> = HashSet::new();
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
        let mut x = Xform::IDENTITY;
        if let Some(t) = e.part("REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION") {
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
        }
        children.entry(p).or_default().push((c, x));
        is_child.insert(c);
    }
    let roots: Vec<u64> = reps.iter().copied().filter(|r| !is_child.contains(r)).collect();
    let roots = if roots.is_empty() { reps.clone() } else { roots };
    let mut shape = Shape::default();
    let mut stack: Vec<(u64, Xform, usize, Vec<u64>)> = roots.into_iter().rev().map(|r| (r, Xform::IDENTITY, 0, vec![])).collect();
    let mut visits = 0usize;
    while let Some((rep, x, depth, path)) = stack.pop() {
        visits += 1;
        if visits > 100_000 {
            bail!("STEP assembly expands to more than 100000 instances");
        }
        rd.representation(rep, &x, &mut shape, depth)?;
        if let Some(kids) = children.get(&rep) {
            for (c, cx) in kids.iter().rev() {
                if path.contains(c) || *c == rep {
                    continue;
                }
                let mut p2 = path.clone();
                p2.push(rep);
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
    Ok(shape)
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
