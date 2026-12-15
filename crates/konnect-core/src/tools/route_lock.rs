//! Pass 37: the route lock file, so a rebuild gives the copper that was
//! reviewed (`reviews/pass37-design.md`; user decision 2026-12-04:
//! "Accepted routes are locked and replayed").
//!
//! **Why:** Freerouting is deterministic per job text, but KiCad gives new
//! items new KIIDs and its exporter lists the other nets' copper in KIID
//! order, so a grouped job after a live import is another job on every run
//! (Pass 35 report §5). From one placement the eth board routed every net
//! one evening and left two open the next morning. A rebuild never gave the
//! copper that was reviewed.
//!
//! **What:** `save_route_lock` records the accepted copper (every track,
//! arc and via of the lock's scope, per net, with its geometry, width,
//! layers, net and locked flag) together with a canonical *pre-route
//! fingerprint*: everything that shapes routing, in parts (footprints,
//! outline, keep-outs, zone outlines, copper graphics, layers, stack-up,
//! rules, nets, the locked copper outside the lock, and caller-declared
//! inputs). `replay_route_lock` writes the record back in one gated step
//! when the fingerprint is the same, and verifies the copper item for item.
//! When it is not, it changes nothing: it names the changed parts and
//! items, the nets they touch (by a stated rule), and the options with
//! their costs. The caller decides; `mode` applies a choice.
//!
//! **Canonical:** the fingerprint never depends on KIIDs, item order, the
//! file's formatting, number spelling (`0.10` = `0.1`, to 1 nm), angles
//! (modulo 360°), zone fills, silkscreen or fabrication graphics, footprint
//! fields, 3D models, or net codes (a reload renumbers them).
//!
//! **Scope (decision, see FORK_CHANGES Pass 37):** `all` (default): every
//! track, arc and via is in the lock, and the fingerprint holds no copper.
//! `unlocked`: only unlocked copper is in the lock, and the locked copper is
//! a fingerprint part. `all` is the default because the locked flag is not a
//! hand-route marker (`lock_routing` locks autorouted copper before every
//! whole-board export: 674 of the eth board's 934 items were locked), and
//! because only a lock that holds the hand routes lets a rebuild skip the 80
//! one-by-one hand routes. The hand-route tables live in `build.py`, not on
//! the board, so a change to them is invisible to the board fingerprint: the
//! caller declares them as `inputs` (a digest per table, with the nets it
//! routes), and a changed digest is a changed part like any other.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::{get_path, ToolContext, ToolDef};
use anyhow::Context;
use konnect_sexp::SexpNode;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) const FORMAT: &str = "konnect-route-lock/1";
/// Hex digits kept of an item's SHA-256 (96 bits: ample for a few thousand
/// items, and a third of the size).
const ITEM_SHA_LEN: usize = 24;
/// Margin added to the largest clearance for the touched-net distance (1 µm
/// rounding of KiCad's coordinates plus a little slack).
const TOUCH_MARGIN_MM: f64 = 0.01;

// ─── Numbers and canonical text ──────────────────────────────────────────────

fn sha_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn short_sha(text: &str) -> String {
    sha_hex(text)[..ITEM_SHA_LEN].to_string()
}

/// Millimetres to integer nanometres (KiCad's internal unit).
pub(crate) fn nm(v: f64) -> i64 {
    (v * 1e6).round() as i64
}

/// Integer nanometres as millimetres, exactly, without trailing zeros.
pub(crate) fn fmt_nm(n: i64) -> String {
    let sign = if n < 0 { "-" } else { "" };
    let a = n.unsigned_abs();
    let (i, f) = (a / 1_000_000, a % 1_000_000);
    if f == 0 {
        format!("{sign}{i}")
    } else {
        format!("{sign}{i}.{}", format!("{f:06}").trim_end_matches('0'))
    }
}

fn fmt_mm(v: f64) -> String {
    fmt_nm(nm(v))
}

fn r6(v: f64) -> f64 {
    nm(v) as f64 / 1e6
}

/// A numeric atom in canonical form (to 1 nm), or `None` for any other atom.
fn canon_number(tok: &str) -> Option<String> {
    let b = tok.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_digit() || matches!(b[0], b'-' | b'+' | b'.')) {
        return None;
    }
    if !tok.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E')) {
        return None;
    }
    let v: f64 = tok.parse().ok()?;
    Some(fmt_nm(nm(v)))
}

/// An angle in degrees, modulo 360°, to 1e-6°.
fn canon_angle(tok: &str) -> Option<String> {
    let v: f64 = tok.parse().ok()?;
    let mut n = nm(v.rem_euclid(360.0));
    if n >= 360_000_000 {
        n -= 360_000_000;
    }
    Some(fmt_nm(n))
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Children dropped at any depth: KIIDs, and the per-pad names that do not
/// shape copper.
const DROP_ALWAYS: &[&str] = &["uuid", "tstamp"];

/// The canonical text of a node: no `(uuid …)`/`(tstamp …)`, numbers to 1
/// nm, `(at x y a)` and `(angle a)` modulo 360° (`(at x y)` is angle 0),
/// legacy `(net <code> "name")` as `(net "name")`, `drop` heads left out
/// at any depth.
pub(crate) fn canon(node: &SexpNode, drop: &[&str]) -> String {
    let mut out = String::new();
    write_canon(node, drop, &mut out);
    out
}

fn write_canon(node: &SexpNode, drop: &[&str], out: &mut String) {
    match node {
        SexpNode::Atom(s) => out.push_str(&canon_number(s).unwrap_or_else(|| s.clone())),
        SexpNode::Str(s) => out.push_str(&quote(s)),
        SexpNode::List(items) => {
            let head = node.head().unwrap_or("");
            out.push('(');
            // Legacy net code: `(net 3 "GND")` → `(net "GND")`.
            let skip_code = head == "net" && items.len() == 3 && items[1].as_str().is_some_and(|s| s.parse::<i64>().is_ok());
            let mut first = true;
            for (i, c) in items.iter().enumerate() {
                if skip_code && i == 1 {
                    continue;
                }
                if c.head().is_some_and(|h| DROP_ALWAYS.contains(&h) || drop.contains(&h)) {
                    continue;
                }
                if !first {
                    out.push(' ');
                }
                first = false;
                let angle = (head == "at" && i == 3) || (head == "angle" && i == 1);
                if let (true, SexpNode::Atom(s)) = (angle, c) {
                    if let Some(a) = canon_angle(s) {
                        out.push_str(&a);
                        continue;
                    }
                }
                write_canon(c, drop, out);
            }
            if head == "at" && items.len() == 3 {
                out.push_str(" 0");
            }
            out.push(')');
        }
    }
}

/// Canonical JSON: keys sorted, numbers to 1e-6.
fn canon_json(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys.iter().map(|k| format!("{}:{}", quote(k), canon_json(&m[*k]))).collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canon_json).collect::<Vec<_>>().join(",")),
        Value::Number(n) => n.as_f64().map(fmt_mm).unwrap_or_else(|| n.to_string()),
        other => other.to_string(),
    }
}

// ─── Copper items ────────────────────────────────────────────────────────────

/// One track, arc or via, as the lock records it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CopperItem {
    pub kind: String,
    pub net: String,
    /// Track or arc layer.
    pub layer: Option<String>,
    /// Via layers (start and end of its span).
    pub layers: Vec<String>,
    /// Via type keyword (`blind`, `buried`, `micro`), `None` for through.
    pub via_type: Option<String>,
    pub start: Option<(i64, i64)>,
    pub mid: Option<(i64, i64)>,
    pub end: Option<(i64, i64)>,
    pub at: Option<(i64, i64)>,
    pub width: Option<i64>,
    pub size: Option<i64>,
    pub drill: Option<i64>,
    pub locked: bool,
    /// Any other child, canonical text (e.g. `(remove_unused_layers yes)`).
    pub extra: Vec<String>,
    /// The item's KIID on the board it was read from (never in the lock).
    pub uuid: Option<String>,
}

impl CopperItem {
    /// The digest that names the item: everything above but the KIID.
    pub(crate) fn sha(&self) -> String {
        let p = |o: Option<(i64, i64)>| o.map(|(x, y)| format!("{x},{y}")).unwrap_or_default();
        let n = |o: Option<i64>| o.map(|v| v.to_string()).unwrap_or_default();
        let text = format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.kind,
            self.net,
            self.layer.as_deref().unwrap_or(""),
            self.layers.join(","),
            self.via_type.as_deref().unwrap_or(""),
            p(self.start),
            p(self.mid),
            p(self.end),
            p(self.at),
            n(self.width),
            n(self.size),
            n(self.drill),
            self.locked,
            self.extra.join(";")
        );
        short_sha(&text)
    }

    fn json(&self) -> Value {
        let pt = |o: Option<(i64, i64)>| o.map(|(x, y)| json!([r6(x as f64 / 1e6), r6(y as f64 / 1e6)]));
        let mm = |o: Option<i64>| o.map(|v| json!(r6(v as f64 / 1e6)));
        let mut m = serde_json::Map::new();
        m.insert("kind".into(), json!(self.kind));
        if let Some(l) = &self.layer {
            m.insert("layer".into(), json!(l));
        }
        if !self.layers.is_empty() {
            m.insert("layers".into(), json!(self.layers));
        }
        if let Some(t) = &self.via_type {
            m.insert("via_type".into(), json!(t));
        }
        for (k, v) in [("start", pt(self.start)), ("mid", pt(self.mid)), ("end", pt(self.end)), ("at", pt(self.at))] {
            if let Some(v) = v {
                m.insert(k.into(), v);
            }
        }
        for (k, v) in [("width", mm(self.width)), ("size", mm(self.size)), ("drill", mm(self.drill))] {
            if let Some(v) = v {
                m.insert(k.into(), v);
            }
        }
        m.insert("locked".into(), json!(self.locked));
        if !self.extra.is_empty() {
            m.insert("extra".into(), json!(self.extra));
        }
        m.insert("sha".into(), json!(self.sha()));
        Value::Object(m)
    }

    fn from_json(net: &str, v: &Value) -> anyhow::Result<Self> {
        // Coordinates and sizes stay within 10 m (a hostile 1e300 would read
        // as i64::MAX nm).
        for k in ["start", "mid", "end", "at"] {
            for x in v[k].as_array().into_iter().flatten() {
                if !x.as_f64().is_some_and(|x| x.abs() < MAX_MM) {
                    anyhow::bail!("the lock's item of {net} has {k} {x} outside ±{MAX_MM} mm");
                }
            }
        }
        for k in ["width", "size", "drill"] {
            if !v[k].is_null() && !v[k].as_f64().is_some_and(|x| (0.0..MAX_MM).contains(&x)) {
                anyhow::bail!("the lock's item of {net} has {k} {} outside 0..{MAX_MM} mm", v[k]);
            }
        }
        let pt = |k: &str| -> Option<(i64, i64)> { v[k].as_array().filter(|a| a.len() == 2).and_then(|a| Some((nm(a[0].as_f64()?), nm(a[1].as_f64()?)))) };
        let mm = |k: &str| v[k].as_f64().map(nm);
        let item = CopperItem {
            kind: v["kind"].as_str().context("an item without kind")?.to_string(),
            net: net.to_string(),
            layer: v["layer"].as_str().map(str::to_string),
            layers: v["layers"].as_array().map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            via_type: v["via_type"].as_str().map(str::to_string),
            start: pt("start"),
            mid: pt("mid"),
            end: pt("end"),
            at: pt("at"),
            width: mm("width"),
            size: mm("size"),
            drill: mm("drill"),
            locked: v["locked"].as_bool().unwrap_or(false),
            extra: v["extra"].as_array().map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            uuid: None,
        };
        match item.kind.as_str() {
            "segment" if item.layer.is_some() && item.start.is_some() && item.end.is_some() && item.width.is_some() => {}
            "arc" if item.layer.is_some() && item.start.is_some() && item.mid.is_some() && item.end.is_some() && item.width.is_some() => {}
            "via" if item.at.is_some() && item.size.is_some() && item.drill.is_some() && item.layers.len() == 2 => {}
            other => anyhow::bail!("an incomplete {other} item of net {net}"),
        }
        Ok(item)
    }

    /// The item as KiCad 10 board text (a fresh KIID), for the saved file.
    pub(crate) fn board_text(&self) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let p = |o: Option<(i64, i64)>| o.map(|(x, y)| format!("{} {}", fmt_nm(x), fmt_nm(y))).unwrap_or_default();
        let locked = if self.locked { "\t\t(locked yes)\n" } else { "" };
        let extra: String = self.extra.iter().map(|e| format!("\t\t{e}\n")).collect();
        let net = quote(&self.net);
        match self.kind.as_str() {
            "via" => {
                let kw = self.via_type.as_deref().map(|t| format!(" {t}")).unwrap_or_default();
                let layers = self.layers.iter().map(|l| quote(l)).collect::<Vec<_>>().join(" ");
                format!(
                    "\t(via{kw}\n\t\t(at {})\n\t\t(size {})\n\t\t(drill {})\n\t\t(layers {layers})\n{locked}{extra}\t\t(net {net})\n\t\t(uuid \"{id}\")\n\t)\n",
                    p(self.at),
                    fmt_nm(self.size.unwrap_or(0)),
                    fmt_nm(self.drill.unwrap_or(0))
                )
            }
            "arc" => format!(
                "\t(arc\n\t\t(start {})\n\t\t(mid {})\n\t\t(end {})\n\t\t(width {})\n{locked}\t\t(layer {})\n{extra}\t\t(net {net})\n\t\t(uuid \"{id}\")\n\t)\n",
                p(self.start),
                p(self.mid),
                p(self.end),
                fmt_nm(self.width.unwrap_or(0)),
                quote(self.layer.as_deref().unwrap_or(""))
            ),
            _ => format!(
                "\t(segment\n\t\t(start {})\n\t\t(end {})\n\t\t(width {})\n{locked}\t\t(layer {})\n{extra}\t\t(net {net})\n\t\t(uuid \"{id}\")\n\t)\n",
                p(self.start),
                p(self.end),
                fmt_nm(self.width.unwrap_or(0)),
                quote(self.layer.as_deref().unwrap_or(""))
            ),
        }
    }

    /// Centre-line points (a via: its centre) and half width, for distances.
    fn shape(&self) -> Shape {
        let f = |o: Option<(i64, i64)>| o.map(|(x, y)| (x as f64 / 1e6, y as f64 / 1e6));
        match self.kind.as_str() {
            "via" => Shape { layers: vec!["*".into()], pts: f(self.at).into_iter().collect(), closed: false, filled: false, hw: self.size.unwrap_or(0) as f64 / 2e6, net: Some(self.net.clone()) },
            _ => Shape {
                layers: self.layer.iter().cloned().collect(),
                pts: [f(self.start), f(self.mid), f(self.end)].into_iter().flatten().collect(),
                closed: false,
                filled: false,
                hw: self.width.unwrap_or(0) as f64 / 2e6,
                net: Some(self.net.clone()),
            },
        }
    }
}

fn xy(node: Option<&SexpNode>) -> Option<(i64, i64)> {
    let n = node?;
    Some((nm(n.get_f64(1)?), nm(n.get_f64(2)?)))
}

/// Net code → name, for legacy boards that name nets by code.
fn net_names(tree: &SexpNode) -> BTreeMap<String, String> {
    tree.find_all("net").into_iter().filter_map(|n| Some((n.get(1)?.as_str()?.to_string(), n.get(2)?.as_str()?.to_string()))).collect()
}

fn item_net(node: &SexpNode, codes: &BTreeMap<String, String>) -> String {
    let Some(n) = node.find("net") else { return String::new() };
    match (n.get(1), n.get(2)) {
        (Some(_), Some(name)) => name.as_str().unwrap_or("").to_string(),
        (Some(SexpNode::Atom(code)), None) => codes.get(code).cloned().unwrap_or_default(),
        (Some(name), None) => name.as_str().unwrap_or("").to_string(),
        _ => String::new(),
    }
}

/// Every top-level track, arc and via of a board.
pub(crate) fn copper_items(tree: &SexpNode) -> Vec<CopperItem> {
    let codes = net_names(tree);
    let mut out = Vec::new();
    for node in tree.children().unwrap_or(&[]) {
        let Some(kind) = node.head().filter(|h| matches!(*h, "segment" | "arc" | "via")) else { continue };
        let children = node.children().unwrap_or(&[]);
        let mut item = CopperItem {
            kind: kind.to_string(),
            net: item_net(node, &codes),
            layer: None,
            layers: Vec::new(),
            via_type: None,
            start: None,
            mid: None,
            end: None,
            at: None,
            width: None,
            size: None,
            drill: None,
            locked: false,
            extra: Vec::new(),
            uuid: node.find_str("uuid").or_else(|| node.find_str("tstamp")).map(str::to_string),
        };
        for c in &children[1..] {
            match c {
                SexpNode::Atom(a) if a == "locked" => item.locked = true,
                SexpNode::Atom(a) if matches!(a.as_str(), "blind" | "buried" | "micro") => item.via_type = Some(a.clone()),
                SexpNode::Atom(a) if a == "through" => {}
                SexpNode::List(_) => match c.head().unwrap_or("") {
                    "start" => item.start = xy(Some(c)),
                    "mid" => item.mid = xy(Some(c)),
                    "end" => item.end = xy(Some(c)),
                    "at" => item.at = xy(Some(c)),
                    "width" => item.width = c.get_f64(1).map(nm),
                    "size" => item.size = c.get_f64(1).map(nm),
                    "drill" => item.drill = c.get_f64(1).map(nm),
                    "layer" => item.layer = c.get(1).and_then(SexpNode::as_str).map(str::to_string),
                    "layers" => item.layers = c.children().unwrap_or(&[])[1..].iter().filter_map(|l| l.as_str().map(str::to_string)).collect(),
                    "locked" => item.locked = c.get(1).and_then(SexpNode::as_str) != Some("no"),
                    "net" | "uuid" | "tstamp" => {}
                    _ => item.extra.push(canon(c, &[])),
                },
                _ => {}
            }
        }
        item.extra.sort();
        out.push(item);
    }
    out
}

/// The lock's copper digest: every item as `net<TAB>sha`, sorted.
pub(crate) fn copper_sha<'a>(items: impl Iterator<Item = &'a CopperItem>) -> String {
    let mut lines: Vec<String> = items.map(|i| format!("{}\t{}", i.net, i.sha())).collect();
    lines.sort();
    sha_hex(&lines.join("\n"))
}

// ─── Shapes and distances (the touched-net rule) ────────────────────────────

/// A changed item's geometry, as far as the touched-net rule needs it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Shape {
    /// Copper layers (`*` = every copper layer).
    pub layers: Vec<String>,
    pub pts: Vec<(f64, f64)>,
    pub closed: bool,
    /// The inside counts (a keep-out, a pad), not only the outline.
    pub filled: bool,
    /// Half the stroke or track width.
    pub hw: f64,
    /// A pad's or a copper item's net.
    pub net: Option<String>,
}

impl Shape {
    fn json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("layers".into(), json!(self.layers));
        m.insert("pts".into(), json!(self.pts.iter().map(|p| json!([r6(p.0), r6(p.1)])).collect::<Vec<_>>()));
        if self.closed {
            m.insert("closed".into(), json!(true));
        }
        if self.filled {
            m.insert("filled".into(), json!(true));
        }
        if self.hw > 0.0 {
            m.insert("hw".into(), json!(r6(self.hw)));
        }
        if let Some(n) = &self.net {
            m.insert("net".into(), json!(n));
        }
        Value::Object(m)
    }

    fn from_json(v: &Value) -> Self {
        Shape {
            layers: v["layers"].as_array().map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            pts: v["pts"].as_array().map(|a| a.iter().filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?))).collect()).unwrap_or_default(),
            closed: v["closed"].as_bool().unwrap_or(false),
            filled: v["filled"].as_bool().unwrap_or(false),
            hw: v["hw"].as_f64().unwrap_or(0.0),
            net: v["net"].as_str().map(str::to_string),
        }
    }

    fn segments(&self) -> Vec<((f64, f64), (f64, f64))> {
        match self.pts.len() {
            0 => Vec::new(),
            1 => vec![(self.pts[0], self.pts[0])],
            n => {
                let mut s: Vec<_> = self.pts.windows(2).map(|w| (w[0], w[1])).collect();
                if self.closed && n > 2 {
                    s.push((self.pts[n - 1], self.pts[0]));
                }
                s
            }
        }
    }
}

fn layers_meet(a: &[String], b: &[String]) -> bool {
    let all = |l: &[String]| l.iter().any(|x| x == "*" || x == "*.Cu");
    all(a) || all(b) || a.iter().any(|x| b.contains(x) || (x.starts_with("*.") && b.iter().any(|y| y.ends_with(&x[1..]))))
}

fn pt_seg(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l2 = dx * dx + dy * dy;
    let t = if l2 == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0) };
    ((a.0 + t * dx - p.0).powi(2) + (a.1 + t * dy - p.1).powi(2)).sqrt()
}

fn cross(o: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
}

fn seg_seg(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> f64 {
    let (d1, d2, d3, d4) = (cross(c, d, a), cross(c, d, b), cross(a, b, c), cross(a, b, d));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0)) && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0)) {
        return 0.0;
    }
    pt_seg(a, c, d).min(pt_seg(b, c, d)).min(pt_seg(c, a, b)).min(pt_seg(d, a, b))
}

fn inside(p: (f64, f64), poly: &[(f64, f64)]) -> bool {
    let mut c = false;
    let n = poly.len();
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + n - 1) % n]);
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            c = !c;
        }
    }
    c
}

/// Even-odd point-in-region test against an unordered set of edges (the
/// board outline's graphics need not be chained or ordered).
fn inside_edges(p: (f64, f64), edges: &[((f64, f64), (f64, f64))]) -> bool {
    let mut c = false;
    for &(a, b) in edges {
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            c = !c;
        }
    }
    c
}

/// Every edge end meets another edge end (to 1 µm): the edges close.
fn edges_close(edges: &[((f64, f64), (f64, f64))]) -> bool {
    let key = |p: (f64, f64)| ((p.0 * 1000.0).round() as i64, (p.1 * 1000.0).round() as i64);
    let mut ends: BTreeMap<(i64, i64), usize> = BTreeMap::new();
    for &(a, b) in edges {
        if key(a) == key(b) {
            continue;
        }
        *ends.entry(key(a)).or_default() += 1;
        *ends.entry(key(b)).or_default() += 1;
    }
    !ends.is_empty() && ends.values().all(|n| n % 2 == 0)
}

/// Edge-to-edge distance of two shapes on a common layer (`None`: no
/// common layer); 0 when one lies inside a filled other.
fn shape_distance(a: &Shape, b: &Shape) -> Option<f64> {
    if !layers_meet(&a.layers, &b.layers) || a.pts.is_empty() || b.pts.is_empty() {
        return None;
    }
    if (a.filled && a.closed && b.pts.iter().any(|p| inside(*p, &a.pts))) || (b.filled && b.closed && a.pts.iter().any(|p| inside(*p, &b.pts))) {
        return Some(0.0);
    }
    let mut best = f64::INFINITY;
    for (p, q) in a.segments() {
        for (r, s) in b.segments() {
            best = best.min(seg_seg(p, q, r, s));
        }
    }
    Some((best - a.hw - b.hw).max(0.0))
}

// ─── The fingerprint ─────────────────────────────────────────────────────────

/// One fingerprint item: a key that names it, its digest, the nets it
/// concerns (`*`: every net), a one-line summary and its geometry.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FpItem {
    pub key: String,
    pub sha: String,
    pub nets: Vec<String>,
    pub summary: String,
    pub shapes: Vec<Shape>,
}

impl FpItem {
    fn json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("key".into(), json!(self.key));
        m.insert("sha".into(), json!(self.sha));
        if !self.nets.is_empty() {
            m.insert("nets".into(), json!(self.nets));
        }
        m.insert("summary".into(), json!(self.summary));
        if !self.shapes.is_empty() {
            m.insert("shapes".into(), json!(self.shapes.iter().map(Shape::json).collect::<Vec<_>>()));
        }
        Value::Object(m)
    }

    fn from_json(v: &Value) -> Self {
        FpItem {
            key: v["key"].as_str().unwrap_or("").to_string(),
            sha: v["sha"].as_str().unwrap_or("").to_string(),
            nets: v["nets"].as_array().map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            summary: v["summary"].as_str().unwrap_or("").to_string(),
            shapes: v["shapes"].as_array().map(|a| a.iter().map(Shape::from_json).collect()).unwrap_or_default(),
        }
    }
}

/// The parts, in this order. `locked_copper` exists for scope `unlocked`.
pub(crate) const PARTS: &[&str] = &["footprints", "outline", "keepouts", "zones", "copper_graphics", "layers", "stackup", "rules", "nets", "locked_copper", "inputs"];

/// What a part's change means, for the report.
fn part_meaning(part: &str) -> &'static str {
    match part {
        "footprints" => "a footprint's reference, library footprint, position, rotation, side, pads (shape, size, drill, layers, net), copper graphics or keep-outs",
        "outline" => "the board outline (Edge.Cuts graphics)",
        "keepouts" => "a keep-out area",
        "zones" => "a copper zone's outline or settings (not its fill)",
        "copper_graphics" => "a graphic or text on a copper layer",
        "layers" => "the board's layer list",
        "stackup" => "the physical stack-up or board thickness",
        "rules" => "design rules: .kicad_dru rules, net classes and their assignment, Board Setup constraints",
        "nets" => "a net's name or its pads (pad-to-net assignment)",
        "locked_copper" => "locked copper outside the lock (scope 'unlocked': hand routes laid before routing)",
        "inputs" => "a caller-declared input (e.g. the build's hand-route tables)",
        _ => "",
    }
}

/// A caller-declared input: something that shapes the copper but is not
/// on the board (the build's hand-route tables).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Input {
    pub name: String,
    pub digest: String,
    pub nets: Vec<String>,
}

fn parse_inputs(v: &Value) -> Result<Vec<Input>, String> {
    let Some(a) = v.as_array() else { return if v.is_null() { Ok(Vec::new()) } else { Err("'inputs' must be an array".into()) } };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for i in a {
        let name = i["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or("every input needs a non-empty 'name'")?;
        let digest = i["digest"].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or("every input needs a non-empty 'digest'")?;
        if !seen.insert(name.to_string()) {
            return Err(format!("input '{name}' is named twice"));
        }
        let mut nets: Vec<String> = i["nets"].as_array().map(|n| n.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
        nets.sort();
        nets.dedup();
        out.push(Input { name: name.to_string(), digest: digest.to_string(), nets });
    }
    Ok(out)
}

/// The pre-route fingerprint: per part, its items sorted by key.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Fingerprint {
    pub parts: BTreeMap<String, Vec<FpItem>>,
}

impl Fingerprint {
    pub(crate) fn part_sha(items: &[FpItem]) -> String {
        sha_hex(&items.iter().map(|i| format!("{}\t{}", i.key, i.sha)).collect::<Vec<_>>().join("\n"))
    }

    pub(crate) fn sha(&self) -> String {
        sha_hex(&PARTS.iter().map(|p| format!("{p}\t{}", Self::part_sha(self.parts.get(*p).map(Vec::as_slice).unwrap_or(&[])))).collect::<Vec<_>>().join("\n"))
    }

    fn summary_json(&self) -> Value {
        let mut parts = serde_json::Map::new();
        for p in PARTS {
            let items = self.parts.get(*p).map(Vec::as_slice).unwrap_or(&[]);
            parts.insert((*p).into(), json!({"sha256": Self::part_sha(items), "items": items.len()}));
        }
        json!({"sha256": self.sha(), "parts": parts})
    }
}

fn reference(fp: &SexpNode) -> String {
    fp.find_all("property")
        .into_iter()
        .find(|p| p.get(1).and_then(SexpNode::as_str) == Some("Reference"))
        .and_then(|p| p.get(2))
        .and_then(SexpNode::as_str)
        .or_else(|| fp.find_all("fp_text").into_iter().find(|t| t.get(1).and_then(SexpNode::as_str) == Some("reference")).and_then(|t| t.get(2)).and_then(SexpNode::as_str))
        .unwrap_or("")
        .to_string()
}

fn layer_of(node: &SexpNode) -> Vec<String> {
    if let Some(l) = node.find("layers") {
        return l.children().unwrap_or(&[])[1..].iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
    }
    node.find_str("layer").map(|l| vec![l.to_string()]).unwrap_or_default()
}

fn is_copper_layer(l: &str) -> bool {
    l.ends_with(".Cu")
}

/// The points of a graphic (`gr_*`/`fp_*`) or a zone polygon.
fn graphic_points(node: &SexpNode) -> (Vec<(f64, f64)>, bool) {
    let p = |h: &str| node.find(h).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
    let head = node.head().unwrap_or("");
    if head.ends_with("_circle") {
        if let (Some(c), Some(e)) = (p("center"), p("end")) {
            let r = ((e.0 - c.0).powi(2) + (e.1 - c.1).powi(2)).sqrt();
            return ((0..16).map(|k| (c.0 + r * (k as f64 * std::f64::consts::PI / 8.0).cos(), c.1 + r * (k as f64 * std::f64::consts::PI / 8.0).sin())).collect(), true);
        }
    }
    if head.ends_with("_rect") {
        if let (Some(a), Some(b)) = (p("start"), p("end")) {
            return (vec![a, (b.0, a.1), b, (a.0, b.1)], true);
        }
    }
    let pts = node.find("pts").or_else(|| node.find("polygon").and_then(|pl| pl.find("pts")));
    if let Some(pts) = pts {
        let mut out = Vec::new();
        for c in pts.children().unwrap_or(&[]).iter().skip(1) {
            match c.head() {
                Some("xy") => out.extend(c.get_f64(1).zip(c.get_f64(2))),
                Some("arc") => {
                    for h in ["start", "mid", "end"] {
                        out.extend(c.find(h).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?))));
                    }
                }
                _ => {}
            }
        }
        return (out, head != "gr_curve" && head != "fp_curve");
    }
    if let Some(at) = p("at") {
        return (vec![at], false);
    }
    ([p("start"), p("mid"), p("end")].into_iter().flatten().collect(), false)
}

fn stroke_hw(node: &SexpNode) -> f64 {
    node.find("stroke").and_then(|s| s.find_f64("width")).or_else(|| node.find_f64("width")).unwrap_or(0.0) / 2.0
}

/// Footprint children that shape routing (the rest: fields, silkscreen,
/// fabrication graphics, 3D models, attributes, paths: left out).
const FOOTPRINT_KEEP: &[&str] = &["layer", "at", "pad", "zone", "net_tie_pad_groups", "clearance", "solder_mask_margin", "zone_connect", "thermal_width", "thermal_gap", "private_layers"];
const PAD_DROP: &[&str] = &["pinfunction", "pintype"];
/// `hatch` is the outline's display hatching (Pass 37 fix F9); a hatched
/// fill's own settings sit inside `(fill …)` and stay.
const ZONE_DROP: &[&str] = &["filled_polygon", "fill_segments", "filled_areas_thickness", "locked", "hatch"];

/// Board Setup keys that shape mask and paste only, never copper (Pass 37
/// fix F9): a change is reported, and touches no net.
const MASK_ONLY_SETUP: &[&str] = &["pad_to_mask_clearance", "solder_mask_min_width", "pad_to_paste_clearance", "pad_to_paste_clearance_ratio", "allow_soldermask_bridges_in_footprints", "tenting", "covering", "plugging", "capping", "filling"];

/// A zone's canonical text without its fill (and the `yes` that says it is filled).
fn zone_canon(z: &SexpNode) -> String {
    let stripped = strip_fill_flag(z);
    canon(&stripped, ZONE_DROP)
}

fn strip_fill_flag(z: &SexpNode) -> SexpNode {
    let SexpNode::List(items) = z else { return z.clone() };
    SexpNode::List(
        items
            .iter()
            .map(|c| match c {
                SexpNode::List(inner) if c.head() == Some("fill") => SexpNode::List(inner.iter().enumerate().filter(|(i, x)| !(*i == 1 && x.as_str() == Some("yes"))).map(|(_, x)| x.clone()).collect()),
                _ => c.clone(),
            })
            .collect(),
    )
}

fn is_teardrop(z: &SexpNode) -> bool {
    z.find("attr").is_some_and(|a| a.find("teardrop").is_some())
}

fn is_keepout(z: &SexpNode) -> bool {
    z.find("keepout").is_some()
}

fn dedupe_keys(items: &mut [FpItem]) {
    items.sort_by(|a, b| a.key.cmp(&b.key).then(a.sha.cmp(&b.sha)));
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for i in items.iter_mut() {
        let n = seen.entry(i.key.clone()).or_insert(0);
        *n += 1;
        if *n > 1 {
            i.key = format!("{}#{}", i.key, n);
        }
    }
}

/// The largest clearance any rule of the board can ask for between copper
/// and another item, with where it came from: the touched-net distance.
pub(crate) fn clearance_max(board: &Path) -> (f64, Vec<String>) {
    let mut best = (0.0f64, Vec::<String>::new());
    let mut take = |v: f64, from: String| {
        if v > best.0 + 1e-9 {
            best = (v, vec![from]);
        } else if (v - best.0).abs() <= 1e-9 {
            best.1.push(from);
        }
    };
    if let Some(pro) = std::fs::read_to_string(board.with_extension("kicad_pro")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        for c in pro["net_settings"]["classes"].as_array().into_iter().flatten() {
            if let Some(v) = c["clearance"].as_f64() {
                take(v, format!("net class {} clearance", c["name"].as_str().unwrap_or("?")));
            }
        }
        for key in ["min_clearance", "min_copper_edge_clearance", "min_hole_clearance"] {
            if let Some(v) = pro["board"]["design_settings"]["rules"][key].as_f64() {
                take(v, format!("Board Setup {key}"));
            }
        }
    }
    if let Ok(dru) = std::fs::read_to_string(board.with_extension("kicad_dru")) {
        if let Ok(tree) = konnect_sexp::parse_sexp(&format!("(dru\n{}\n)", strip_comments(&dru))) {
            for rule in tree.find_all("rule") {
                let name = rule.get(1).and_then(SexpNode::as_str).unwrap_or("?");
                for c in rule.find_all("constraint") {
                    let kind = c.get(1).and_then(SexpNode::as_str).unwrap_or("");
                    if !matches!(kind, "clearance" | "hole_clearance" | "edge_clearance" | "physical_clearance" | "physical_hole_clearance") {
                        continue;
                    }
                    for bound in c.children().unwrap_or(&[]).iter().skip(2) {
                        if matches!(bound.head(), Some("min" | "opt")) {
                            if let Some(v) = bound.get(1).and_then(SexpNode::as_str).and_then(dru_length_mm) {
                                take(v, format!(".kicad_dru rule '{name}' {kind}"));
                            }
                        }
                    }
                }
            }
        }
    }
    best
}

fn dru_length_mm(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix("mm") {
        return v.parse().ok();
    }
    if let Some(v) = s.strip_suffix("mil") {
        return v.parse::<f64>().ok().map(|m| m * 0.0254);
    }
    if let Some(v) = s.strip_suffix("in") {
        return v.parse::<f64>().ok().map(|m| m * 25.4);
    }
    s.parse().ok()
}

/// `.kicad_dru` text without `#` comment lines.
fn strip_comments(text: &str) -> String {
    text.lines().filter(|l| !l.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n")
}

/// The fingerprint of a board: `tree` is its text parsed, `board` the path
/// whose `.kicad_pro` / `.kicad_dru` give the rules. `scope` decides
/// whether locked copper is a part (`unlocked`) or in the lock (`all`).
pub(crate) fn fingerprint(tree: &SexpNode, board: &Path, scope: &str, inputs: &[Input]) -> Fingerprint {
    let mut parts: BTreeMap<String, Vec<FpItem>> = BTreeMap::new();
    let all = || vec!["*".to_string()];
    // Footprints, with their pads' outlines (board coordinates).
    let pads = crate::tools::fanout::copper_pads(tree);
    let mut pad_shapes: BTreeMap<String, Vec<Shape>> = BTreeMap::new();
    for p in &pads {
        pad_shapes.entry(p.reference.clone()).or_default().push(Shape {
            layers: if p.smd { vec![p.layer.to_string()] } else { vec!["*".into()] },
            pts: p.corners.to_vec(),
            closed: true,
            filled: true,
            hw: 0.0,
            net: p.net.clone(),
        });
    }
    for list in pad_shapes.values_mut() {
        list.sort_by_cached_key(|s| s.json().to_string());
    }
    let mut footprints = Vec::new();
    let mut by_net: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for fp in tree.find_all("footprint") {
        let r = reference(fp);
        let name = fp.get(1).and_then(SexpNode::as_str).unwrap_or("").to_string();
        let mut kept: Vec<String> = Vec::new();
        let mut nets: BTreeSet<String> = BTreeSet::new();
        let mut npads = 0;
        let mut extra_shapes: Vec<Shape> = Vec::new();
        let fat = fp.find("at");
        let (fx, fy, frot) = (fat.and_then(|a| a.get_f64(1)).unwrap_or(0.0), fat.and_then(|a| a.get_f64(2)).unwrap_or(0.0), fat.and_then(|a| a.get_f64(3)).unwrap_or(0.0));
        for c in fp.children().unwrap_or(&[]).iter().skip(2) {
            let h = c.head().unwrap_or("");
            if h == "pad" {
                npads += 1;
                let net = item_net(c, &BTreeMap::new());
                if !net.is_empty() {
                    nets.insert(net.clone());
                    by_net.entry(net).or_default().push(format!("{r}.{}", c.get(1).and_then(SexpNode::as_str).unwrap_or("")));
                }
                kept.push(canon(c, PAD_DROP));
            } else if h == "zone" {
                kept.push(zone_canon(c));
                // A footprint's zone is stored in board coordinates.
                if is_keepout(c) {
                    let layers = layer_of(c);
                    extra_shapes.extend(c.find_all("polygon").into_iter().map(|p| Shape { layers: layers.clone(), pts: graphic_points(p).0, closed: true, filled: true, hw: 0.0, net: None }));
                }
            } else if FOOTPRINT_KEEP.contains(&h) {
                kept.push(canon(c, &[]));
            } else if h.starts_with("fp_") && layer_of(c).iter().any(|l| is_copper_layer(l) || l == "Edge.Cuts") {
                kept.push(canon(c, &[]));
                // A footprint graphic is stored in footprint coordinates.
                let layers = layer_of(c);
                if layers.iter().any(|l| is_copper_layer(l)) {
                    let (pts, closed) = graphic_points(c);
                    let pts = pts.into_iter().map(|(x, y)| konnect_sexp::geometry::transform_pad(x, y, fx, fy, frot)).collect();
                    let filled = c.find("fill").is_some_and(|f| matches!(f.get(1).and_then(SexpNode::as_str), Some("yes" | "solid")));
                    extra_shapes.push(Shape { layers, pts, closed, filled, hw: stroke_hw(c), net: None });
                }
            }
        }
        kept.sort();
        let at = fp.find("at");
        let summary = format!(
            "{name} at ({}, {}) {}° on {}, {npads} pads",
            at.and_then(|a| a.get_f64(1)).map(fmt_mm).unwrap_or_default(),
            at.and_then(|a| a.get_f64(2)).map(fmt_mm).unwrap_or_default(),
            at.and_then(|a| a.get(3)).and_then(SexpNode::as_str).and_then(canon_angle).unwrap_or_else(|| "0".into()),
            fp.find_str("layer").unwrap_or("?")
        );
        footprints.push(FpItem {
            key: r.clone(),
            sha: sha_hex(&format!("{name}\n{}", kept.join("\n"))),
            nets: nets.into_iter().collect(),
            summary,
            shapes: {
                let mut v = pad_shapes.remove(&r).unwrap_or_default();
                v.extend(extra_shapes);
                v
            },
        });
    }
    dedupe_keys(&mut footprints);
    parts.insert("footprints".into(), footprints);
    // Nets: name → its pads.
    let mut nets = Vec::new();
    for (net, mut list) in by_net {
        list.sort();
        let shown: Vec<String> = list.iter().take(6).cloned().collect();
        nets.push(FpItem {
            key: net.clone(),
            sha: sha_hex(&list.join(",")),
            nets: vec![net],
            summary: format!("{} pads: {}{}", list.len(), shown.join(", "), if list.len() > 6 { ", …" } else { "" }),
            shapes: Vec::new(),
        });
    }
    parts.insert("nets".into(), nets);
    // Board-level graphics, zones and keep-outs.
    let (mut outline, mut keepouts, mut zones, mut graphics) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for node in tree.children().unwrap_or(&[]).iter().skip(1) {
        let h = node.head().unwrap_or("");
        if h == "zone" {
            if is_teardrop(node) {
                continue;
            }
            let text = zone_canon(node);
            let layers = layer_of(node);
            let net = item_net(node, &net_names(tree));
            let name = node.find_str("name").unwrap_or("").to_string();
            let polys: Vec<Shape> = node
                .find_all("polygon")
                .into_iter()
                .map(|p| Shape { layers: layers.clone(), pts: graphic_points(p).0, closed: true, filled: is_keepout(node), hw: 0.0, net: None })
                .collect();
            let corners: usize = polys.iter().map(|s| s.pts.len()).sum();
            if is_keepout(node) {
                keepouts.push(FpItem { key: format!("keepout {name}"), sha: sha_hex(&text), nets: Vec::new(), summary: format!("keep-out '{name}' on {}, {corners} corners", layers.join(" ")), shapes: polys });
            } else {
                zones.push(FpItem {
                    key: format!("zone {net} {} {name}", layers.join(",")),
                    sha: sha_hex(&text),
                    nets: if net.is_empty() { Vec::new() } else { vec![net.clone()] },
                    summary: format!("zone '{name}' of {net} on {}, {corners} corners", layers.join(" ")),
                    shapes: polys,
                });
            }
            continue;
        }
        if !h.starts_with("gr_") {
            continue;
        }
        let layers = layer_of(node);
        let (pts, closed) = graphic_points(node);
        if layers.iter().any(|l| l == "Edge.Cuts") {
            let text = canon(node, &["stroke", "locked"]);
            outline.push(FpItem { key: format!("{h} {}", short_sha(&text)), sha: sha_hex(&text), nets: Vec::new(), summary: format!("{h} {}", pts.iter().take(3).map(|p| format!("({}, {})", fmt_mm(p.0), fmt_mm(p.1))).collect::<Vec<_>>().join(" ")), shapes: vec![Shape { layers: all(), pts, closed, filled: false, hw: 0.0, net: None }] });
        } else if layers.iter().any(|l| is_copper_layer(l)) {
            let text = canon(node, &["locked"]);
            let hw = stroke_hw(node);
            graphics.push(FpItem { key: format!("{h} {}", short_sha(&text)), sha: sha_hex(&text), nets: Vec::new(), summary: format!("{h} on {}", layers.join(" ")), shapes: vec![Shape { layers: layers.clone(), pts, closed, filled: node.find("fill").is_some_and(|f| f.get(1).and_then(SexpNode::as_str) == Some("yes")), hw, net: None }] });
        }
    }
    for list in [&mut outline, &mut keepouts, &mut zones, &mut graphics] {
        dedupe_keys(list);
    }
    parts.insert("outline".into(), outline);
    parts.insert("keepouts".into(), keepouts);
    parts.insert("zones".into(), zones);
    parts.insert("copper_graphics".into(), graphics);
    // Layers, stack-up and the board's own setup.
    let mut layers = Vec::new();
    if let Some(l) = tree.find("layers") {
        for entry in l.children().unwrap_or(&[]).iter().skip(1) {
            let name = entry.get(1).and_then(SexpNode::as_str).unwrap_or("").to_string();
            // The user name (fourth field) is a label: reported, touches no
            // net (Pass 37 fix F9). Number, name and type touch every net.
            let SexpNode::List(fields) = entry else { continue };
            let text = canon(&SexpNode::List(fields.iter().take(3).cloned().collect()), &[]);
            layers.push(FpItem { key: name.clone(), sha: sha_hex(&text), nets: all(), summary: text.chars().take(80).collect(), shapes: Vec::new() });
            if let Some(user) = fields.get(3).and_then(SexpNode::as_str) {
                layers.push(FpItem { key: format!("{name} user name"), sha: sha_hex(user), nets: Vec::new(), summary: format!("{name} is named '{user}' (a label: touches no net)"), shapes: Vec::new() });
            }
        }
    }
    dedupe_keys(&mut layers);
    parts.insert("layers".into(), layers);
    let mut stackup = Vec::new();
    let mut rules = Vec::new();
    if let Some(g) = tree.find("general") {
        for c in g.children().unwrap_or(&[]).iter().skip(1) {
            let text = canon(c, &[]);
            stackup.push(FpItem { key: format!("general {}", c.head().unwrap_or("")), sha: sha_hex(&text), nets: all(), summary: text.chars().take(80).collect(), shapes: Vec::new() });
        }
    }
    if let Some(setup) = tree.find("setup") {
        for c in setup.children().unwrap_or(&[]).iter().skip(1) {
            let h = c.head().unwrap_or("");
            match h {
                "stackup" => {
                    for s in c.children().unwrap_or(&[]).iter().skip(1) {
                        let key = match s.head() {
                            Some("layer") => format!("layer {}", s.get(1).and_then(SexpNode::as_str).unwrap_or("")),
                            Some(other) => other.to_string(),
                            None => continue,
                        };
                        let text = canon(s, &[]);
                        stackup.push(FpItem { key, sha: sha_hex(&text), nets: all(), summary: text.chars().take(80).collect(), shapes: Vec::new() });
                    }
                }
                "pcbplotparams" | "aux_axis_origin" | "grid_origin" | "" => {}
                _ if MASK_ONLY_SETUP.contains(&h) => {
                    let text = canon(c, &[]);
                    rules.push(FpItem { key: format!("setup {h}"), sha: sha_hex(&text), nets: Vec::new(), summary: format!("{} (mask or paste only: touches no net)", text.chars().take(70).collect::<String>()), shapes: Vec::new() });
                }
                _ => {
                    let text = canon(c, &[]);
                    rules.push(FpItem { key: format!("setup {h}"), sha: sha_hex(&text), nets: all(), summary: text.chars().take(80).collect(), shapes: Vec::new() });
                }
            }
        }
    }
    dedupe_keys(&mut stackup);
    parts.insert("stackup".into(), stackup);
    // Rules from the project and the custom rules.
    if let Ok(dru) = std::fs::read_to_string(board.with_extension("kicad_dru")) {
        match konnect_sexp::parse_sexp(&format!("(dru\n{}\n)", strip_comments(&dru))) {
            Ok(t) => {
                for r in t.find_all("rule") {
                    let name = r.get(1).and_then(SexpNode::as_str).unwrap_or("").to_string();
                    let text = canon(r, &[]);
                    rules.push(FpItem { key: format!("dru {name}"), sha: sha_hex(&text), nets: all(), summary: text.chars().take(100).collect(), shapes: Vec::new() });
                }
            }
            Err(_) => rules.push(FpItem { key: "dru (unparsed)".into(), sha: sha_hex(&dru), nets: all(), summary: "the .kicad_dru does not parse; hashed as text".into(), shapes: Vec::new() }),
        }
    }
    let pro = std::fs::read_to_string(board.with_extension("kicad_pro")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let net_rules = crate::tools::routability::NetRules::for_board(board).unwrap_or_else(|| crate::tools::routability::NetRules::from_project(None));
    let net_list: Vec<String> = parts["nets"].iter().map(|i| i.key.clone()).collect();
    let mut class_members: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for n in &net_list {
        let class = net_rules.class_of(n);
        class_members.entry(class.clone()).or_default().push(n.clone());
        rules.push(FpItem { key: format!("net_class {n}"), sha: sha_hex(&class), nets: vec![n.clone()], summary: class, shapes: Vec::new() });
    }
    if let Some(pro) = &pro {
        for c in pro["net_settings"]["classes"].as_array().into_iter().flatten() {
            let name = c["name"].as_str().unwrap_or("").to_string();
            let mut c = c.clone();
            if let Value::Object(m) = &mut c {
                for k in ["pcb_color", "schematic_color", "wire_width", "bus_width", "line_style", "priority", "tuning_profile"] {
                    m.remove(k);
                }
            }
            let text = canon_json(&c);
            let members = class_members.get(&name).cloned().unwrap_or_default();
            rules.push(FpItem { key: format!("class {name}"), sha: sha_hex(&text), nets: members, summary: text.chars().take(100).collect(), shapes: Vec::new() });
        }
        for k in ["rules", "track_widths", "via_dimensions", "diff_pair_dimensions", "teardrop_options", "teardrop_parameters"] {
            let v = &pro["board"]["design_settings"][k];
            if !v.is_null() {
                let text = canon_json(v);
                rules.push(FpItem { key: format!("board_setup {k}"), sha: sha_hex(&text), nets: all(), summary: text.chars().take(100).collect(), shapes: Vec::new() });
            }
        }
    }
    dedupe_keys(&mut rules);
    parts.insert("rules".into(), rules);
    // Locked copper outside the lock (scope `unlocked`).
    let mut locked = Vec::new();
    if scope == "unlocked" {
        for item in copper_items(tree).into_iter().filter(|i| i.locked) {
            let sha = item.sha();
            locked.push(FpItem { key: format!("{} {} {sha}", item.net, item.kind), sha: sha.clone(), nets: vec![item.net.clone()], summary: format!("locked {} of {}", item.kind, item.net), shapes: vec![item.shape()] });
        }
        dedupe_keys(&mut locked);
    }
    parts.insert("locked_copper".into(), locked);
    let mut ins: Vec<FpItem> = inputs
        .iter()
        .map(|i| FpItem { key: i.name.clone(), sha: sha_hex(&i.digest), nets: if i.nets.is_empty() { all() } else { i.nets.clone() }, summary: format!("digest {}", i.digest.chars().take(16).collect::<String>()), shapes: Vec::new() })
        .collect();
    dedupe_keys(&mut ins);
    parts.insert("inputs".into(), ins);
    Fingerprint { parts }
}

/// One changed fingerprint item: the lock's version and the board's.
#[derive(Debug, Clone)]
pub(crate) struct Change {
    pub part: String,
    pub key: String,
    pub was: Option<FpItem>,
    pub now: Option<FpItem>,
}

impl Change {
    fn kind(&self) -> &'static str {
        match (&self.was, &self.now) {
            (Some(_), Some(_)) => "changed",
            (None, Some(_)) => "added",
            _ => "removed",
        }
    }
}

/// The items that differ between two fingerprints, part by part.
pub(crate) fn compare(was: &Fingerprint, now: &Fingerprint) -> Vec<Change> {
    let mut out = Vec::new();
    for p in PARTS {
        let a: BTreeMap<&str, &FpItem> = was.parts.get(*p).into_iter().flatten().map(|i| (i.key.as_str(), i)).collect();
        let b: BTreeMap<&str, &FpItem> = now.parts.get(*p).into_iter().flatten().map(|i| (i.key.as_str(), i)).collect();
        let keys: BTreeSet<&str> = a.keys().chain(b.keys()).copied().collect();
        for k in keys {
            let (x, y) = (a.get(k), b.get(k));
            if x.map(|i| &i.sha) != y.map(|i| &i.sha) {
                out.push(Change { part: (*p).to_string(), key: k.to_string(), was: x.map(|i| (*i).clone()), now: y.map(|i| (*i).clone()) });
            }
        }
    }
    out
}

// ─── The lock file ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct Lock {
    pub scope: String,
    pub fingerprint: Fingerprint,
    /// Per net, the accepted copper, sorted by digest.
    pub nets: BTreeMap<String, Vec<CopperItem>>,
    pub copper_sha: String,
    pub drc: Value,
    pub provenance: Value,
    pub inputs: Vec<Input>,
    pub clearance_mm: f64,
}

pub(crate) fn default_lock_path(board: &Path) -> PathBuf {
    let stem = board.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    board.parent().unwrap_or(Path::new(".")).join(format!("{stem}.routelock.json"))
}

/// JSON with every value below `depth` on one line, so items read one per
/// line and the file stays small.
fn write_json(v: &Value, depth: usize, pretty_depth: usize, out: &mut String) {
    let pad = |n: usize| " ".repeat(n);
    if depth >= pretty_depth {
        out.push_str(&serde_json::to_string(v).unwrap_or_default());
        return;
    }
    match v {
        Value::Object(m) if !m.is_empty() => {
            out.push_str("{\n");
            for (i, (k, val)) in m.iter().enumerate() {
                out.push_str(&pad(depth + 1));
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push_str(": ");
                write_json(val, depth + 1, pretty_depth, out);
                out.push_str(if i + 1 < m.len() { ",\n" } else { "\n" });
            }
            out.push_str(&pad(depth));
            out.push('}');
        }
        Value::Array(a) if !a.is_empty() => {
            out.push_str("[\n");
            for (i, val) in a.iter().enumerate() {
                out.push_str(&pad(depth + 1));
                write_json(val, depth + 1, pretty_depth, out);
                out.push_str(if i + 1 < a.len() { ",\n" } else { "\n" });
            }
            out.push_str(&pad(depth));
            out.push(']');
        }
        other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
    }
}

impl Lock {
    pub(crate) fn items(&self) -> impl Iterator<Item = &CopperItem> {
        self.nets.values().flatten()
    }

    pub(crate) fn to_text(&self, board_name: &str) -> String {
        let mut fp_items = serde_json::Map::new();
        for p in PARTS {
            fp_items.insert((*p).into(), json!(self.fingerprint.parts.get(*p).into_iter().flatten().map(FpItem::json).collect::<Vec<_>>()));
        }
        let mut nets = serde_json::Map::new();
        for (net, items) in &self.nets {
            nets.insert(net.clone(), json!(items.iter().map(CopperItem::json).collect::<Vec<_>>()));
        }
        let kinds = |k: &str| self.items().filter(|i| i.kind == k).count();
        let v = json!({
            "format": FORMAT,
            "board": board_name,
            "scope": self.scope,
            "fingerprint": self.fingerprint.summary_json(),
            "copper": {"sha256": self.copper_sha, "items": self.items().count(), "nets": self.nets.len(), "segments": kinds("segment"), "arcs": kinds("arc"), "vias": kinds("via"), "locked": self.items().filter(|i| i.locked).count()},
            "drc": self.drc,
            "clearance_mm": r6(self.clearance_mm),
            "inputs": self.inputs.iter().map(|i| json!({"name": i.name, "digest": i.digest, "nets": i.nets})).collect::<Vec<_>>(),
            "provenance": self.provenance,
            "fingerprint_items": fp_items,
            "nets": nets,
        });
        // The whole-body digest (Pass 37 fix F7): over the lock as written
        // and read back, every field but the digest itself.
        let mut body = String::new();
        write_json(&v, 0, 3, &mut body);
        let digest = body_sha(&serde_json::from_str(&body).expect("the lock text is JSON"));
        let mut v = v;
        v["lock_sha256"] = json!(digest);
        let mut out = String::new();
        write_json(&v, 0, 3, &mut out);
        out.push('\n');
        out
    }

    /// Read and check a lock file: the format, every item's digest and the
    /// copper and fingerprint digests (a hand-edited lock is refused).
    pub(crate) fn read(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read the route lock {}", path.display()))?;
        let v: Value = serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))?;
        if v["format"] != FORMAT {
            anyhow::bail!("{} is not a route lock of format {FORMAT} (format: {})", path.display(), v["format"]);
        }
        // Every field is under one digest (Pass 37 fix F7): drc, scope,
        // board, inputs, provenance and the fingerprint items' nets and
        // shapes too, not only the copper and the part digests.
        match v["lock_sha256"].as_str() {
            Some(d) if d == body_sha(&v) => {}
            Some(_) => anyhow::bail!("the lock {} does not match its own digest (lock_sha256): the file was edited; save the lock again", path.display()),
            None => anyhow::bail!("the lock {} has no lock_sha256 (saved before the Pass 37 fix round, or edited): save the lock again", path.display()),
        }
        if !matches!(v["scope"].as_str(), Some("all" | "unlocked")) {
            anyhow::bail!("the lock {} has scope {}: only all or unlocked", path.display(), v["scope"]);
        }
        let mut nets = BTreeMap::new();
        for (net, items) in v["nets"].as_object().context("the lock has no 'nets'")? {
            let mut list = Vec::new();
            for it in items.as_array().context("a net's items must be an array")? {
                let item = CopperItem::from_json(net, it)?;
                if it["sha"].as_str() != Some(item.sha().as_str()) {
                    anyhow::bail!("the lock's {} item of {net} does not match its own digest (sha {}): the file was edited; save the lock again", item.kind, it["sha"]);
                }
                list.push(item);
            }
            nets.insert(net.clone(), list);
        }
        let mut parts = BTreeMap::new();
        for p in PARTS {
            let items: Vec<FpItem> = v["fingerprint_items"][*p].as_array().into_iter().flatten().map(FpItem::from_json).collect();
            if v["fingerprint"]["parts"][*p]["sha256"].as_str() != Some(Fingerprint::part_sha(&items).as_str()) {
                anyhow::bail!("the lock's fingerprint part '{p}' does not match its items: the file was edited; save the lock again");
            }
            parts.insert((*p).to_string(), items);
        }
        let lock = Lock {
            scope: v["scope"].as_str().unwrap_or("all").to_string(),
            fingerprint: Fingerprint { parts },
            copper_sha: v["copper"]["sha256"].as_str().unwrap_or("").to_string(),
            nets,
            drc: v["drc"].clone(),
            provenance: v["provenance"].clone(),
            inputs: parse_inputs(&v["inputs"]).map_err(|e| anyhow::anyhow!(e))?,
            clearance_mm: v["clearance_mm"].as_f64().unwrap_or(0.0),
        };
        if lock.copper_sha != copper_sha(lock.items()) {
            anyhow::bail!("the lock's copper digest does not match its items: the file was edited; save the lock again");
        }
        if v["fingerprint"]["sha256"].as_str() != Some(lock.fingerprint.sha().as_str()) {
            anyhow::bail!("the lock's fingerprint digest does not match its parts: the file was edited; save the lock again");
        }
        Ok(lock)
    }
}

/// Lock coordinates and sizes stay below this (10 m).
const MAX_MM: f64 = 10_000.0;

/// The digest of a lock's JSON without its `lock_sha256` field: keys
/// sorted at every level, numbers and strings as serde_json writes them.
fn body_sha(v: &Value) -> String {
    fn exact(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (k, key) in keys.iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String((*key).clone()).to_string());
                    out.push(':');
                    exact(&m[*key], out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (k, x) in a.iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    exact(x, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    match v {
        Value::Object(m) => exact(&Value::Object(m.iter().filter(|(k, _)| k.as_str() != "lock_sha256").map(|(k, x)| (k.clone(), x.clone())).collect()), &mut out),
        other => exact(other, &mut out),
    }
    sha_hex(&out)
}

/// Copper in the lock's scope: everything (`all`) or the unlocked items.
fn in_scope(item: &CopperItem, scope: &str) -> bool {
    scope != "unlocked" || !item.locked
}

// ─── The touched-net rule ───────────────────────────────────────────────────

/// What a fingerprint change keeps and drops of the lock.
#[derive(Debug, Clone, Default)]
pub(crate) struct Touched {
    /// Net → why it is touched.
    pub nets: BTreeMap<String, Vec<String>>,
    /// Every net is touched (a rule, layer or stack-up change).
    pub all: bool,
    /// Per net, the digests of the lock items kept by `replay_untouched`.
    pub kept: BTreeMap<String, Vec<String>>,
    /// Per net, how many lock items are dropped.
    pub dropped: BTreeMap<String, usize>,
}

/// Connected copper of one net (items that overlap on a common layer).
fn islands(items: &[CopperItem]) -> Vec<Vec<usize>> {
    let shapes: Vec<Shape> = items.iter().map(CopperItem::shape).collect();
    let n = items.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], x: usize) -> usize {
        let mut r = x;
        while p[r] != r {
            r = p[r];
        }
        let mut y = x;
        while p[y] != r {
            let nx = p[y];
            p[y] = r;
            y = nx;
        }
        r
    }
    for i in 0..n {
        for j in i + 1..n {
            if shape_distance(&shapes[i], &shapes[j]).is_some_and(|d| d <= 1e-6) {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                if a != b {
                    parent[a] = b;
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let r = find(&mut parent, i);
        groups.entry(r).or_default().push(i);
    }
    groups.into_values().collect()
}

/// The rule: a net is touched when
/// 1. a changed item names it (a pad of a changed or moved footprint, its
///    net class, its pads, its zone, its locked copper, an input naming it),
///    or names every net (a rule, layer or stack-up change); or
/// 2. a changed item's old or new geometry comes within `distance_mm` of
///    the net's locked copper or of its pads, on a common copper layer.
///
/// `distance_mm` is the largest clearance a rule of the board can ask for
/// (net classes, Board Setup minimums, `.kicad_dru` clearance constraints)
/// plus 0.01 mm: KiCad's DRC checks clearances edge to edge, so copper
/// farther than that from every change cannot get a new clearance error
/// from it. A net with a pour (a non-keep-out zone of its own) is judged
/// per connected copper island: its islands are joined by the plane, so
/// dropping one (a fan-out via and its stub) leaves no half route of the
/// others. Every other net is kept or dropped whole. The replay's own DRC
/// gate checks what the rule keeps.
pub(crate) fn touched(lock: &Lock, now: &Fingerprint, changes: &[Change], distance_mm: f64) -> Touched {
    let mut t = Touched::default();
    let mut shapes: Vec<(String, Shape)> = Vec::new();
    for c in changes {
        let label = format!("{} {} {}", c.part, c.key, c.kind());
        for v in [&c.was, &c.now].into_iter().flatten() {
            for n in &v.nets {
                if n == "*" {
                    t.all = true;
                    t.nets.entry("*".into()).or_default().push(label.clone());
                } else {
                    t.nets.entry(n.clone()).or_default().push(format!("{label} (names it)"));
                }
            }
            for s in &v.shapes {
                if let Some(n) = &s.net {
                    t.nets.entry(n.clone()).or_default().push(format!("{label} (its pad)"));
                }
                shapes.push((label.clone(), s.clone()));
            }
        }
    }
    // A net class change (its rules, or a net's class): the members'
    // pads and lock copper count as changed geometry, so the copper of
    // other nets within D of them is touched (a raised clearance reaches
    // the neighbours; D is computed from the board's rules as they are now).
    for c in changes.iter().filter(|c| c.part == "rules" && (c.key.starts_with("class ") || c.key.starts_with("net_class "))) {
        let label = format!("{} {} {}", c.part, c.key, c.kind());
        let members: BTreeSet<&String> = [&c.was, &c.now].into_iter().flatten().flat_map(|v| v.nets.iter()).filter(|n| *n != "*").collect();
        for item in now.parts.get("footprints").into_iter().flatten() {
            for p in item.shapes.iter().filter(|p| p.net.as_ref().is_some_and(|n| members.contains(n))) {
                shapes.push((format!("{label} (a member's pad)"), Shape { net: None, ..p.clone() }));
            }
        }
        for m in &members {
            for i in lock.nets.get(*m).into_iter().flatten() {
                shapes.push((format!("{label} (a member's copper)"), i.shape()));
            }
        }
    }
    // An outline change is an area change: copper left outside the new
    // outline is touched wherever it lies, not only near the edge. An
    // outline that does not close touches every net.
    let outline_changed = changes.iter().any(|c| c.part == "outline");
    let edges: Vec<((f64, f64), (f64, f64))> = if outline_changed { now.parts.get("outline").into_iter().flatten().flat_map(|i| i.shapes.iter().flat_map(Shape::segments)).collect() } else { Vec::new() };
    if outline_changed && !edges_close(&edges) {
        t.all = true;
        t.nets.entry("*".into()).or_default().push("outline changed: the new outline does not close".into());
    }
    let every_net = t.all;
    let outside = |s: &Shape| -> bool { outline_changed && !every_net && s.pts.iter().any(|p| !inside_edges(*p, &edges)) };
    let within = |l: &str, what: &str| if l.starts_with("outline changed: outside") { format!("{l} ({what})") } else { format!("{l} (within {} mm of {what})", fmt_mm(distance_mm)) };
    t.nets.remove("*");
    for v in t.nets.values_mut() {
        v.sort();
        v.dedup();
    }
    // Pads of every footprint, old and new, by net.
    let mut pads: Vec<Shape> = Vec::new();
    for fp in [&lock.fingerprint, now] {
        for item in fp.parts.get("footprints").into_iter().flatten() {
            pads.extend(item.shapes.iter().filter(|s| s.net.is_some()).cloned());
        }
    }
    let near = |s: &Shape| -> Option<String> {
        shapes.iter().find(|(_, c)| shape_distance(c, s).is_some_and(|d| d <= distance_mm)).map(|(l, _)| l.clone()).or_else(|| outside(s).then(|| "outline changed: outside the new outline".to_string()))
    };
    for p in &pads {
        let net = p.net.clone().unwrap_or_default();
        if t.nets.contains_key(&net) {
            continue;
        }
        if let Some(l) = near(p) {
            t.nets.entry(net).or_default().push(within(&l, "its pad"));
        }
    }
    let pour_nets: BTreeSet<String> = [&lock.fingerprint, now].iter().flat_map(|f| f.parts.get("zones").into_iter().flatten()).flat_map(|z| z.nets.iter().cloned()).collect();
    for (net, items) in &lock.nets {
        if t.all {
            t.dropped.insert(net.clone(), items.len());
            continue;
        }
        let named = t.nets.contains_key(net);
        if pour_nets.contains(net) {
            // Per island: dropped when near a change, or touching a pad of
            // a changed footprint.
            let changed_pads: Vec<&Shape> = shapes.iter().map(|(_, s)| s).filter(|s| s.net.as_deref() == Some(net.as_str())).collect();
            let mut kept = Vec::new();
            let mut dropped = 0;
            for island in islands(items) {
                let near_change = island.iter().find_map(|&i| near(&items[i].shape()));
                let on_changed_pad = island.iter().any(|&i| changed_pads.iter().any(|p| shape_distance(p, &items[i].shape()).is_some_and(|d| d <= 1e-6)));
                if near_change.is_some() || on_changed_pad {
                    dropped += island.len();
                    if let Some(l) = near_change {
                        t.nets.entry(net.clone()).or_default().push(within(&l, "an island of its copper"));
                    }
                } else {
                    kept.extend(island.iter().map(|&i| items[i].sha()));
                }
            }
            if dropped > 0 {
                t.nets.entry(net.clone()).or_default();
                t.dropped.insert(net.clone(), dropped);
            } else if named {
                // Named (its zone, class or pads changed) but no island is
                // near the change: its copper is kept; the net is still
                // reported as touched with its reason.
            }
            if !kept.is_empty() {
                t.kept.insert(net.clone(), kept);
            }
            continue;
        }
        let near_change = if named { None } else { items.iter().find_map(|i| near(&i.shape())) };
        if let Some(l) = &near_change {
            t.nets.entry(net.clone()).or_default().push(within(l, "its copper"));
        }
        if named || near_change.is_some() {
            t.dropped.insert(net.clone(), items.len());
        } else {
            t.kept.insert(net.clone(), items.iter().map(CopperItem::sha).collect());
        }
    }
    for v in t.nets.values_mut() {
        v.sort();
        v.dedup();
    }
    t
}

/// Pass 37 fix round: when any member of a pair or skew group is dropped,
/// every member with lock copper is dropped too, with the reason.
pub(crate) fn close_groups(t: &mut Touched, lock: &Lock, groups: &[(BTreeSet<String>, &'static str)]) {
    if t.all {
        return;
    }
    loop {
        let mut changed = false;
        for (group, source) in groups {
            let Some(dropped) = group.iter().find(|n| t.dropped.contains_key(*n)).cloned() else { continue };
            for m in group {
                let Some(items) = lock.nets.get(m) else { continue };
                if t.dropped.get(m) == Some(&items.len()) {
                    continue;
                }
                t.dropped.insert(m.clone(), items.len());
                t.kept.remove(m);
                t.nets.entry(m.clone()).or_default().push(format!("in a pair or skew group with {dropped} ({source}): kept or dropped whole"));
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

// ─── Board access ────────────────────────────────────────────────────────────

/// The board's text: KiCad's when it holds the board, else the saved file.
async fn read_board(ctx: &ToolContext, board: &Path, file: &Path, tool: &str) -> anyhow::Result<Result<(String, &'static str), CallToolResult>> {
    let live = crate::tools::with_bound_board_ipc_classified(ctx, board, |client, document| client.save_document_to_string_in(document)).await?;
    let saved = || konnect_sexp::writer::read_consistent(file).map_err(|e| anyhow::anyhow!("read {}: {e}", file.display()));
    Ok(Ok(match live {
        Ok(crate::tools::BoardBinding::Bound(text)) => (text, "live"),
        Ok(crate::tools::BoardBinding::Unserved { .. }) | Err(konnect_ipc::IpcFailure::Unreachable(_)) => (saved()?, "saved_file"),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => (saved()?, "saved_file"),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) => return Ok(Err(crate::tools::ipc_target_error_result(&error))),
        Err(failure) => return Ok(Err(CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: failure.message().to_string() }, format!("{tool} refused: {}", failure.message())))),
    }))
}

fn refuse(field: &str, message: String) -> CallToolResult {
    CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: field.into(), reason: message.clone() }, message)
}

fn error_body(body: Value) -> CallToolResult {
    CallToolResult::error(body.to_string())
}

/// Per net, the unconnected items of a DRC report.
fn unconnected_by_net(report: &crate::tools::cli::DrcReport) -> BTreeMap<String, usize> {
    crate::tools::pcb_routing::unconnected_by_net(report)
}

fn drc_summary(report: &crate::tools::cli::DrcReport, seconds: f64) -> Value {
    let by = |sev: &str| report.violations.iter().filter(|v| v.severity == sev).count();
    let mut rules: BTreeMap<String, usize> = BTreeMap::new();
    for v in report.violations.iter().filter(|v| v.severity == "error") {
        *rules.entry(v.rule.clone()).or_insert(0) += 1;
    }
    json!({
        "errors": by("error"),
        "warnings": by("warning"),
        "unconnected": report.unconnected_items.as_ref().map(Vec::len),
        "unconnected_by_net": unconnected_by_net(report),
        "errors_by_rule": rules,
        "seconds": (seconds * 10.0).round() / 10.0,
        "method": "kicad-cli DRC with the project's rules (.kicad_pro, .kicad_dru), zones refilled",
    })
}

/// What the route log says about the jobs that made the copper.
fn route_log_provenance(board: &Path) -> Value {
    let events = crate::tools::route_log::read(board);
    let exports: Vec<Value> = events
        .iter()
        .filter(|e| e.kind == "export")
        .map(|e| json!({"job": e.job, "order_seed": e.order_seed.unwrap_or(0), "nets": e.nets.len(), "job_sha256": e.job_sha256, "board_sha256": e.exported_sha256}))
        .collect();
    let imports: Vec<Value> = events
        .iter()
        .filter(|e| e.kind == "import")
        .map(|e| json!({"job": e.job, "order_seed": e.order_seed.unwrap_or(0), "nets": e.nets.len(), "still_open": e.open_nets, "board_sha256": e.board_sha256}))
        .collect();
    let replays: Vec<Value> = events.iter().filter(|e| e.kind == "replay").map(|e| json!({"nets": e.nets.len(), "board_sha256": e.board_sha256})).collect();
    json!({"log": crate::tools::route_log::log_path(board), "events": events.len(), "exports": exports, "imports": imports, "replays": replays})
}

fn now_iso() -> String {
    let s = crate::tools::board_history::chrono_like_stamp();
    format!("{}-{}-{}T{}:{}:{}Z", &s[0..4], &s[4..6], &s[6..8], &s[9..11], &s[11..13], &s[13..15])
}

// ─── save_route_lock ─────────────────────────────────────────────────────────

pub(crate) async fn handle_save(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let file = board.canonicalize().unwrap_or_else(|_| board.clone());
    let scope = args["scope"].as_str().unwrap_or("all").to_string();
    let inputs = match parse_inputs(&args["inputs"]) {
        Ok(i) => i,
        Err(e) => return Ok(refuse("inputs", format!("save_route_lock refused: {e}"))),
    };
    let accept_findings = args["accept_drc_findings"].as_bool().unwrap_or(false);
    let out = args["output"].as_str().map(PathBuf::from).unwrap_or_else(|| default_lock_path(&file));
    let (text, basis) = match read_board(ctx, &board, &file, "save_route_lock").await? {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let tree = konnect_sexp::parse_sexp(&text).context("parse the board")?;
    let all_copper = copper_items(&tree);
    let mut nets: BTreeMap<String, Vec<CopperItem>> = BTreeMap::new();
    for item in all_copper.iter().filter(|i| in_scope(i, &scope)) {
        let mut item = item.clone();
        item.uuid = None;
        nets.entry(item.net.clone()).or_default().push(item);
    }
    for list in nets.values_mut() {
        list.sort_by_cached_key(|i| (i.kind.clone(), i.sha()));
    }
    if nets.is_empty() {
        return Ok(refuse("board", format!("save_route_lock refused: the board has no copper in scope '{scope}' to lock")));
    }
    let fp = fingerprint(&tree, &file, &scope, &inputs);
    // The DRC of the accepted board (zones refilled).
    let t0 = std::time::Instant::now();
    let (report, _) = crate::tools::pcb_routing::drc_with_project_rules(&ctx.config.kicad_cli, &file, &text, true).await.context("DRC of the board to lock")?;
    let drc = drc_summary(&report, t0.elapsed().as_secs_f64());
    let errors = drc["errors"].as_u64().unwrap_or(0);
    let unconnected = drc["unconnected"].as_u64().unwrap_or(0);
    if (errors > 0 || unconnected > 0) && !accept_findings {
        return Ok(error_body(json!({
            "message": format!("save_route_lock refused: KiCad's DRC finds {errors} error(s) and {unconnected} unconnected item(s) on this board; a lock records accepted copper. Fix them, or pass accept_drc_findings: true if they are accepted as they are (the lock records the DRC, and a replay must reach the same)."),
            "error": ToolErrorKind::HandlerError { reason: "DRC findings".into() },
            "drc": drc,
        })));
    }
    let (clearance, clearance_from) = clearance_max(&file);
    let mut provenance = json!({
        "saved_at": now_iso(),
        "konnect_commit": option_env!("KONNECT_BUILD_COMMIT"),
        "board_source": basis,
        "board_sha256": crate::tools::route_log::sha256_hex(&text),
        "note": args["note"].as_str(),
        "route_log": route_log_provenance(&file),
    });
    if let Some(s) = args["route_seconds"].as_f64() {
        provenance["route_seconds"] = json!(s);
    }
    let lock = Lock { scope: scope.clone(), fingerprint: fp, copper_sha: copper_sha(nets.values().flatten()), nets, drc: drc.clone(), provenance: provenance.clone(), inputs: inputs.clone(), clearance_mm: clearance };
    let name = file.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let body = lock.to_text(&name);
    konnect_sexp::writer::write_atomic(&out, &body).map_err(|e| anyhow::anyhow!("write {}: {e}", out.display()))?;
    let kinds = |k: &str| lock.items().filter(|i| i.kind == k).count();
    let outside = all_copper.len() - lock.items().count();
    Ok(CallToolResult::json(&json!({
        "lock": out,
        "bytes": body.len(),
        "scope": scope,
        "board_source": basis,
        "fingerprint": lock.fingerprint.summary_json(),
        "copper": {"sha256": lock.copper_sha, "items": lock.items().count(), "nets": lock.nets.len(), "segments": kinds("segment"), "arcs": kinds("arc"), "vias": kinds("via"), "locked": lock.items().filter(|i| i.locked).count(), "outside_the_lock": outside},
        "drc": drc,
        "touch_distance_mm": r6(clearance + TOUCH_MARGIN_MM),
        "touch_distance_from": clearance_from,
        "inputs": inputs.iter().map(|i| json!({"name": i.name, "digest": i.digest, "nets": i.nets})).collect::<Vec<_>>(),
        "provenance": provenance,
        "next_step": "on a rebuild, call replay_route_lock with the same inputs before any routing step: it replays this copper in one gated step when nothing that shapes routing changed, and otherwise reports what changed and the options",
    })))
}

// ─── replay_route_lock ───────────────────────────────────────────────────────

/// Top-level blocks of a board text whose KIID is in `ids`, as byte ranges
/// with their line's leading whitespace and trailing newline.
fn ranges_of(text: &str, ids: &BTreeSet<String>) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (s, e) in konnect_sexp::writer::find_direct_child_blocks(text, "kicad_pcb") {
        let block = &text[s..e];
        if !(block.starts_with("(segment") || block.starts_with("(arc") || block.starts_with("(via")) {
            continue;
        }
        let Ok(node) = konnect_sexp::parse_sexp(block) else { continue };
        if node.find_str("uuid").or_else(|| node.find_str("tstamp")).is_some_and(|id| ids.contains(id)) {
            let start = text[..s].rfind('\n').map(|i| i + 1).filter(|&i| text[i..s].trim().is_empty()).unwrap_or(s);
            let end = if text[e..].starts_with('\n') { e + 1 } else { e };
            out.push((start, end));
        }
    }
    out
}

/// The board text with `remove` deleted and `add` inserted before the
/// closing parenthesis.
fn edited_text(text: &str, remove: &BTreeSet<String>, add: &[&CopperItem]) -> anyhow::Result<String> {
    let mut out = String::with_capacity(text.len() + add.len() * 200);
    let mut at = 0;
    for (s, e) in ranges_of(text, remove) {
        out.push_str(&text[at..s]);
        at = e;
    }
    out.push_str(&text[at..]);
    let close = out.rfind(')').context("the board text has no closing parenthesis")?;
    let mut items = String::new();
    for i in add {
        items.push_str(&i.board_text());
    }
    let mut done = String::with_capacity(out.len() + items.len());
    done.push_str(out[..close].trim_end_matches(['\t', ' ']));
    if !done.ends_with('\n') {
        done.push('\n');
    }
    done.push_str(&items);
    done.push_str(&out[close..]);
    Ok(done)
}

/// The plan: per net, the lock items to have on the board.
struct Plan {
    /// Net → lock items to replay.
    replay: BTreeMap<String, Vec<CopperItem>>,
    /// Nets the lock has copper for that are not (or not wholly) replayed.
    to_route: BTreeSet<String>,
    full: bool,
}

fn multiset(items: impl Iterator<Item = String>) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for s in items {
        *m.entry(s).or_insert(0) += 1;
    }
    m
}

/// Copper on the board in the plan's scope: how many lock items are
/// already there, and the copper the lock does not hold on the nets it
/// would replay (a whole replay: anywhere in scope).
fn split_existing<'a>(existing: &'a [CopperItem], replay: &BTreeMap<String, Vec<CopperItem>>, full: bool) -> (usize, Vec<&'a CopperItem>) {
    let mut want: BTreeMap<String, BTreeMap<String, usize>> = replay.iter().map(|(n, items)| (n.clone(), multiset(items.iter().map(CopperItem::sha)))).collect();
    let mut present = 0usize;
    let mut foreign = Vec::new();
    for item in existing {
        if !full && !replay.contains_key(&item.net) {
            continue;
        }
        match want.get_mut(&item.net).and_then(|m| m.get_mut(&item.sha())) {
            Some(n) if *n > 0 => {
                *n -= 1;
                present += 1;
            }
            _ => foreign.push(item),
        }
    }
    (present, foreign)
}

/// What `replace` would rip: the items (up to 20 shown), their nets, and a
/// digest that binds a `replace` to exactly this copper (`expect_foreign_sha`).
fn would_rip(foreign: &[&CopperItem]) -> Value {
    let nets: BTreeSet<&String> = foreign.iter().map(|i| &i.net).collect();
    json!({
        "items": foreign.len(),
        "nets": nets,
        "shown": foreign.iter().take(20).map(|i| { let mut v = i.json(); v["net"] = json!(i.net); v }).collect::<Vec<_>>(),
        "foreign_sha": foreign_sha(foreign),
    })
}

fn foreign_sha(foreign: &[&CopperItem]) -> String {
    let mut lines: Vec<String> = foreign.iter().map(|i| format!("{}\t{}", i.net, i.sha())).collect();
    lines.sort();
    sha_hex(&lines.join("\n"))
}

/// The plan `replay_untouched` would follow for a touched set.
fn untouched_plan(lock: &Lock, t: &Touched) -> Plan {
    let mut replay = BTreeMap::new();
    for (net, keep) in &t.kept {
        let mut left = multiset(keep.iter().cloned());
        let items: Vec<CopperItem> = lock.nets[net].iter().filter(|i| left.get_mut(&i.sha()).is_some_and(|n| if *n > 0 { *n -= 1; true } else { false })).cloned().collect();
        replay.insert(net.clone(), items);
    }
    Plan { replay, to_route: t.dropped.keys().cloned().collect(), full: false }
}

#[allow(clippy::too_many_arguments)]
fn mismatch_report(lock: &Lock, now: &Fingerprint, changes: &[Change], t: &Touched, distance: f64, args: &Value, lock_path: &Path, existing: &[CopperItem]) -> Value {
    let mut parts: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for c in changes {
        parts.entry(c.part.clone()).or_default().push(json!({"key": c.key, "change": c.kind(), "was": c.was.as_ref().map(|i| i.summary.clone()), "now": c.now.as_ref().map(|i| i.summary.clone())}));
    }
    let changed_parts: Vec<Value> = parts.into_iter().map(|(p, items)| json!({"part": p, "means": part_meaning(&p), "count": items.len(), "items": items.into_iter().take(20).collect::<Vec<_>>()})).collect();
    let total: usize = lock.items().count();
    let dropped: usize = t.dropped.values().sum();
    let kept: usize = t.kept.values().map(Vec::len).sum();
    let to_route: Vec<String> = t.dropped.keys().cloned().collect();
    let drc_s = lock.drc["seconds"].as_f64().unwrap_or(10.0);
    let route_s = lock.provenance["route_seconds"].as_f64();
    let replay_s = (drc_s * 3.0 + 2.0).round();
    let share = if total == 0 { 0.0 } else { dropped as f64 / total as f64 };
    let est = |s: f64| route_s.map(|r| (r * s + replay_s).round());
    let mut apply = json!({"board": args["board"], "lock": lock_path, "mode": "replay_untouched", "expect_fingerprint": now.sha()});
    if !args["inputs"].is_null() {
        apply["inputs"] = args["inputs"].clone();
    }
    // Never pre-filled: `replace` is the caller's choice, for the copper
    // listed in `would_rip`, bound by its digest.
    let plan = untouched_plan(lock, t);
    let (_, foreign) = split_existing(existing, &plan.replay, false);
    let rip = if foreign.is_empty() { Value::Null } else { would_rip(&foreign) };
    let options = json!([
        {
            "option": "replay_untouched",
            "available": !t.all && kept > 0,
            "why_not": if t.all { Some("a change names every net (rules, layers or stack-up): nothing is untouched") } else if kept == 0 { Some("no lock copper is untouched") } else { None },
            "nets_kept": t.kept.len(),
            "items_kept": kept,
            "items_dropped": dropped,
            "nets_to_route": to_route,
            "estimate_s": est(share),
            "apply_args": if t.all || kept == 0 { Value::Null } else { apply },
            "would_rip": rip,
            "replace_note": if foreign.is_empty() { Value::Null } else { json!("the board already holds copper the lock does not on nets this option replays (would_rip). apply_args as given is refused while it is there. To rip exactly that copper, add replace: true and expect_foreign_sha: would_rip.foreign_sha; any copper laid after this report changes the digest and is refused, never ripped") },
            "then": "route the nets_to_route with the normal steps (fan-out for plane nets, then the grouped autoroute and check_routability)",
        },
        {
            "option": "reroute_all",
            "available": true,
            "nets_to_route": lock.nets.len(),
            "items_dropped": total,
            "estimate_s": route_s.map(f64::round),
            "apply_args": Value::Null,
            "then": "do not replay: run the build's routing steps from the start, review the copper, and save a new lock",
        }
    ]);
    json!({
        "status": "fingerprint_mismatch",
        "replayed": false,
        "changed": false,
        "message": format!("replay_route_lock did not replay: {} item(s) that shape routing differ from the lock (changed_parts). Nothing was written. {} of {} net(s) are touched by the change; choose an option (replay_untouched replays the rest, reroute_all routes everything again).", changes.len(), t.dropped.len(), lock.nets.len()),
        "lock_fingerprint": lock.fingerprint.sha(),
        "board_fingerprint": now.sha(),
        "changed_parts": changed_parts,
        "touch_rule": {
            "distance_mm": r6(distance),
            "rule": "a net is touched when a changed item names it (a pad of a changed footprint, its class, its pads, its zone, its locked copper, an input naming it; a rule, layer or stack-up change names every net), or when a changed item's old or new geometry comes within distance_mm of the net's lock copper or pads on a common copper layer. A net with its own pour is judged per copper island (the plane joins its islands); other nets are kept or dropped whole.",
            "source": "distance_mm is the largest clearance a rule of this board can ask for (net classes, Board Setup minimums, .kicad_dru clearance constraints) plus 0.01 mm: KiCad's DRC measures clearance edge to edge, so lock copper farther than that from every change gets no new clearance error from it (judgement on that basis); the replay's DRC gate checks the result",
        },
        "touched_nets": t.nets.iter().filter(|(n, _)| t.dropped.contains_key(*n) || !lock.nets.contains_key(*n)).take(40).map(|(n, why)| json!({"net": n, "lock_items": lock.nets.get(n).map(Vec::len).unwrap_or(0), "dropped": t.dropped.get(n).copied().unwrap_or(0), "why": why.iter().take(3).collect::<Vec<_>>()})).collect::<Vec<_>>(),
        "touched_count": t.dropped.len(),
        "every_net_touched": t.all,
        "options": options,
        "costs_basis": format!("replay ≈ 3 DRC runs at the lock's measured {drc_s:.1} s each; routing ≈ the lock's route_seconds ({}) times the share of lock items dropped (a linear judgement)", route_s.map(|s| format!("{s:.0} s")).unwrap_or_else(|| "not recorded at save, so unknown".into())),
        "decision": "the caller chooses: call again with an option's apply_args, or route everything again",
    })
}

pub(crate) async fn handle_replay(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let file = board.canonicalize().unwrap_or_else(|_| board.clone());
    let lock_path = args["lock"].as_str().map(PathBuf::from).unwrap_or_else(|| default_lock_path(&file));
    let mode = args["mode"].as_str().unwrap_or("replay");
    let replace = args["replace"].as_bool().unwrap_or(false);
    let inputs = match parse_inputs(&args["inputs"]) {
        Ok(i) => i,
        Err(e) => return Ok(refuse("inputs", format!("replay_route_lock refused: {e}"))),
    };
    let lock = match Lock::read(&lock_path) {
        Ok(l) => l,
        Err(e) => return Ok(CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: "lock".into(), reason: format!("{e:#}") }, format!("replay_route_lock refused: {e:#}"))),
    };
    if mode == "replay_untouched" && args["expect_fingerprint"].as_str().is_none() {
        return Ok(refuse("expect_fingerprint", "replay_route_lock refused: mode 'replay_untouched' needs expect_fingerprint, the board_fingerprint of the mismatch report it applies (the option's apply_args carry it)".into()));
    }
    let (before, basis) = match read_board(ctx, &board, &file, "replay_route_lock").await? {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let tree = konnect_sexp::parse_sexp(&before).context("parse the board")?;
    let now = fingerprint(&tree, &file, &lock.scope, &inputs);
    let changes = compare(&lock.fingerprint, &now);
    let (clearance, _) = clearance_max(&file);
    let distance = clearance + TOUCH_MARGIN_MM;
    // Copper already on the board, in the lock's scope.
    let existing: Vec<CopperItem> = copper_items(&tree).into_iter().filter(|i| in_scope(i, &lock.scope)).collect();
    let plan = if changes.is_empty() {
        Plan { replay: lock.nets.clone(), to_route: BTreeSet::new(), full: true }
    } else {
        let mut t = touched(&lock, &now, &changes, distance);
        // A pair or skew group is kept or dropped whole: half a pair kept
        // fails the skew rule (eth, shrunk outline: /ETH_RX_P dropped,
        // /ETH_RX_N kept, the DRC trial refused the option).
        let lock_nets: BTreeSet<String> = lock.nets.keys().cloned().collect();
        close_groups(&mut t, &lock, &crate::tools::pcb_routing::import_groups(&file, &[], &lock_nets));
        let report = || mismatch_report(&lock, &now, &changes, &t, distance, args, &lock_path, &existing);
        match mode {
            "check" => return Ok(CallToolResult::json(&report())),
            "replay_untouched" => {
                if args["expect_fingerprint"].as_str() != Some(now.sha().as_str()) {
                    let mut body = report();
                    body["message"] = json!(format!("replay_route_lock refused: the board's fingerprint is {}, not the expect_fingerprint given ({}): the board changed since that report. Nothing was written; the report below is for the board as it is now.", now.sha(), args["expect_fingerprint"].as_str().unwrap_or("")));
                    body["error"] = json!(ToolErrorKind::Conflict { paths: vec![file.display().to_string()] });
                    return Ok(error_body(body));
                }
                if t.all {
                    let mut body = report();
                    body["message"] = json!("replay_route_lock refused: a change names every net (rules, layers or stack-up), so no copper is untouched: reroute_all");
                    return Ok(error_body(body));
                }
                untouched_plan(&lock, &t)
            }
            _ => {
                let mut body = report();
                body["error"] = json!(ToolErrorKind::HandlerError { reason: "fingerprint mismatch".into() });
                return Ok(error_body(body));
            }
        }
    };
    // What is on the board already: lock items present are kept; other
    // copper of a replayed net (or, for a whole replay, any in-scope copper
    // the lock does not hold) needs `replace`.
    let replayed_nets: BTreeSet<String> = plan.replay.keys().cloned().collect();
    let (present, foreign) = split_existing(&existing, &plan.replay, plan.full);
    // The lock items not on the board yet: the plan minus what is there.
    let missing: Vec<&CopperItem> = {
        let mut on_board: BTreeMap<(String, String), usize> = BTreeMap::new();
        for i in existing.iter().filter(|i| plan.replay.contains_key(&i.net)) {
            *on_board.entry((i.net.clone(), i.sha())).or_default() += 1;
        }
        plan.replay.values().flatten().filter(|i| !on_board.get_mut(&(i.net.clone(), i.sha())).is_some_and(|n| if *n > 0 { *n -= 1; true } else { false })).collect()
    };
    let foreign_nets: BTreeSet<String> = foreign.iter().map(|i| i.net.clone()).collect();
    let bound = replace && args["expect_foreign_sha"].as_str() == Some(foreign_sha(&foreign).as_str());
    if !foreign.is_empty() && !bound && mode != "check" {
        let why = if !replace {
            "Call again with replace: true and expect_foreign_sha (below) to rip exactly that copper (a checkpoint is taken), or restore the board to its pre-route state."
        } else if args["expect_foreign_sha"].is_null() {
            "replace needs expect_foreign_sha, the digest of the copper it may rip (below): replace never rips copper the caller has not seen."
        } else {
            "expect_foreign_sha does not match the copper on the board now (copper was added or removed since it was listed): nothing is ripped. The list below is the copper as it is now."
        };
        return Ok(error_body(json!({
            "message": format!("replay_route_lock refused: the board already has {} copper item(s) the lock does not hold on {} net(s) it would replay ({}). Nothing was written. {why}", foreign.len(), foreign_nets.len(), foreign_nets.iter().take(8).cloned().collect::<Vec<_>>().join(", ")),
            "error": ToolErrorKind::Conflict { paths: vec![file.display().to_string()] },
            "existing_copper": {"items": foreign.len(), "nets": foreign_nets, "lock_items_already_present": present},
            "would_rip": would_rip(&foreign),
        })));
    }
    if replace && foreign.is_empty() && args["expect_foreign_sha"].as_str().is_some_and(|s| s != foreign_sha(&foreign)) {
        return Ok(refuse("expect_foreign_sha", "replay_route_lock refused: expect_foreign_sha names copper that is no longer on the board; nothing to rip. Call again without replace.".into()));
    }
    let remove: BTreeSet<String> = if replace { foreign.iter().filter_map(|i| i.uuid.clone()).collect() } else { BTreeSet::new() };
    let candidate = edited_text(&before, &remove, &missing)?;
    if mode == "check" {
        return Ok(CallToolResult::json(&json!({
            "status": "would_replay",
            "replayed": false,
            "changed": false,
            "full": plan.full,
            "lock_fingerprint": lock.fingerprint.sha(),
            "board_fingerprint": now.sha(),
            "items_to_write": missing.len(),
            "items_already_present": present,
            "foreign_items": foreign.len(),
            "nets": replayed_nets.len(),
        })));
    }
    // The gate, offline first: no new DRC error, no net with more
    // unconnected items, and every replayed net at most as unconnected as
    // when the lock was saved.
    let cli = ctx.config.kicad_cli.clone();
    let t0 = std::time::Instant::now();
    let trial = crate::tools::pcb_routing::route_trial(&cli, &file, &before, &candidate, &[]).await?;
    let saved_unconnected: BTreeMap<String, u64> = lock.drc["unconnected_by_net"].as_object().map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_u64()?))).collect()).unwrap_or_default();
    let check_complete = |report: &crate::tools::cli::DrcReport| -> Vec<String> {
        let now = unconnected_by_net(report);
        now.iter()
            .filter(|(n, c)| replayed_nets.contains(*n) && !plan.to_route.contains(*n) && (**c as u64) > saved_unconnected.get(*n).copied().unwrap_or(0))
            .map(|(n, c)| format!("{n} {c} (lock: {})", saved_unconnected.get(n).copied().unwrap_or(0)))
            .collect()
    };
    let incomplete = check_complete(&trial.report);
    let errors_after = trial.report.violations.iter().filter(|v| v.severity == "error").count();
    let lock_errors = lock.drc["errors"].as_u64().unwrap_or(0) as usize;
    if !trial.passes() || !incomplete.is_empty() || (plan.full && errors_after > lock_errors) {
        return Ok(error_body(json!({
            "message": format!(
                "replay_route_lock refused: the replayed copper does not pass DRC ({}). Nothing was written.",
                if !trial.violations.is_empty() { format!("{} new error(s)", trial.violations.len()) } else if !incomplete.is_empty() { format!("replayed nets left more unconnected than in the lock: {}", incomplete.join(", ")) } else if !trial.nets_with_more_unconnected().is_empty() { format!("more unconnected items on {}", trial.nets_with_more_unconnected().into_iter().collect::<Vec<_>>().join(", ")) } else { format!("{errors_after} DRC errors where the lock had {lock_errors}") }
            ),
            "error": ToolErrorKind::HandlerError { reason: "replay DRC gate".into() },
            "drc_trial": trial.json(),
            "incomplete_nets": incomplete,
            "changed": false,
        })));
    }
    // Write: one KiCad commit, or the saved file.
    let mut created_live: Vec<String> = Vec::new();
    let checkpoint;
    let after_text;
    let undo;
    if basis == "saved_file" {
        if let Some(hold) = crate::tools::pcb_board::saved_file_hold(ctx, &file, "route lock replay").await? {
            return Ok(crate::tools::pcb_routing::saved_file_held_refusal("replay_route_lock", &file, hold));
        }
        checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-replay", "saved file")?;
        match konnect_sexp::writer::write_atomic_if_unchanged(&file, &before, &candidate) {
            Ok(()) => {}
            Err(konnect_sexp::SexpError::Conflict { .. }) => return Ok(CallToolResult::error_kind(ToolErrorKind::Conflict { paths: vec![file.display().to_string()] }, "replay_route_lock refused: the board file changed while the replay was checked; nothing was written")),
            Err(e) => return Err(e.into()),
        }
        undo = format!("written to the saved file (KiCad does not hold it): restore_checkpoint '{checkpoint}' puts the file back");
        after_text = match konnect_sexp::writer::read_consistent(&file).map_err(|e| e.to_string()).and_then(|t| fault(&file, "read_back").map_or(Ok(t), Err)) {
            Ok(t) => t,
            Err(e) => return Ok(after_commit_failure(ctx, &Committed { board: &board, file: &file, basis, checkpoint: &checkpoint, before: &before, candidate: &candidate, created: &[], removed_any: !remove.is_empty(), scope: &lock.scope }, "read_back", &format!("read back {}: {e}", file.display()), None, json!({})).await),
        };
    } else {
        if missing.iter().any(|i| !i.extra.is_empty()) {
            return Ok(refuse("board", "replay_route_lock refused: some lock items carry attributes KiCad's API does not set (extra); close the board in KiCad and replay into the saved file".into()));
        }
        checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-replay", "live")?;
        let remove_live: Vec<String> = remove.iter().cloned().collect();
        let add: Vec<CopperItem> = missing.iter().map(|i| (*i).clone()).collect();
        let before_live = before.clone();
        let committed = crate::tools::with_board_ipc_classified(ctx, &board, move |client, document| -> anyhow::Result<(Vec<String>, Result<String, String>)> {
            use konnect_ipc::gen::kiapi::common::types::LockedState;
            let now = client.save_document_to_string_in(document.clone())?;
            if now != before_live {
                anyhow::bail!("KiCad's board changed since it was checked; call replay_route_lock again");
            }
            let mut codes: BTreeMap<String, i32> = BTreeMap::new();
            let mut items = Vec::new();
            for i in &add {
                let code = match codes.get(&i.net) {
                    Some(c) => *c,
                    None => {
                        let c = client.resolve_net_code_in(document.clone(), &i.net)?;
                        codes.insert(i.net.clone(), c);
                        c
                    }
                };
                let locked = if i.locked { LockedState::LsLocked } else { LockedState::LsUnlocked } as i32;
                // The IPC builders take mm and round to the nearest nm
                // (`mm_to_nm`): n / 1e6 lands on the lock's exact nm.
                let mm = ipc_mm;
                let f = |o: Option<(i64, i64)>| o.map(|(x, y)| (mm(x), mm(y))).unwrap_or_default();
                let w = mm(i.width.unwrap_or(0));
                match i.kind.as_str() {
                    "via" => {
                        let (s, e, k) = crate::tools::pcb_routing::via_span(&i.layers[0], &i.layers[1], i.via_type.as_deref()).map_err(|e| anyhow::anyhow!(e))?;
                        let at = f(i.at);
                        let mut v = konnect_ipc::builders::build_via_span(&i.net, code, at.0, at.1, mm(i.drill.unwrap_or(0)), mm(i.size.unwrap_or(0)), s, e, k);
                        v.locked = locked;
                        items.push(konnect_ipc::builders::pack_any(&v, "kiapi.board.types.Via"));
                    }
                    "arc" => {
                        let (a, m, b) = (f(i.start), f(i.mid), f(i.end));
                        let mut t = konnect_ipc::builders::build_track_arc(&i.net, code, i.layer.as_deref().unwrap_or(""), w, a.0, a.1, m.0, m.1, b.0, b.1);
                        t.locked = locked;
                        items.push(konnect_ipc::builders::pack_any(&t, "kiapi.board.types.Arc"));
                    }
                    _ => {
                        let (a, b) = (f(i.start), f(i.end));
                        let mut t = konnect_ipc::builders::build_track(&i.net, code, i.layer.as_deref().unwrap_or(""), w, a.0, a.1, b.0, b.1);
                        t.locked = locked;
                        items.push(konnect_ipc::builders::pack_any(&t, "kiapi.board.types.Track"));
                    }
                }
            }
            let expected = items.len();
            let created = client.run_commit("Replay route lock", |client| {
                if !remove_live.is_empty() {
                    client.delete_items_in(document.clone(), remove_live.clone())?;
                }
                let created = client.create_items_in_returning(document.clone(), items)?;
                if created.len() != expected {
                    anyhow::bail!("KiCad created {} of {} items", created.len(), expected);
                }
                Ok(created)
            })?;
            // From here the commit is in KiCad: a failure is not a refusal.
            let ids = crate::tools::pcb_routing::created_route_item_ids(&created).unwrap_or_default();
            Ok((ids, client.save_document_to_string_in(document).map_err(|e| format!("{e:#}"))))
        })
        .await?;
        undo = format!("one KiCad undo step ('Replay route lock'), or restore_checkpoint '{checkpoint}'");
        after_text = match committed {
            Ok((ids, Ok(t))) => {
                created_live = ids;
                t
            }
            Ok((ids, Err(e))) => return Ok(after_commit_failure(ctx, &Committed { board: &board, file: &file, basis, checkpoint: &checkpoint, before: &before, candidate: &candidate, created: &ids, removed_any: !remove.is_empty(), scope: &lock.scope }, "read_back", &format!("read KiCad's board after the commit: {e}"), None, json!({})).await),
            // Pass 37 review L-R1: a push with no confirmed outcome is
            // unknown, never "nothing was committed".
            Err(failure @ konnect_ipc::IpcFailure::Uncertain(_)) => {
                let mut r = crate::tools::commit_outcome::body_of(&crate::tools::commit_outcome::live_failure_reply("replay_route_lock", "refused", &failure));
                r["checkpoint_before"] = json!(checkpoint);
                r["needs_action"] = json!([{"action": "inspect", "why": "KiCad may hold the replay: read the board (or look in KiCad) before replaying again; restore_checkpoint puts back the board before this call", "tool": "restore_checkpoint", "args": {"board": board, "checkpoint": checkpoint}}]);
                return Ok(error_body(r));
            }
            Err(failure) => return Ok(crate::tools::commit_outcome::with_outcome(CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: failure.message().to_string() }, format!("replay_route_lock refused: {}; nothing was committed", failure.message())), konnect_ipc::CommitOutcome::NotCommitted)),
        };
    }
    // Verify: the board's copper equals the lock, item for item, and (live)
    // KiCad's board passes the same gate.
    let done = Committed { board: &board, file: &file, basis, checkpoint: &checkpoint, before: &before, candidate: &candidate, created: &created_live, removed_any: !remove.is_empty(), scope: &lock.scope };
    let after_tree = match konnect_sexp::parse_sexp(&after_text).map_err(|e| e.to_string()).and_then(|t| fault(&file, "parse").map_or(Ok(t), Err)) {
        Ok(t) => t,
        Err(e) => return Ok(after_commit_failure(ctx, &done, "parse", &format!("parse the board after the replay: {e}"), Some(&after_text), json!({})).await),
    };
    let after_items: Vec<CopperItem> = copper_items(&after_tree).into_iter().filter(|i| in_scope(i, &lock.scope)).collect();
    let on_board = |net: &str| multiset(after_items.iter().filter(|i| i.net == net).map(CopperItem::sha));
    let mut mismatched: Vec<String> = Vec::new();
    for (net, items) in &plan.replay {
        let got = on_board(net);
        let want = multiset(items.iter().map(CopperItem::sha));
        let extra_ok = !plan.full && !replace;
        let ok = if extra_ok { want.iter().all(|(s, n)| got.get(s).copied().unwrap_or(0) >= *n) } else { got == want };
        if !ok {
            mismatched.push(net.clone());
        }
    }
    let board_copper_sha = copper_sha(after_items.iter());
    if plan.full && board_copper_sha != lock.copper_sha {
        mismatched.push("(whole board)".into());
    }
    let mut gate = Value::Null;
    let mut gate_fail: Option<String> = None;
    if basis == "live" {
        let report = match crate::tools::pcb_routing::drc_with_project_rules(&cli, &file, &after_text, true).await {
            Ok((r, _)) => r,
            Err(e) => return Ok(after_commit_failure(ctx, &done, "live_drc", &format!("DRC of KiCad's board after the commit: {e:#}"), Some(&after_text), json!({})).await),
        };
        let added = crate::tools::pcb_routing::new_drc_errors(&trial.baseline, &report).len();
        let regression = crate::tools::pcb_routing::unconnected_regression(&trial.baseline, &report);
        let inc = check_complete(&report);
        gate = json!({"new_drc_errors": added, "unconnected_after": report.unconnected_items.as_ref().map(Vec::len), "incomplete_nets": inc});
        if added > 0 || regression.is_some() || !inc.is_empty() {
            gate_fail = Some(format!("KiCad's board after the commit fails the gate ({gate})"));
        }
    }
    if let Some(f) = fault(&file, "verify") {
        mismatched.push(f);
    }
    if !mismatched.is_empty() || gate_fail.is_some() {
        let step = if gate_fail.is_some() { "live_drc_gate" } else { "verify" };
        let why = gate_fail.unwrap_or_else(|| format!("the copper on the board after the replay differs from the lock on {}", mismatched.iter().take(8).cloned().collect::<Vec<_>>().join(", ")));
        // A sample of the difference, per mismatched net: lock items not on
        // the board, board items not in the lock (what KiCad made of them).
        let mut differences = Vec::new();
        for net in mismatched.iter().filter(|n| plan.replay.contains_key(*n)).take(4) {
            let got: Vec<&CopperItem> = after_items.iter().filter(|i| &i.net == net).collect();
            let want = &plan.replay[net];
            let got_sha: BTreeSet<String> = got.iter().map(|i| i.sha()).collect();
            let want_sha: BTreeSet<String> = want.iter().map(CopperItem::sha).collect();
            differences.push(json!({
                "net": net,
                "lock_items": want.len(),
                "board_items": got.len(),
                "missing_on_board": want.iter().filter(|i| !got_sha.contains(&i.sha())).take(3).map(CopperItem::json).collect::<Vec<_>>(),
                "not_in_lock": got.iter().filter(|i| !want_sha.contains(&i.sha())).take(3).map(|i| i.json()).collect::<Vec<_>>(),
            }));
        }
        return Ok(after_commit_failure(ctx, &done, step, &why, Some(&after_text), json!({"differences": differences, "mismatched_nets": mismatched, "drc_gate": gate})).await);
    }
    let seconds = t0.elapsed().as_secs_f64();
    // The route log: a replay is its own event; the pre-check treats the
    // replayed nets as routed (see `PROTECTION` for what that covers).
    let after_sha = crate::tools::route_log::sha256_hex(&after_text);
    let open: Vec<String> = plan.to_route.iter().cloned().collect();
    let log_note = crate::tools::route_log::append(
        &file,
        crate::tools::route_log::Event {
            kind: "replay".into(),
            tool: Some("replay_route_lock".into()),
            board_sha256: Some(after_sha.clone()),
            before_sha256: Some(crate::tools::route_log::sha256_hex(&before)),
            nets: replayed_nets.iter().cloned().collect(),
            open_nets: open.clone(),
            checkpoint: Some(checkpoint.clone()),
            undo_entries: Some(1),
            undo_last_entry: Some("Replay route lock".into()),
            ..Default::default()
        },
    )
    .err()
    .map(|e| format!("the route log could not be written ({e:#})"));
    let errors = |r: &crate::tools::cli::DrcReport| r.violations.iter().filter(|v| v.severity == "error").count();
    let written: usize = missing.len();
    Ok(CallToolResult::json(&json!({
        "status": if plan.full { "replayed" } else { "replayed_untouched" },
        "replayed": true,
        "basis": basis,
        "lock": lock_path,
        "fingerprint": now.sha(),
        "fingerprint_matches": plan.full,
        "items_written": written,
        "items_already_present": present,
        "items_removed": remove.len(),
        "nets_replayed": replayed_nets.len(),
        "nets_to_route": open,
        "copper": {"lock_sha256": lock.copper_sha, "board_sha256": board_copper_sha, "verified": true, "how": if plan.full { "the board's copper in the lock's scope equals the lock item for item (geometry, width, layers, net, via size and drill, locked flag)" } else { "every replayed net's copper on the board holds its lock items, item for item" }},
        "drc": {"errors_before": errors(&trial.baseline), "errors_after": errors(&trial.report), "new_errors": trial.violations.len(), "unconnected_before": trial.unconnected_before, "unconnected_after": trial.unconnected_after, "live_gate": gate},
        "seconds": (seconds * 10.0).round() / 10.0,
        "checkpoint_before": checkpoint,
        "undo": undo,
        "route_log": log_note.unwrap_or_else(|| "replay logged: check_routability treats the replayed nets as routed".into()),
        "next_step": if plan.full {
            "refill_zones, then save_project: the board holds the locked copper; no routing step is needed (check_routability says so)"
        } else {
            "refill_zones, then route nets_to_route (fan-out for plane nets, then a grouped autoroute of the rest, following check_routability); see replayed_nets_protection for what keeps the replayed copper"
        },
        "replayed_nets_protection": PROTECTION,
    })))
}

/// What "protected" means for the nets of the replay in effect, as the
/// code does it (Pass 37 fix F4). Nothing else checks them: a tool not
/// named here (a hand edit, `route_net`, a fan-out) can change them.
pub(crate) const PROTECTION: &str = "while this replay is in effect (until the board goes back to a state before it, or a later rip-up or import changes a replayed net): check_routability treats the replayed nets as routed and never offers them for rip-up; apply_specctra_ses imports nothing on them unless the job's routing group (or its nets argument, for a whole-board job) names them, and reports session wires on them that match no copper as anomalies; tidy_routes leaves them alone unless include_replayed is true; rip_up_nets rips them when asked and says so (accepted_copper). Other tools do not check them.";

/// Tests: make a step after the write fail for one board file.
#[cfg(test)]
pub(crate) static FAULTS: std::sync::Mutex<BTreeMap<PathBuf, String>> = std::sync::Mutex::new(BTreeMap::new());

#[cfg(test)]
fn fault(file: &Path, step: &str) -> Option<String> {
    FAULTS.lock().unwrap().get(file).filter(|s| s.as_str() == step).map(|s| format!("injected fault at {s}"))
}

#[cfg(not(test))]
fn fault(_: &Path, _: &str) -> Option<String> {
    None
}

/// A replay whose write went through: what a later failure needs to roll
/// back and to say.
struct Committed<'a> {
    board: &'a Path,
    file: &'a Path,
    basis: &'a str,
    checkpoint: &'a str,
    before: &'a str,
    candidate: &'a str,
    /// Live: the KIIDs KiCad gave the replayed items.
    created: &'a [String],
    /// The replay ripped copper (`replace`).
    removed_any: bool,
    scope: &'a str,
}

/// Live rollback without a revert (Pass 37 fix F10): when the replay only
/// added copper, delete exactly the items it created in one more KiCad
/// commit and check that the board's copper is the copper before. KiCad's
/// undo history and any unsaved edits from before the replay stay. `None`
/// when that does not apply or does not give the copper before (the caller
/// then reverts from the checkpoint).
async fn delete_created(ctx: &ToolContext, c: &Committed<'_>) -> Option<(crate::tools::board_history::Recovery, String)> {
    if c.removed_any || c.created.is_empty() {
        return None;
    }
    let ids = c.created.to_vec();
    let text = crate::tools::with_board_ipc_classified(ctx, c.board, move |client, document| -> anyhow::Result<String> {
        client.run_commit("Roll back route lock replay", |client| client.delete_items_in(document.clone(), ids.clone()))?;
        client.save_document_to_string_in(document)
    })
    .await
    .ok()?
    .ok()?;
    let copper = |t: &str| konnect_sexp::parse_sexp(t).ok().map(|tree| copper_sha(copper_items(&tree).iter().filter(|i| in_scope(i, c.scope))));
    (copper(&text).is_some() && copper(&text) == copper(c.before)).then(|| {
        let r = crate::tools::board_history::Recovery {
            restored: true,
            summary: format!("the {} replayed item(s) were deleted in one more KiCad commit 'Roll back route lock replay'; the copper is as before, and KiCad's undo history and unsaved edits are kept", c.created.len()),
        };
        (r, crate::tools::route_log::sha256_hex(&text))
    })
}

/// A step after the write failed (`read_back`, `parse`, `verify`,
/// `live_drc`, `live_drc_gate`). The write is committed, so the reply never
/// says "refused": it names the step, rolls back where it can (live: the
/// checkpoint through KiCad; saved file: the old bytes, only if the file
/// still holds what the replay wrote), says whether it did, and logs the
/// outcome in the route log (a `tool` event, never a `replay`: no replay is
/// in effect) and the server log.
async fn after_commit_failure(ctx: &ToolContext, c: &Committed<'_>, step: &str, error: &str, after_text: Option<&str>, extra: Value) -> CallToolResult {
    let mut rolled_sha = Some(crate::tools::route_log::sha256_hex(c.before));
    // KiCad undo entries this call leaves: the replay's commit when it
    // stays, both commits after a delete rollback, none after a revert.
    let live_kept = c.basis == "live";
    let mut undo: (usize, Option<String>) = (0, None);
    let recovery = if c.basis == "live" {
        match delete_created(ctx, c).await {
            Some((r, sha)) => {
                rolled_sha = Some(sha);
                undo = (2, Some("Roll back route lock replay".to_string()));
                r
            }
            None => crate::tools::board_history::restore_for_recovery(ctx, c.board, c.checkpoint).await,
        }
    } else {
        match konnect_sexp::writer::write_atomic_if_unchanged(c.file, c.candidate, c.before) {
            Ok(()) => crate::tools::board_history::Recovery { restored: true, summary: "the saved file was put back".into() },
            Err(e) => crate::tools::board_history::Recovery { restored: false, summary: format!("the saved file was not put back ({e}): it may not hold what the replay wrote") },
        }
    };
    let state_sha = if recovery.restored { rolled_sha } else { after_text.map(crate::tools::route_log::sha256_hex) };
    let logged = crate::tools::route_log::append(
        c.file,
        crate::tools::route_log::Event {
            kind: "tool".into(),
            tool: Some("replay_route_lock".into()),
            board_sha256: state_sha,
            before_sha256: Some(crate::tools::route_log::sha256_hex(c.before)),
            checkpoint: Some(c.checkpoint.to_string()),
            undo_entries: Some(if live_kept && !recovery.restored { 1 } else { undo.0 }),
            undo_last_entry: if live_kept && !recovery.restored { Some("Replay route lock".to_string()) } else { undo.1.clone() },
            ..Default::default()
        },
    );
    tracing::warn!(board = %c.file.display(), step, error, rolled_back = recovery.restored, "replay_route_lock: a step after the committed write failed");
    let mut body = json!({
        "message": format!(
            "replay_route_lock wrote the board ({}), then the step '{step}' failed: {error}. {} {}",
            if c.basis == "live" { "one KiCad commit 'Replay route lock'" } else { "the saved file" },
            if recovery.restored { format!("Rolled back: {}.", recovery.summary) } else { format!("NOT rolled back: {}. The board may hold the replayed copper; call restore_checkpoint '{}' before anything else.", recovery.summary, c.checkpoint) },
            if logged.is_ok() { "Logged in the route log." } else { "The route log could not be written." },
        ),
        "error": ToolErrorKind::FailedAfterCommit {
            operation: "replay_route_lock".into(),
            failed_step: step.to_string(),
            commit_outcome: if recovery.restored { konnect_ipc::CommitOutcome::NotCommitted } else { konnect_ipc::CommitOutcome::Committed },
            retry_safe: false,
            reason: format!("{step} failed after the write: {error}"),
        },
        "commit_outcome": if recovery.restored { konnect_ipc::CommitOutcome::NotCommitted } else { konnect_ipc::CommitOutcome::Committed },
        "committed": !recovery.restored,
        "failed_step": step,
        "rolled_back": recovery.restored,
        "recovery": recovery.summary,
        "checkpoint_before": c.checkpoint,
        "replayed": false,
        "needs_action": if recovery.restored { Value::Null } else { json!([{"action": "restore_checkpoint", "tool": "restore_checkpoint", "args": {"board": c.board, "checkpoint": c.checkpoint}}]) },
    });
    if let (Value::Object(m), Value::Object(e)) = (&mut body, extra) {
        m.extend(e);
    }
    error_body(body)
}

// ─── Tools ───────────────────────────────────────────────────────────────────

/// The mm value the IPC builders (which round, `mm_to_nm`) turn into
/// exactly `n` nm.
pub(crate) fn ipc_mm(n: i64) -> f64 {
    n as f64 / 1e6
}

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "save_route_lock",
            "Record the accepted copper of a board in <board>.routelock.json beside it, so a rebuild \
             replays the copper that was reviewed (call it once the copper is accepted: DRC clean, \
             checks passed). The lock holds a canonical pre-route fingerprint in parts (footprints \
             with pads and nets, outline, keep-outs, zone outlines without fills, copper graphics, \
             layers, stack-up, rules: .kicad_dru, net classes and assignments, Board Setup; nets; \
             locked copper outside the lock; caller-declared inputs), independent of KIIDs, item \
             order, formatting and zone fills; plus every track, arc and via of the scope per net \
             (geometry, width, layer, net, via size, drill and span, locked flag), sorted; the DRC \
             summary; and provenance (date, Konnect commit, route-log jobs with seeds and hashes, \
             note). scope 'all' (default): every copper item, hand routes included, so a rebuild \
             skips the hand-route steps; declare the build's hand-route tables as inputs (a digest \
             each, with their nets) so a change to them is a changed part. scope 'unlocked': only \
             unlocked copper; locked copper becomes a fingerprint part. Refuses a board with DRC \
             errors or unconnected items unless accept_drc_findings. Read-only on the board.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb" },
                    "scope": { "type": "string", "enum": ["all", "unlocked"], "default": "all", "description": "all: every track, arc and via (hand routes too); unlocked: only unlocked copper, locked copper goes in the fingerprint" },
                    "inputs": { "type": "array", "description": "Things that shape the copper but are not on the board (e.g. the build's hand-route tables): a digest each; a replay compares them", "items": { "type": "object", "properties": { "name": { "type": "string" }, "digest": { "type": "string" }, "nets": { "type": "array", "items": { "type": "string" }, "description": "Nets the input routes (omit: every net)" } }, "required": ["name", "digest"] } },
                    "note": { "type": "string", "description": "Who or what accepted the copper, and why" },
                    "route_seconds": { "type": "number", "minimum": 0, "description": "What routing these nets cost (s), for the cost estimates of a later mismatch" },
                    "accept_drc_findings": { "type": "boolean", "default": false, "description": "Save although DRC finds errors or unconnected items (they are recorded; a replay must not exceed them)" },
                    "output": { "type": "string", "description": "Lock path (default <board dir>/<board stem>.routelock.json)" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_save(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LivePreferredWithFallback),
        tool!(
            "replay_route_lock",
            "Replay a route lock (save_route_lock) onto a rebuilt board. Same fingerprint: writes all \
             the locked copper in one gated step (live: one KiCad undo step; KiCad closed: the saved \
             file, after a checkpoint), DRC-checks it (no new error, no net with more unconnected \
             items, every replayed net at most as unconnected as at save), verifies the board's \
             copper equals the lock item for item, logs a 'replay' route-log event (check_routability \
             then treats the replayed nets as routed and never rips them), and reports 'replayed'. A \
             failed check rolls back. Different fingerprint: changes nothing; returns the changed \
             parts and items, the nets they touch (rule and distance stated: a changed item naming \
             the net, or within the board's largest clearance of its lock copper or pads; pour nets \
             per copper island), and options with costs: replay_untouched (apply_args) and \
             reroute_all. The caller chooses; mode 'replay_untouched' with expect_fingerprint \
             applies the first. Copper already on the board that the lock does not hold: refused \
             unless replace: true (rips it first; checkpointed). mode 'check': report only.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb" },
                    "lock": { "type": "string", "description": "Lock path (default <board dir>/<board stem>.routelock.json)" },
                    "mode": { "type": "string", "enum": ["replay", "replay_untouched", "check"], "default": "replay", "description": "replay: only when the fingerprint matches; replay_untouched: the untouched nets of a mismatch (needs expect_fingerprint); check: report, never write" },
                    "expect_fingerprint": { "type": "string", "description": "For replay_untouched: the board_fingerprint of the mismatch report being applied (refused if the board changed since)" },
                    "inputs": { "type": "array", "description": "The same inputs as at save (compared as a fingerprint part)", "items": { "type": "object", "properties": { "name": { "type": "string" }, "digest": { "type": "string" }, "nets": { "type": "array", "items": { "type": "string" } } }, "required": ["name", "digest"] } },
                    "replace": { "type": "boolean", "default": false, "description": "Rip copper the lock does not hold on the nets being replayed (whole replay: any copper in the lock's scope) before writing; checkpointed. Needs expect_foreign_sha" },
                    "expect_foreign_sha": { "type": "string", "description": "With replace: the would_rip.foreign_sha of the report or refusal that listed the copper to rip; copper added or removed since then makes the call refuse" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_replay(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LivePreferredWithFallback),
    ]
}

#[cfg(test)]
#[path = "route_lock_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "route_lock_review_tests.rs"]
mod review;
