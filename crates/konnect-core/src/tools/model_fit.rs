//! Truthful 3D models (Pass 36): `check_model_fit` (read-only numbers per
//! footprint), `fetch_lcsc_model` (an LCSC/EasyEDA STEP with its pin-matched
//! offset, applied only when it fits) and `render_board_3d` (kicad-cli's 3D
//! render with the fit verdicts beside it).

use crate::mcp::protocol::{CallToolResult, ToolContent};
use crate::model3d::easyeda;
use crate::model3d::fit::{self, FitReport, FootprintGeometry, Pad, PadKind, PadShape, Placement, Rect, Side};
use crate::model3d::step::{self, Shape};
use crate::tool;
use crate::tools::{get_path, invalid_arg, BoardAccess, ToolContext, ToolDef};
use anyhow::{bail, Context, Result};
use konnect_sexp::SexpNode;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The sidecar that declares where a model file came from.
pub(crate) const SIDECAR_SUFFIX: &str = ".provenance.json";
pub(crate) const SIDECAR_SCHEMA: &str = "konnect.model_provenance/1";

fn model_vars_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": { "type": "string" },
        "description": "Path variables for model paths, e.g. {\"KICAD10_3DMODEL_DIR\": \"/path/to/3dmodels\"}. They win over the environment, KiCad's path settings and the installed library. ${KIPRJMOD} is always the board's folder."
    })
}

pub(crate) fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "check_model_fit",
            "Read-only: does each footprint's 3D model sit where the footprint says the part is, and \
             is it the part's own model? Per footprint: the model path and whether it resolves; its \
             source (library, project, fetched or stand_in), declared by a '<model file>.provenance.json' \
             sidecar (schema konnect.model_provenance/1, with the file's sha256) or by lying in \
             KiCad's installed library, never guessed from names; the model's pins (geometry below \
             the seating plane, contact faces at it) against the pads: residuals, how far each pin's \
             section passes its drill wall and each terminal its land, and the mean pad - pin shift; \
             and the body's bounding box against the fab outline and courtyard, per side in mm. \
             Rotation and back-side flip follow KiCad's own 3D transform. Verdicts, worst first: \
             missing, unreadable, fail, stand_in (declared another part's model), undeclared (fits, \
             but no sidecar or a stale one: identity unknown), unsupported (no STEP to check), \
             no_model, pass. 'truthful' = pass with a declared source that is not a stand-in; \
             every other verdict is untruthful, and all_models_truthful is false while any is. \
             Not checked: pin 1 and polarity on a symmetric pad pattern (a 180-degree LED fits the \
             same lands), and a body_only row (one underside face over several pads) checks only \
             the outline. STEP (AP214/AP203) is read; a .wrl is checked through the .step beside it.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb" },
                    "references": { "type": "array", "items": { "type": "string" }, "description": "Only these footprints (default: all)" },
                    "model_vars": model_vars_schema(),
                    "detail": { "type": "string", "enum": ["problems", "full"], "default": "problems", "description": "'problems' (default): a row for every footprint that is not truthful, and only the references of the rest; 'full': a row for every footprint" },
                    "board_source": crate::tools::board_source::board_source_schema()
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_check_model_fit(args, ctx).await }
        ),
        tool!(
            "fetch_lcsc_model",
            "Fetch the real 3D model (STEP) of a footprint's part from LCSC/EasyEDA, compute the \
             rotation and offset that put its pins on the footprint's pads, and apply it when the \
             fit passes. The LCSC number comes from 'lcsc' or the footprint's LCSC field. The STEP \
             and its provenance sidecar (C#, model uuid, URLs, date, sha256) go into 'models_dir' \
             (default '<board folder>/3dmodels/lcsc', written as ${KIPRJMOD}/…); the KiCad library \
             is never written. A second call with the file and sidecar in place uses them without \
             the network (sha256-checked). 'apply': 'dry_run' (default) downloads into models_dir \
             but leaves the board unchanged; 'apply' \
             replaces the footprint's model entry live in KiCad (one undo step) or in the saved file \
             when KiCad does not hold the board, and only when the fit passes and the rotation is \
             decided (a tie between rotations the model is not symmetric under needs a hint or \
             'rotation_z'); the board is checked again afterwards. Licence: EasyEDA's models are \
             theirs (attribution required, no redistribution granted): the reply and sidecar carry \
             the terms; commit the sidecar, not the .step ('3dmodels/lcsc/*.step' in .gitignore).",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "reference": { "type": "string", "description": "Footprint reference, e.g. J1" },
                    "lcsc": { "type": "string", "description": "LCSC part number (C followed by digits); default: the footprint's LCSC field" },
                    "apply": { "type": "string", "enum": ["dry_run", "apply"], "default": "dry_run" },
                    "models_dir": { "type": "string", "description": "Where to store the STEP and its sidecar (absolute). Default <board folder>/3dmodels/lcsc." },
                    "model_index": { "type": "integer", "minimum": 0, "default": 0, "description": "Which model entry of the footprint to replace (appended when the footprint has none)" },
                    "refresh": { "type": "boolean", "default": false, "description": "Download again even when a cached copy is in place. Other footprints drawing the same file are solved again and reported in 'shared_with' (not changed)." },
                    "rotation_z": { "type": "number", "enum": [0, 90, 180, 270], "description": "The model's rotation about z, from the part's drawing (pin 1). Needed when rotations tie on a symmetric pad pattern, the model's shape differs between them and EasyEDA's record does not decide (the call refuses with 'ambiguous_rotation' and names the candidates)." },
                    "model_vars": model_vars_schema()
                },
                "required": ["board", "reference"]
            }),
            |args, ctx| async move { handle_fetch_lcsc_model(args, ctx).await }
        )
        .with_board_access(BoardAccess::ApplyModeDependent),
    ]
}

// ─── Board reading ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct ModelEntry {
    pub index: usize,
    pub path: String,
    pub placement: Placement,
    pub hidden: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct FootprintInfo {
    pub reference: String,
    pub lib_id: String,
    pub at: (f64, f64),
    pub rotation: f64,
    pub lcsc: Option<String>,
    pub geometry: FootprintGeometry,
    pub models: Vec<ModelEntry>,
}

fn xyz(node: Option<&SexpNode>) -> Option<[f64; 3]> {
    let x = node?.find("xyz")?;
    Some([x.get_f64(1)?, x.get_f64(2)?, x.get_f64(3)?])
}

fn point(node: &SexpNode, tag: &str) -> Option<(f64, f64)> {
    let p = node.find(tag)?;
    Some((p.get_f64(1)?, p.get_f64(2)?))
}

/// Local bbox of the footprint graphics on one layer (centre lines).
fn layer_bbox(fp: &SexpNode, layer: &str) -> Option<Rect> {
    let mut pts: Vec<(f64, f64)> = Vec::new();
    for child in fp.children().unwrap_or(&[]) {
        let Some(head) = child.head() else { continue };
        if !matches!(head, "fp_line" | "fp_rect" | "fp_circle" | "fp_arc" | "fp_poly") {
            continue;
        }
        if child.find_str("layer") != Some(layer) {
            continue;
        }
        match head {
            "fp_line" | "fp_rect" => {
                pts.extend(point(child, "start"));
                pts.extend(point(child, "end"));
            }
            "fp_arc" => {
                if let (Some(s), Some(m), Some(e)) = (point(child, "start"), point(child, "mid"), point(child, "end")) {
                    let (x0, y0, x1, y1) = konnect_sexp::geometry::arc_bbox(s, m, e);
                    pts.push((x0, y0));
                    pts.push((x1, y1));
                }
            }
            "fp_circle" => {
                if let (Some(c), Some(e)) = (point(child, "center"), point(child, "end")) {
                    let r = (e.0 - c.0).hypot(e.1 - c.1);
                    pts.push((c.0 - r, c.1 - r));
                    pts.push((c.0 + r, c.1 + r));
                }
            }
            _ => {
                if let Some(list) = child.find("pts") {
                    for xy in list.find_all("xy") {
                        if let (Some(x), Some(y)) = (xy.get_f64(1), xy.get_f64(2)) {
                            pts.push((x, y));
                        }
                    }
                }
            }
        }
    }
    let first = *pts.first()?;
    Some(pts.iter().fold(Rect { x0: first.0, y0: first.1, x1: first.0, y1: first.1 }, |r, &(x, y)| Rect {
        x0: r.x0.min(x),
        y0: r.y0.min(y),
        x1: r.x1.max(x),
        y1: r.y1.max(y),
    }))
}

fn property(fp: &SexpNode, name: &str) -> Option<String> {
    fp.find_all("property")
        .into_iter()
        .find(|p| p.get(1).and_then(SexpNode::as_str) == Some(name))
        .and_then(|p| p.get(2).and_then(SexpNode::as_str))
        .map(str::to_string)
}

// Review E-L3: one list of LCSC field names, shared with assign_lcsc_parts.
use crate::tools::lcsc_assign::LCSC_FIELDS;

pub(crate) fn read_footprint(fp: &SexpNode) -> Option<FootprintInfo> {
    let lib_id = fp.get(1).and_then(SexpNode::as_str).unwrap_or_default().to_string();
    let at = fp.find("at")?;
    let (x, y) = (at.get_f64(1)?, at.get_f64(2)?);
    let rotation = at.get_f64(3).unwrap_or(0.0);
    let side = match fp.find_str("layer")? {
        "F.Cu" => Side::Front,
        "B.Cu" => Side::Back,
        _ => return None,
    };
    let reference = property(fp, "Reference").or_else(|| {
        fp.find_all("fp_text")
            .into_iter()
            .find(|t| t.get(1).and_then(SexpNode::as_str) == Some("reference"))
            .and_then(|t| t.get(2).and_then(SexpNode::as_str))
            .map(str::to_string)
    })?;
    let lcsc = LCSC_FIELDS.iter().find_map(|f| property(fp, f)).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let mut pads = Vec::new();
    for p in fp.find_all("pad") {
        let number = p.get(1).and_then(SexpNode::as_str).unwrap_or_default().to_string();
        let kind = match p.get(2).and_then(SexpNode::as_str) {
            Some("smd") => PadKind::Smd,
            Some("thru_hole") => PadKind::Thru,
            Some("np_thru_hole") => PadKind::Npth,
            Some("connect") => PadKind::Connect,
            _ => continue,
        };
        let shape = match p.get(3).and_then(SexpNode::as_str) {
            Some("circle") => PadShape::Circle,
            Some("rect") => PadShape::Rect,
            Some("oval") => PadShape::Oval,
            Some("roundrect") => PadShape::RoundRect,
            _ => PadShape::Other,
        };
        let Some(pat) = p.find("at") else { continue };
        let (Some(px), Some(py)) = (pat.get_f64(1), pat.get_f64(2)) else { continue };
        let angle = pat.get_f64(3).unwrap_or(0.0) - rotation;
        let Some(size) = p.find("size").and_then(|s| Some((s.get_f64(1)?, s.get_f64(2)?))) else { continue };
        let drill = p.find("drill").and_then(|d| {
            let vals: Vec<&SexpNode> = d.children()?.iter().skip(1).filter(|n| n.children().is_none()).collect();
            let oval = vals.first().and_then(|n| n.as_str()) == Some("oval");
            let nums: Vec<f64> = vals.iter().filter_map(|n| n.as_str()?.parse().ok()).collect();
            match (oval, nums.as_slice()) {
                (_, [w, h, ..]) => Some((*w, *h)),
                (_, [d]) => Some((*d, *d)),
                _ => None,
            }
        });
        // A contact's land: any copper for a drilled pad; for a surface pad
        // only the footprint's own outer copper (`F.Cu` front, `B.Cu` as
        // stored for a flipped one). A `_ThermalVias` footprint's heatsink
        // pad on the far side is not a land (re-check RM1).
        let own = match side {
            Side::Front => "F.Cu",
            Side::Back => "B.Cu",
        };
        let drilled = matches!(kind, PadKind::Thru | PadKind::Npth);
        let copper = p
            .find("layers")
            .and_then(SexpNode::children)
            .map(|ls| {
                ls.iter().skip(1).filter_map(SexpNode::as_str).any(|l| {
                    if drilled {
                        l.ends_with(".Cu")
                    } else {
                        l == own || l == "*.Cu" || l == "F&B.Cu"
                    }
                })
            })
            .unwrap_or(false);
        pads.push(Pad { number, kind, shape, at: (px, py), angle_deg: angle, size, drill, copper });
    }
    let (fab, crt) = match side {
        Side::Front => ("F.Fab", "F.CrtYd"),
        Side::Back => ("B.Fab", "B.CrtYd"),
    };
    let geometry = FootprintGeometry { side, pads, fab: layer_bbox(fp, fab), courtyard: layer_bbox(fp, crt) };
    let mut models = Vec::new();
    for (index, m) in fp.find_all("model").into_iter().enumerate() {
        let path = m.get(1).and_then(SexpNode::as_str).unwrap_or_default().to_string();
        let offset = xyz(m.find("offset")).or_else(|| xyz(m.find("at")).map(|v| [v[0] * 25.4, v[1] * 25.4, v[2] * 25.4])).unwrap_or([0.0; 3]);
        let scale = xyz(m.find("scale")).unwrap_or([1.0; 3]);
        let rotation_deg = xyz(m.find("rotate")).unwrap_or([0.0; 3]);
        let hidden = m.children().unwrap_or(&[]).iter().any(|c| {
            c.as_str() == Some("hide") || (c.head() == Some("hide") && c.get(1).and_then(SexpNode::as_str) != Some("no"))
        });
        models.push(ModelEntry { index, path, placement: Placement { offset, rotation_deg, scale }, hidden });
    }
    Some(FootprintInfo { reference, lib_id, at: (x, y), rotation, lcsc, geometry, models })
}

pub(crate) fn read_footprints(tree: &SexpNode) -> Vec<FootprintInfo> {
    konnect_sexp::board::footprints(tree).into_iter().filter_map(read_footprint).collect()
}

// ─── Model paths and sources ────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub path: Option<PathBuf>,
    pub via: String,
    /// The file whose geometry is read (a .wrl's sibling .step).
    pub geometry: Option<PathBuf>,
    pub geometry_note: Option<String>,
    pub format: &'static str,
}

fn format_of(p: &str) -> &'static str {
    let l = p.to_ascii_lowercase();
    if l.ends_with(".step") || l.ends_with(".stp") {
        "step"
    } else if l.ends_with(".wrl") {
        "wrl"
    } else if l.ends_with(".stpz") {
        "stpz"
    } else {
        "other"
    }
}

/// Resolve a model path as KiCad would, given extra variables.
pub(crate) fn resolve_model(written: &str, board_dir: &Path, vars: &BTreeMap<String, String>) -> Resolved {
    let format = format_of(written);
    let expand = |var: &str, tail: &str| -> Option<(PathBuf, String)> {
        let tail = tail.trim_start_matches(['/', '\\']);
        if let Some(v) = vars.get(var) {
            return Some((PathBuf::from(v).join(tail), format!("model_vars.{var}")));
        }
        if var == "KIPRJMOD" {
            return Some((board_dir.join(tail), "${KIPRJMOD} = the board's folder".into()));
        }
        if let Some(v) = std::env::var_os(var) {
            let p = PathBuf::from(v).join(tail);
            if p.exists() {
                return Some((p, format!("environment {var}")));
            }
        }
        if let Some(v) = crate::tools::library::kicad_user_path_vars().get(var) {
            let p = PathBuf::from(v).join(tail);
            if p.exists() {
                return Some((p, format!("KiCad path setting {var}")));
            }
        }
        if var.ends_with("_3DMODEL_DIR") {
            for base in crate::tools::find_kicad_library_dirs("3dmodels") {
                let p = base.join(tail);
                if p.exists() {
                    return Some((p, format!("installed KiCad 3D library ({var})")));
                }
            }
        }
        None
    };
    let (path, via) = if let Some(rest) = written.strip_prefix("${") {
        match rest.find('}') {
            Some(close) => match expand(&rest[..close], &rest[close + 1..]) {
                Some((p, via)) => (Some(p), via),
                None => (None, format!("${{{}}} is not set (pass it in model_vars)", &rest[..close])),
            },
            None => (None, "unterminated ${…}".into()),
        }
    } else if written.is_empty() {
        (None, "empty path".into())
    } else {
        let p = PathBuf::from(written);
        if p.is_absolute() {
            (Some(p), "absolute".into())
        } else {
            (Some(board_dir.join(p)), "relative to the board's folder".into())
        }
    };
    let path = path.filter(|p| p.is_file());
    let (geometry, geometry_note) = match (&path, format) {
        (Some(p), "step") => (Some(p.clone()), None),
        (Some(p), "wrl") => {
            let sib = ["step", "stp", "STEP", "STP"].iter().map(|e| p.with_extension(e)).find(|s| s.is_file());
            match sib {
                Some(s) => (Some(s.clone()), Some(format!("VRML has no B-rep faces: the geometry is read from {} beside it", s.display()))),
                None => (None, Some("VRML without a .step beside it: not checked".into())),
            }
        }
        (Some(_), other) => (None, Some(format!("format '{other}' is not read"))),
        (None, _) => (None, None),
    };
    Resolved { path, via, geometry, geometry_note, format }
}

pub(crate) fn sha256_file(p: &Path) -> Result<String> {
    let bytes = std::fs::read(p).with_context(|| format!("read {}", p.display()))?;
    Ok(sha256_hex(&bytes))
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

pub(crate) fn sidecar_path(model: &Path) -> PathBuf {
    let mut s = model.as_os_str().to_os_string();
    s.push(SIDECAR_SUFFIX);
    PathBuf::from(s)
}

/// Where a model came from: its sidecar's declaration, or where it lies.
///
/// `declared` is true only for a sidecar whose sha256 (when recorded)
/// matches the file, or for a file inside KiCad's installed library. A model
/// with no sidecar, an unreadable sidecar or a stale one (the file changed
/// since the sidecar was written) is `undeclared`: its geometry can fit, but
/// whether it is the real part is not known (Pass 36 fix round, M2 and L2).
pub(crate) fn model_source(model: &Path, board_dir: &Path) -> Value {
    let side = sidecar_path(model);
    let _ = board_dir;
    if let Ok(text) = std::fs::read_to_string(&side) {
        return match serde_json::from_str::<Value>(&text) {
            Ok(v) => {
                let claimed = v["source"].as_str().unwrap_or("");
                let valid = matches!(claimed, "library" | "project" | "fetched" | "stand_in");
                let mut out = json!({ "kind": if valid { claimed } else { "undeclared" }, "declared": valid, "sidecar": side });
                if !valid {
                    out["sidecar_error"] = json!(format!("\"source\" must be one of library, project, fetched, stand_in (found {:?})", v["source"]));
                }
                for k in ["stand_in_for", "actually", "lcsc", "manufacturer_part", "easyeda_uuid", "fetched_at", "origin", "license", "note"] {
                    if !v[k].is_null() {
                        out[k] = v[k].clone();
                    }
                }
                match v["sha256"].as_str() {
                    Some(want) => {
                        let ok = sha256_file(model).map(|h| h.eq_ignore_ascii_case(want)).unwrap_or(false);
                        out["sha256_matches"] = json!(ok);
                        if !ok && valid {
                            out["kind"] = json!("undeclared");
                            out["declared"] = json!(false);
                            out["stale_provenance"] = json!(true);
                            out["claimed"] = json!(claimed);
                            out["basis"] = json!("the sidecar's sha256 does not match the file: the model changed after it was declared, so the declaration no longer applies");
                        }
                    }
                    None => {
                        out["sha256_matches"] = Value::Null;
                        out["basis"] = json!("the sidecar records no sha256, so it is trusted as written");
                    }
                }
                out
            }
            Err(e) => json!({ "kind": "undeclared", "declared": false, "sidecar": side, "sidecar_error": e.to_string() }),
        };
    }
    let in_install = crate::kicad_install::share_roots().iter().any(|r| model.starts_with(r));
    if in_install {
        json!({ "kind": "library", "declared": true, "basis": "inside KiCad's installed library" })
    } else {
        json!({ "kind": "undeclared", "declared": false, "basis": format!("no {} beside the model: whether it is the real part, a stand-in or a fetched copy is not declared", side.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()) })
    }
}

// ─── The fit table ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Verdict {
    Missing,
    Unreadable,
    Fail,
    StandIn,
    Undeclared,
    Unsupported,
    NoModel,
    Pass,
}

impl Verdict {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Verdict::Missing => "missing",
            Verdict::Unreadable => "unreadable",
            Verdict::Fail => "fail",
            Verdict::StandIn => "stand_in",
            Verdict::Undeclared => "undeclared",
            Verdict::Unsupported => "unsupported",
            Verdict::NoModel => "no_model",
            Verdict::Pass => "pass",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub reference: String,
    pub verdict: Verdict,
    pub truthful: bool,
    pub severity: (usize, usize, f64),
    pub json: Value,
}

pub(crate) type ShapeCache = HashMap<PathBuf, std::result::Result<Arc<Shape>, String>>;

pub(crate) fn load_shape(cache: &mut ShapeCache, p: &Path) -> std::result::Result<Arc<Shape>, String> {
    cache
        .entry(p.to_path_buf())
        .or_insert_with(|| {
            let bytes = std::fs::read(p).map_err(|e| format!("read {}: {e}", p.display()))?;
            let text = String::from_utf8_lossy(&bytes);
            step::read_shape_guarded(&text).map(Arc::new).map_err(|e| format!("{e:#}"))
        })
        .clone()
}

pub(crate) fn report_json(r: &FitReport) -> Value {
    let worst: Vec<Value> = r.matched.iter().take(5).map(|m| json!({"pad": m.pad, "residual_mm": m.residual_mm, "pad_at": [m.pad_at.0, m.pad_at.1], "pin_at": [m.contact_at.0, m.contact_at.1], "outline_past_land_mm": m.excess_mm})).collect();
    let past = |through: bool| r.matched.iter().filter(|m| m.through == through).map(|m| m.excess_mm).fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.max(x))));
    let mut warnings: Vec<String> = Vec::new();
    if let Some(s) = r.systematic_shift {
        let d = s.0.hypot(s.1);
        if r.symmetric_shift.is_none() && d > fit::SYMMETRIC_SHIFT_MAX_MM && r.matched.iter().all(|m| !m.through) {
            warnings.push(format!("mean pad - pin offset is {d:.3} mm; this land pattern is not point-symmetric, so a toe/heel imbalance can explain it (not a failure); compare with the part's drawing"));
        }
    }
    json!({
        "pins": {
            "geometry": r.pin_geometry,
            "contacts_found": r.contacts,
            "matched_pads": r.matched.len(),
            "max_residual_mm": r.max_residual(),
            "mean_residual_mm": r.mean_residual().map(fit::r4),
            "systematic_shift_mm": r.systematic_shift.map(|s| json!({"x": s.0, "y": s.1})),
            "symmetric_shift_mm": r.symmetric_shift.map(|s| json!({"x": s.0, "y": s.1})),
            "max_pin_past_drill_wall_mm": past(true),
            "max_terminal_past_land_mm": past(false),
            "worst": worst,
            "unmatched_pads": r.unmatched_pads,
            "unmatched_through_pins": r.unmatched_through.iter().map(|p| [p.0, p.1]).collect::<Vec<_>>(),
            "surface_contacts_on_no_pad": r.unmatched_surface,
        },
        "body": {
            "bbox_local_mm": [r.body.x0, r.body.y0, r.body.x1, r.body.y1],
            "z_range_mm": [r.z_range.0, r.z_range.1],
            "seat_z_mm": r.seat_z,
            "vs_fab_mm": r.vs_fab,
            "vs_courtyard_mm": r.vs_courtyard,
        },
        "reasons": r.reasons,
        "warnings": warnings,
    })
}

fn placement_json(p: &Placement) -> Value {
    json!({
        "offset_mm": {"x": p.offset[0], "y": p.offset[1], "z": p.offset[2]},
        "rotation_degrees": {"x": p.rotation_deg[0], "y": p.rotation_deg[1], "z": p.rotation_deg[2]},
        "scale": {"x": p.scale[0], "y": p.scale[1], "z": p.scale[2]},
    })
}

/// Rows for every footprint (or the named ones).
pub(crate) fn fit_rows(
    footprints: &[FootprintInfo],
    board_dir: &Path,
    vars: &BTreeMap<String, String>,
    only: Option<&[String]>,
    cache: &mut ShapeCache,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for fp in footprints {
        if let Some(only) = only {
            if !only.iter().any(|r| *r == fp.reference) {
                continue;
            }
        }
        let base = json!({
            "reference": fp.reference,
            "footprint": fp.lib_id,
            "side": if fp.geometry.side == Side::Front { "front" } else { "back" },
            "at_mm": [fp.at.0, fp.at.1],
            "rotation_deg": fp.rotation,
            "lcsc": fp.lcsc,
        });
        let visible: Vec<&ModelEntry> = fp.models.iter().filter(|m| !m.hidden).collect();
        if visible.is_empty() {
            let mut j = base.clone();
            j["verdict"] = json!("no_model");
            j["truthful"] = json!(false);
            j["note"] = json!(if fp.models.is_empty() { "the footprint names no 3D model: renders show nothing here" } else { "every model entry is hidden" });
            if fp.geometry.pads.iter().any(|p| p.copper && !p.number.is_empty()) {
                if let Some(c) = &fp.lcsc {
                    j["next_step"] = json!({"tool": "fetch_lcsc_model", "args": {"reference": fp.reference, "lcsc": c}});
                }
            }
            rows.push(Row { reference: fp.reference.clone(), verdict: Verdict::NoModel, truthful: false, severity: (0, 0, 0.0), json: j });
            continue;
        }
        for m in visible {
            let mut j = base.clone();
            let res = resolve_model(&m.path, board_dir, vars);
            j["model"] = json!({
                "index": m.index,
                "path": m.path,
                "resolved": res.path,
                "resolved_via": res.via,
                "format": res.format,
                "placement": placement_json(&m.placement),
            });
            if let Some(n) = &res.geometry_note {
                j["model"]["geometry_note"] = json!(n);
            }
            let (verdict, truthful, severity) = match (&res.path, &res.geometry) {
                (None, _) => {
                    j["reasons"] = json!([format!("model file not found ({})", res.via)]);
                    (Verdict::Missing, false, (usize::MAX, 0, 0.0))
                }
                (Some(p), None) => {
                    j["source"] = model_source(p, board_dir);
                    (Verdict::Unsupported, false, (0, 0, 0.0))
                }
                (Some(p), Some(g)) => {
                    let source = model_source(p, board_dir);
                    let stand_in = source["kind"] == "stand_in";
                    let declared = source["declared"] == true;
                    j["source"] = source;
                    // One bad model is one row: a reader or fit failure
                    // (even a panic) never takes the other rows with it.
                    let fitted = load_shape(cache, g).and_then(|shape| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let placed = shape.transformed(&m.placement.xform());
                            fit::evaluate(&placed, &fp.geometry)
                        }))
                        .map(|r| (shape, r))
                        .map_err(|_| "the fit check failed on this model (internal error)".to_string())
                    });
                    match fitted {
                        Err(e) => {
                            j["reasons"] = json!([format!("STEP not readable: {e}")]);
                            (Verdict::Unreadable, false, (usize::MAX - 1, 0, 0.0))
                        }
                        Ok((shape, r)) => {
                            let rj = report_json(&r);
                            for (k, v) in rj.as_object().into_iter().flatten() {
                                j[k] = v.clone();
                            }
                            if !shape.warnings.is_empty() {
                                j["model"]["reader_notes"] = json!(shape.warnings);
                            }
                            let pass = r.pass();
                            let verdict = if !pass {
                                Verdict::Fail
                            } else if stand_in {
                                Verdict::StandIn
                            } else if !declared {
                                Verdict::Undeclared
                            } else {
                                Verdict::Pass
                            };
                            if verdict == Verdict::Undeclared {
                                j["next_step"] = json!(format!(
                                    "declare where this model comes from: write {} (schema {SIDECAR_SCHEMA}: source library | project | fetched | stand_in, and the file's sha256)",
                                    sidecar_path(p).display()
                                ));
                            }
                            (verdict, pass && declared && !stand_in, r.severity())
                        }
                    }
                }
            };
            j["verdict"] = json!(verdict.name());
            j["truthful"] = json!(truthful);
            if !truthful && !matches!(verdict, Verdict::Unsupported | Verdict::Undeclared) {
                if let Some(c) = &fp.lcsc {
                    j["next_step"] = json!({"tool": "fetch_lcsc_model", "args": {"reference": fp.reference, "lcsc": c, "model_index": m.index}});
                }
            }
            rows.push(Row { reference: fp.reference.clone(), verdict, truthful, severity, json: j });
        }
    }
    rows.sort_by(|a, b| {
        a.verdict
            .cmp(&b.verdict)
            .then(b.severity.0.cmp(&a.severity.0))
            .then(b.severity.1.cmp(&a.severity.1))
            .then(b.severity.2.total_cmp(&a.severity.2))
            .then(a.reference.cmp(&b.reference))
    });
    rows
}

pub(crate) fn thresholds_json() -> Value {
    json!({
        "below_seating_plane_mm": fit::BELOW_SEAT_MM,
        "courtyard_tolerance_mm": fit::COURTYARD_TOL_MM,
        "fab_inset_max_mm": fit::FAB_INSET_MAX_MM,
        "smd_seat_max_mm": fit::SEAT_FLOAT_MAX_MM,
        "rules": fit::THRESHOLD_SOURCES.iter().map(|(k, v)| json!({"rule": k, "source": v})).collect::<Vec<_>>(),
    })
}

fn vars_arg(args: &Value) -> std::result::Result<BTreeMap<String, String>, CallToolResult> {
    let mut out = BTreeMap::new();
    match args.get("model_vars") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            for (k, v) in m {
                let Some(s) = v.as_str() else {
                    return Err(invalid_arg("model_vars", "values must be strings (directories)"));
                };
                out.insert(k.clone(), s.to_string());
            }
        }
        Some(_) => return Err(invalid_arg("model_vars", "must be an object of variable → directory")),
    }
    Ok(out)
}

/// Read the board as `board_source` asks: the live text or the saved file.
async fn board_text(ctx: &ToolContext, board: &Path, args: &Value, what: &str) -> Result<std::result::Result<(String, String), CallToolResult>> {
    let source = match crate::tools::board_source::BoardSource::from_args(args) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e)),
    };
    let read = crate::tools::board_source::read_board(ctx, board, source, what, |client, document| client.save_document_to_string_in(document)).await?;
    Ok(match read {
        crate::tools::board_source::BoardRead::Live(text) => Ok((text, "live".to_string())),
        crate::tools::board_source::BoardRead::Saved(saved) => {
            let text = std::fs::read_to_string(board).with_context(|| format!("read {}", board.display()))?;
            Ok((text, format!("saved file ({})", saved.detail())))
        }
        crate::tools::board_source::BoardRead::Refused(r) => Err(r),
    })
}

pub(crate) fn summary_json(rows: &[Row]) -> Value {
    let count = |v: Verdict| rows.iter().filter(|r| r.verdict == v).count();
    let mut refs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for r in rows {
        refs.entry(r.verdict.name()).or_default().push(&r.reference);
    }
    let checked = rows.iter().filter(|r| r.verdict != Verdict::NoModel).count();
    let truthful = rows.iter().filter(|r| r.truthful).count();
    json!({
        "headline": headline(rows),
        "models_checked": checked,
        "truthful": truthful,
        "pass": count(Verdict::Pass),
        "fail": count(Verdict::Fail),
        "stand_in": count(Verdict::StandIn),
        "undeclared": count(Verdict::Undeclared),
        "missing": count(Verdict::Missing),
        "unreadable": count(Verdict::Unreadable),
        "unsupported": count(Verdict::Unsupported),
        "no_model": count(Verdict::NoModel),
        "by_verdict": refs,
        "all_models_truthful": rows.iter().filter(|r| r.verdict != Verdict::NoModel).all(|r| r.truthful),
    })
}

/// One decision-ready line: how many models are truthful and what each
/// other group means, with the references.
pub(crate) fn headline(rows: &[Row]) -> String {
    let checked = rows.iter().filter(|r| r.verdict != Verdict::NoModel).count();
    let truthful = rows.iter().filter(|r| r.truthful).count();
    let mut parts = vec![format!("{truthful} of {checked} models truthful")];
    for (v, what) in [
        (Verdict::Missing, "model file missing"),
        (Verdict::Unreadable, "STEP unreadable"),
        (Verdict::Fail, "misplaced or wrong model"),
        (Verdict::StandIn, "declared stand-ins (another part's model)"),
        (Verdict::Undeclared, "fit OK but source not declared (no or stale sidecar)"),
        (Verdict::Unsupported, "no STEP to check"),
        (Verdict::NoModel, "no model (nothing drawn)"),
    ] {
        let r: Vec<&str> = rows.iter().filter(|r| r.verdict == v).map(|r| r.reference.as_str()).collect();
        if !r.is_empty() {
            let mut names = r.iter().take(8).copied().collect::<Vec<_>>().join(", ");
            if r.len() > 8 {
                names.push_str(&format!(" +{}", r.len() - 8));
            }
            parts.push(format!("{} {} {what} ({names})", r.len(), v.name()));
        }
    }
    parts.join("; ")
}

async fn handle_check_model_fit(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let vars = match vars_arg(args) {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let only: Option<Vec<String>> = args.get("references").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
    let detail = args.get("detail").and_then(Value::as_str).unwrap_or("problems");
    let (text, from) = match board_text(ctx, &board, args, "model fit check").await? {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let board_dir = board.parent().map(Path::to_path_buf).unwrap_or_default();
    let tree = konnect_sexp::parse_sexp(&text).context("parse board")?;
    let footprints = read_footprints(&tree);
    if let Some(only) = &only {
        let missing: Vec<&String> = only.iter().filter(|r| !footprints.iter().any(|f| &f.reference == *r)).collect();
        if !missing.is_empty() {
            return Ok(invalid_arg("references", &format!("not on the board: {}", missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))));
        }
    }
    let rows = tokio::task::spawn_blocking({
        let vars = vars.clone();
        let board_dir = board_dir.clone();
        let only = only.clone();
        move || {
            let mut cache = ShapeCache::new();
            fit_rows(&footprints, &board_dir, &vars, only.as_deref(), &mut cache)
        }
    })
    .await?;
    let shown: Vec<&Value> = rows.iter().filter(|r| detail == "full" || !r.truthful).map(|r| &r.json).collect();
    let truthful_refs: Vec<&str> = rows.iter().filter(|r| r.truthful).map(|r| r.reference.as_str()).collect();
    let mut out = json!({
        "board": board,
        "source": from,
        "summary": summary_json(&rows),
        "thresholds": thresholds_json(),
        "rows": shown,
        "frames": "Local coordinates are the footprint's own (KiCad's footprint editor, Y down; a back-side footprint as stored, already flipped). vs_fab/vs_courtyard: positive = the model passes that side of the outline, negative = it stays inside.",
    });
    if detail != "full" {
        out["truthful_references"] = json!(truthful_refs);
    }
    Ok(CallToolResult::json(&out))
}

// ─── Fetch ──────────────────────────────────────────────────────────────────

/// Where downloads come from: the network, or (tests) a fixed map.
pub(crate) enum Http {
    Real,
    #[cfg(test)]
    Fixed(std::collections::HashMap<String, std::result::Result<Vec<u8>, String>>, std::sync::Arc<std::sync::atomic::AtomicUsize>),
    /// (tests) As the inner one, but the file is appended to when a STEP is
    /// downloaded: the board changes while the model is fetched.
    #[cfg(test)]
    Touch(Box<Http>, PathBuf),
}

/// Largest download accepted (component record or STEP), bytes.
pub(crate) const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Stream a response into memory, stopping at `cap` bytes (L6: the size is
/// checked before and while buffering, not after).
pub(crate) async fn download(client: &reqwest::Client, url: &str, cap: usize) -> std::result::Result<Vec<u8>, String> {
    let mut resp = client.get(url).send().await.map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    if let Some(n) = resp.content_length() {
        if n > cap as u64 {
            return Err(format!("the response is {n} bytes, over the {cap}-byte cap; not downloaded"));
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if buf.len() + chunk.len() > cap {
            return Err(format!("the response passed the {cap}-byte cap; download stopped"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

impl Http {
    async fn get(&self, url: &str) -> std::result::Result<Vec<u8>, String> {
        match self {
            Http::Real => {
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(90))
                    .user_agent("konnect-model-fetch")
                    .build()
                    .map_err(|e| e.to_string())?;
                download(&client, url, MAX_DOWNLOAD_BYTES).await
            }
            #[cfg(test)]
            Http::Fixed(map, count) => {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                map.get(url).cloned().unwrap_or_else(|| Err(format!("no route to {url}")))
            }
            #[cfg(test)]
            Http::Touch(inner, file) => {
                if url.contains("modules.easyeda.com") {
                    use std::io::Write;
                    let mut f = std::fs::OpenOptions::new().append(true).open(file).map_err(|e| e.to_string())?;
                    let _ = f.write_all(b"\n");
                }
                Box::pin(inner.get(url)).await
            }
        }
    }
}

fn refusal(kind: &str, message: String, extra: Value) -> CallToolResult {
    let mut body = json!({ "error": { "kind": kind }, "message": message });
    if let Some(o) = extra.as_object() {
        for (k, v) in o {
            body[k] = v.clone();
        }
    }
    CallToolResult { content: vec![ToolContent::Text { text: body.to_string() }], is_error: true }
}

fn write_new_or_same(path: &Path, bytes: &[u8]) -> Result<bool> {
    if let Ok(old) = std::fs::read(path) {
        if old == bytes {
            return Ok(false);
        }
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(true)
}

/// A model path KiCad will resolve for this board: `${KIPRJMOD}/…` inside
/// the board's folder, else absolute.
fn written_path(file: &Path, board_dir: &Path) -> String {
    match file.strip_prefix(board_dir) {
        Ok(rel) => format!("${{KIPRJMOD}}/{}", rel.to_string_lossy().replace('\\', "/")),
        Err(_) => file.to_string_lossy().into_owned(),
    }
}

/// `p` with every symlink resolved, for a path that may not exist yet: the
/// nearest existing ancestor is resolved and the missing rest appended.
/// Falling back to the unresolved path would compare `/var/…` with a library
/// at `/private/var/…` (macOS) and miss that one is inside the other.
fn resolve_existing_part(p: &Path) -> PathBuf {
    let absolute = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    for ancestor in absolute.ancestors() {
        if let Ok(real) = std::fs::canonicalize(ancestor) {
            return match absolute.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    absolute
}

fn is_library_dir(dir: &Path, vars: &BTreeMap<String, String>) -> bool {
    let canon = resolve_existing_part;
    let d = canon(dir);
    let mut libs: Vec<PathBuf> = crate::kicad_install::share_roots().into_iter().map(|r| r.join("3dmodels")).collect();
    libs.extend(crate::tools::find_kicad_library_dirs("3dmodels"));
    for (k, v) in vars {
        if k.ends_with("_3DMODEL_DIR") {
            libs.push(PathBuf::from(v));
        }
    }
    for major in ["10", "9", "8"] {
        if let Some(v) = std::env::var_os(format!("KICAD{major}_3DMODEL_DIR")) {
            libs.push(PathBuf::from(v));
        }
    }
    libs.iter().any(|l| d.starts_with(canon(l)))
}

pub(crate) struct Fetched {
    pub file: PathBuf,
    pub sidecar: Value,
    pub component: easyeda::Component,
    pub cached: bool,
    pub downloads: usize,
}

/// Get the part's STEP into `dir`: from the cache when its sha256 matches
/// the sidecar, else from EasyEDA.
pub(crate) async fn fetch_into(http: &Http, lcsc: &str, dir: &Path, refresh: bool) -> std::result::Result<Fetched, CallToolResult> {
    let file = dir.join(format!("{lcsc}.step"));
    let side = sidecar_path(&file);
    let record_path = dir.join(format!("{lcsc}.easyeda.json"));
    if !refresh {
        if let (Ok(st), Ok(rec)) = (std::fs::read_to_string(&side), std::fs::read(&record_path)) {
            if let (Ok(sc), Ok(recj)) = (serde_json::from_str::<Value>(&st), serde_json::from_slice::<Value>(&rec)) {
                let have = sha256_file(&file).ok();
                if have.is_some() && have.as_deref() == sc["sha256"].as_str() && sc["lcsc"] == lcsc {
                    if let Ok(component) = easyeda::parse_component(&recj, lcsc) {
                        return Ok(Fetched { file, sidecar: sc, component, cached: true, downloads: 0 });
                    }
                }
            }
        }
    }
    let curl = easyeda::component_url(lcsc);
    let rec_bytes = http.get(&curl).await.map_err(|e| refusal("network_error", format!("EasyEDA component record for {lcsc} could not be fetched from {curl}: {e}"), json!({"url": curl})))?;
    let recj: Value = serde_json::from_slice(&rec_bytes).map_err(|e| refusal("bad_response", format!("EasyEDA's answer for {lcsc} is not JSON: {e}"), json!({"url": curl})))?;
    let component = easyeda::parse_component(&recj, lcsc).map_err(|e| refusal("no_model", format!("{e:#}"), json!({"url": curl})))?;
    let surl = easyeda::step_url(&component.model_uuid);
    let step_bytes = http.get(&surl).await.map_err(|e| refusal("network_error", format!("the STEP for {lcsc} (model {}) could not be fetched from {surl}: {e}", component.model_uuid), json!({"url": surl})))?;
    // Prove it is a readable STEP before anything is stored: off the async
    // runtime, and a reader failure (even a panic) is a refusal (H1).
    let check = tokio::task::spawn_blocking({
        let b = step_bytes.clone();
        move || step::read_shape_guarded(&String::from_utf8_lossy(&b)).map(|_| ())
    })
    .await;
    let check = match check {
        Ok(r) => r,
        Err(e) => Err(anyhow::anyhow!("the STEP check stopped: {e}")),
    };
    if let Err(e) = check {
        return Err(refusal("bad_model", format!("the download for {lcsc} is not a readable STEP: {e:#}"), json!({"url": surl, "bytes": step_bytes.len()})));
    }
    let sha = sha256_hex(&step_bytes);
    std::fs::create_dir_all(dir).map_err(|e| refusal("io_error", format!("create {}: {e}", dir.display()), json!({})))?;
    let previous = sha256_file(&file).ok();
    write_new_or_same(&file, &step_bytes).map_err(|e| refusal("io_error", format!("{e:#}"), json!({})))?;
    write_new_or_same(&record_path, &rec_bytes).map_err(|e| refusal("io_error", format!("{e:#}"), json!({})))?;
    let now = chrono_like_now();
    let sidecar = json!({
        "schema": SIDECAR_SCHEMA,
        "source": "fetched",
        "lcsc": lcsc,
        "title": component.title,
        "manufacturer": component.manufacturer,
        "manufacturer_part": component.manufacturer_part,
        "package": component.package,
        "easyeda_uuid": component.model_uuid,
        "model_title": component.model_title,
        "easyeda_model_rotation": component.model_rotation,
        "component_url": curl,
        "step_url": surl,
        "component_record": record_path.file_name().map(|n| n.to_string_lossy().into_owned()),
        "fetched_at": now,
        "sha256": sha,
        "bytes": step_bytes.len(),
        "attribution": EASYEDA_ATTRIBUTION,
        "license": license_json(component.license.as_deref()),
        "replaced_sha256": previous.filter(|p| *p != sha),
    });
    let sc_text = serde_json::to_string_pretty(&sidecar).unwrap_or_default();
    write_new_or_same(&side, sc_text.as_bytes()).map_err(|e| refusal("io_error", format!("{e:#}"), json!({})))?;
    Ok(Fetched { file, sidecar, component, cached: false, downloads: 2 })
}

/// Credit line the EasyEDA record's licence asks for, carried into every
/// reply that shows a fetched model.
pub(crate) const EASYEDA_ATTRIBUTION: &str = "3D model from the JLCEDA/EasyEDA Official Library (https://lceda.cn/, https://easyeda.com)";

/// The licence terms that come with a fetched model (docdb
/// `easyeda-terms-and-conditions-2026-09` and the component record's own
/// `dataStr.head.license`, e.g. `easyeda-c165948-component`).
pub(crate) fn license_json(record_text: Option<&str>) -> Value {
    json!({
        "owner": "JLCEDA/EasyEDA (copyright and related rights of the Official Library, 3D models included)",
        "record_license": record_text,
        "attribution_required": "declare the source as 'JLCEDA/EasyEDA Official Library' with https://lceda.cn/ and https://easyeda.com; do not remove or obscure it",
        "commercial_use": "granted by the record only when used in JLCEDA/EasyEDA; use in KiCad is not expressly granted",
        "terms": "https://easyeda.com/page/legal (Terms & Conditions, effective 2026-09-21, section VII: content may be downloaded for personal, informational and noncommercial purposes; it may not be copied, distributed or republished; no bulk or automated collection)",
        "redistribution": "not granted: keep the .step out of version control and out of published packages. Commit this sidecar; .gitignore '3dmodels/lcsc/*.step' and fetch again where needed (one part at a time).",
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

/// UTC timestamp without a date crate: seconds since the epoch, formatted.
fn chrono_like_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// The rotation EasyEDA's record implies on this KiCad footprint, if its
/// pads can be matched by number.
pub(crate) fn rotation_hint(component: &easyeda::Component, fp: &FootprintGeometry) -> (Option<f64>, Value) {
    let kicad: Vec<(String, (f64, f64))> = fp
        .pads
        .iter()
        .filter(|p| !p.number.is_empty())
        .map(|p| (p.number.clone(), if fp.side == Side::Back { (p.at.0, -p.at.1) } else { p.at }))
        .collect();
    match easyeda::footprint_turn(&component.pads, &kicad) {
        Some((turn, rms, n)) if rms <= 0.5 => {
            let hint = easyeda::kicad_rotation_hint(component.model_rotation[2], turn);
            (Some(hint), json!({"easyeda_model_rotation_z": component.model_rotation[2], "footprint_turn_ccw": turn, "pads_compared": n, "rms_mm": fit::r4(rms), "kicad_rotation_z": hint}))
        }
        Some((turn, rms, n)) => (None, json!({"note": "EasyEDA's footprint does not match this one by pad numbers", "best_turn": turn, "rms_mm": fit::r4(rms), "pads_compared": n})),
        None => (None, json!({"note": "fewer than two pad numbers in common with EasyEDA's footprint"})),
    }
}

pub(crate) fn solution_json(s: &fit::Solution) -> Value {
    json!({
        "rotation_z": s.best.rotation_z,
        "placement": placement_json(&s.best.placement),
        "rotation_basis": s.rotation_basis,
        "ambiguous_rotations": s.ambiguous_rotations,
        "candidates": s.candidates.iter().map(|c| json!({
            "rotation_z": c.rotation_z,
            "offset_mm": c.placement.offset,
            "unmatched_pads": c.report.unmatched_pads.len(),
            "unmatched_through_pins": c.report.unmatched_through.len(),
            "max_residual_mm": c.report.max_residual(),
            "mean_residual_mm": c.report.mean_residual().map(fit::r4),
            "pass": c.report.pass(),
        })).collect::<Vec<_>>(),
    })
}

/// The byte range of footprint `reference` in a board text.
fn footprint_block(text: &str, reference: &str) -> Result<(usize, usize)> {
    use konnect_sexp::writer::{find_balanced_block, find_block_starts};
    let mut target = None;
    for start in find_block_starts(text, "footprint") {
        let Some((s, e)) = find_balanced_block(text, start) else { continue };
        let Ok(node) = konnect_sexp::parse_sexp(&text[s..e]) else { continue };
        let node = match node.head() {
            Some("footprint") => node,
            _ => match node.children().and_then(|c| c.first()) {
                Some(n) if n.head() == Some("footprint") => n.clone(),
                _ => node,
            },
        };
        if property(&node, "Reference").as_deref() == Some(reference) {
            if target.is_some() {
                bail!("two footprints are named {reference}");
            }
            target = Some((s, e));
        }
    }
    target.with_context(|| format!("no footprint {reference} in the board"))
}

/// Direct-child `(model …)` blocks of a footprint block, relative to it.
fn model_blocks(block: &str) -> Vec<(usize, usize)> {
    use konnect_sexp::writer::{find_balanced_block, find_block_starts};
    find_block_starts(block, "model")
        .into_iter()
        .filter_map(|m| find_balanced_block(block, m))
        .filter(|&(ms, _)| depth_at(block, ms) == 1)
        .collect()
}

/// Hide the named model entries (a render-only copy: `render_board_3d`).
pub(crate) fn hide_models_in_text(text: &str, targets: &[(String, usize)]) -> Result<String> {
    use konnect_sexp::writer::{apply_edits, SexpEdit};
    let mut edits = Vec::new();
    for (reference, index) in targets {
        let (s, e) = footprint_block(text, reference)?;
        let block = &text[s..e];
        let Some(&(ms, me)) = model_blocks(block).get(*index) else { continue };
        let m = &block[ms..me];
        if m.contains("(hide yes)") {
            continue;
        }
        // After `(model "path"`.
        let q0 = m.find('"').context("model without a quoted path")?;
        let mut q1 = q0 + 1;
        let b = m.as_bytes();
        while q1 < b.len() && !(b[q1] == b'"' && b[q1 - 1] != b'\\') {
            q1 += 1;
        }
        let at = s + ms + q1 + 1;
        edits.push(SexpEdit { start: at, end: at, replacement: " (hide yes)".into() });
    }
    let out = apply_edits(text.to_string(), edits);
    konnect_sexp::parse_sexp(&out).context("the render copy does not parse")?;
    Ok(out)
}

/// Replace (or append) one model entry in a board text.
pub(crate) fn edit_model_in_text(text: &str, reference: &str, index: usize, path: &str, p: &Placement) -> Result<String> {
    use konnect_sexp::writer::{apply_edits, SexpEdit};
    let (s, e) = footprint_block(text, reference)?;
    let block = &text[s..e];
    let models = model_blocks(block);
    let indent = {
        let line_start = block[..models.first().map(|m| m.0).unwrap_or(block.len() - 1)].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let ws: String = block[line_start..].chars().take_while(|c| *c == '\t' || *c == ' ').collect();
        if models.is_empty() { "\t\t".to_string() } else { ws }
    };
    let f = konnect_schematic_editor::types::fmt_f64;
    let inner = format!("{indent}\t");
    // Review E-L7: a replaced model keeps its other settings (`hide`,
    // `opacity`, anything but the placement), verbatim and in order.
    let kept: String = models
        .get(index)
        .map(|&(ms, me)| {
            model_children(&block[ms..me])
                .into_iter()
                .filter(|(head, _)| !matches!(head.as_str(), "offset" | "at" | "scale" | "rotate"))
                .map(|(_, child)| format!("\n{inner}{child}"))
                .collect()
        })
        .unwrap_or_default();
    let model = format!(
        "(model {}{kept}\n{inner}(offset\n{inner}\t(xyz {} {} {})\n{inner})\n{inner}(scale\n{inner}\t(xyz {} {} {})\n{inner})\n{inner}(rotate\n{inner}\t(xyz {} {} {})\n{inner})\n{indent})",
        serde_json::to_string(path).unwrap_or_default(),
        f(p.offset[0]), f(p.offset[1]), f(p.offset[2]),
        f(p.scale[0]), f(p.scale[1]), f(p.scale[2]),
        f(p.rotation_deg[0]), f(p.rotation_deg[1]), f(p.rotation_deg[2]),
    );
    let edit = match models.get(index) {
        Some(&(ms, me)) => SexpEdit { start: s + ms, end: s + me, replacement: model },
        None if models.is_empty() || index == models.len() => {
            let close = s + block.rfind(')').context("footprint block has no closing paren")?;
            SexpEdit { start: close, end: close, replacement: format!("\t{model}\n{}", &indent[..indent.len().saturating_sub(1)]) }
        }
        None => bail!("footprint {reference} has {} model entries; model_index {index} does not exist", models.len()),
    };
    let out = apply_edits(text.to_string(), vec![edit]);
    konnect_sexp::parse_sexp(&out).context("the edited board does not parse")?;
    Ok(out)
}

/// The child lists of one `(model …)` block: (head, its text verbatim).
fn model_children(model: &str) -> Vec<(String, String)> {
    let bytes = model.as_bytes();
    let (mut depth, mut in_str, mut esc, mut start) = (0usize, false, false, None);
    let mut out = Vec::new();
    for (i, b) in bytes.iter().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        if in_str {
            match b {
                b'\\' => esc = true,
                b'"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' => {
                depth += 1;
                if depth == 2 {
                    start = Some(i);
                }
            }
            b')' => {
                if depth == 2 {
                    if let Some(st) = start.take() {
                        let child = &model[st..=i];
                        let head: String = child[1..].chars().take_while(|c| !c.is_whitespace() && *c != '(' && *c != ')').collect();
                        out.push((head, child.to_string()));
                    }
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    out
}

fn depth_at(text: &str, pos: usize) -> usize {
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    for b in text.as_bytes()[..pos].iter() {
        if esc {
            esc = false;
        } else if in_str {
            if *b == b'\\' {
                esc = true;
            } else if *b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    depth
}

async fn handle_fetch_lcsc_model(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    fetch_with(args, ctx, &Http::Real).await
}

pub(crate) async fn fetch_with(args: &Value, ctx: &ToolContext, http: &Http) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let Some(reference) = args.get("reference").and_then(Value::as_str).map(str::to_string) else {
        return Ok(invalid_arg("reference", "is required"));
    };
    let apply = match args.get("apply").and_then(Value::as_str).unwrap_or("dry_run") {
        "dry_run" => false,
        "apply" => true,
        _ => return Ok(invalid_arg("apply", "must be 'dry_run' or 'apply'")),
    };
    let refresh = args.get("refresh").and_then(Value::as_bool).unwrap_or(false);
    let caller_rz = match args.get("rotation_z") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64() {
            Some(r) if (r.rem_euclid(90.0)).abs() < 1e-9 => Some(r.rem_euclid(360.0)),
            _ => return Ok(invalid_arg("rotation_z", "must be 0, 90, 180 or 270 (degrees, KiCad's model rotate z)")),
        },
    };
    let model_index = args.get("model_index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let vars = match vars_arg(args) {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let board_dir = board.parent().map(Path::to_path_buf).unwrap_or_default();
    let models_dir = match args.get("models_dir").and_then(Value::as_str) {
        Some(d) => {
            let p = PathBuf::from(d);
            if !p.is_absolute() {
                return Ok(invalid_arg("models_dir", "must be an absolute path"));
            }
            p
        }
        None => board_dir.join("3dmodels").join("lcsc"),
    };
    if is_library_dir(&models_dir, &vars) {
        return Ok(invalid_arg("models_dir", &format!("{} is inside a KiCad 3D-model library; fetched models go to a project or separate folder, never into the library", models_dir.display())));
    }
    // The board as it is now (live when KiCad holds it).
    let (text, from) = match board_text(ctx, &board, &json!({}), "model fetch").await? {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let tree = konnect_sexp::parse_sexp(&text).context("parse board")?;
    let footprints = read_footprints(&tree);
    let Some(fp) = footprints.iter().find(|f| f.reference == reference).cloned() else {
        return Ok(invalid_arg("reference", &format!("{reference} is not on the board")));
    };
    let lcsc = match args.get("lcsc").and_then(Value::as_str).map(str::to_string).or_else(|| fp.lcsc.clone()) {
        Some(c) => c,
        None => return Ok(invalid_arg("lcsc", &format!("{reference} has no LCSC field; pass lcsc"))),
    };
    if !easyeda::valid_lcsc(&lcsc) {
        return Ok(invalid_arg("lcsc", &format!("'{lcsc}' is not an LCSC part number (C followed by digits)")));
    }
    if model_index > fp.models.len() || (model_index == fp.models.len() && !fp.models.is_empty()) {
        return Ok(invalid_arg("model_index", &format!("{reference} has {} model entries", fp.models.len())));
    }
    // The current model's row, off the async runtime (it reads a STEP).
    let before = tokio::task::spawn_blocking({
        let (fp, board_dir, vars) = (fp.clone(), board_dir.clone(), vars.clone());
        move || {
            let mut cache = ShapeCache::new();
            fit_rows(std::slice::from_ref(&fp), &board_dir, &vars, None, &mut cache)
        }
    })
    .await
    .unwrap_or_default();
    let fetched = match fetch_into(http, &lcsc, &models_dir, refresh).await {
        Ok(f) => f,
        Err(r) => return Ok(r),
    };
    let (hint, hint_json) = rotation_hint(&fetched.component, &fp.geometry);
    // Read and solve off the runtime; a reader or solver failure (even a
    // panic) is a refusal, never a dead server (H1).
    let solved = tokio::task::spawn_blocking({
        let f = fetched.file.clone();
        let geometry = fp.geometry.clone();
        move || -> Result<(Arc<Shape>, fit::Solution)> {
            let shape = Arc::new(step::read_shape_guarded(&String::from_utf8_lossy(&std::fs::read(&f)?))?);
            let sol = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fit::solve(&shape, &geometry, hint, caller_rz)))
                .map_err(|_| anyhow::anyhow!("the placement solver failed on this model"))?;
            Ok((shape, sol))
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("the model check stopped: {e}"))
    .and_then(|r| r);
    let (shape, solution) = match solved {
        Ok(x) => x,
        Err(e) => return Ok(refusal("bad_model", format!("{} is not readable: {e:#}", fetched.file.display()), json!({}))),
    };
    // Other footprints that draw this same file: after a refresh their
    // placement was solved for the old file, so solve them again (L6).
    let shared_with = if refresh || fetched.sidecar["replaced_sha256"].is_string() {
        let others: Vec<FootprintInfo> = footprints
            .iter()
            .filter(|f| f.reference != reference)
            .filter(|f| {
                f.models.iter().filter(|m| !m.hidden).any(|m| {
                    let r = resolve_model(&m.path, &board_dir, &vars);
                    r.geometry.or(r.path).is_some_and(|p| same_file(&p, &fetched.file))
                })
            })
            .cloned()
            .collect();
        let component = fetched.component.clone();
        let (shape, board_dir, vars, lcsc2) = (shape.clone(), board_dir.clone(), vars.clone(), lcsc.clone());
        tokio::task::spawn_blocking(move || {
            others
                .iter()
                .map(|o| {
                    let mut cache = ShapeCache::new();
                    let now = fit_rows(std::slice::from_ref(o), &board_dir, &vars, None, &mut cache);
                    let (h, _) = rotation_hint(&component, &o.geometry);
                    let sol = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fit::solve(&shape, &o.geometry, h, None))).ok();
                    let index = o.models.iter().position(|m| !m.hidden).unwrap_or(0);
                    json!({
                        "reference": o.reference,
                        "fit_now": now.first().map(|r| json!({"verdict": r.verdict.name(), "truthful": r.truthful, "reasons": r.json["reasons"].clone()})),
                        "solution": sol.as_ref().map(solution_json),
                        "solution_passes": sol.as_ref().map(|s| s.best.report.pass() && s.resolved),
                        "next_step": {"tool": "fetch_lcsc_model", "args": {"reference": o.reference, "lcsc": lcsc2, "model_index": index, "apply": "apply"}},
                    })
                })
                .collect::<Vec<Value>>()
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let path_written = written_path(&fetched.file, &board_dir);
    let fit_json = report_json(&solution.best.report);
    let passes = solution.best.report.pass();
    let current = fp.models.get(model_index);
    let same = current.is_some_and(|m| {
        m.path == path_written
            && m.placement.offset.iter().zip(solution.best.placement.offset).all(|(a, b)| (a - b).abs() < 1e-4)
            && m.placement.rotation_deg.iter().zip(solution.best.placement.rotation_deg).all(|(a, b)| (a - b).abs() < 1e-6)
            && m.placement.scale.iter().all(|s| (s - 1.0).abs() < 1e-9)
    });
    let mut out = json!({
        "board": board,
        "board_source": from,
        "reference": reference,
        "lcsc": lcsc,
        "component": {
            "title": fetched.component.title,
            "manufacturer": fetched.component.manufacturer,
            "manufacturer_part": fetched.component.manufacturer_part,
            "package": fetched.component.package,
        },
        "model": {
            "file": fetched.file,
            "path_written": path_written,
            "sidecar": sidecar_path(&fetched.file),
            "sha256": fetched.sidecar["sha256"],
            "cached": fetched.cached,
            "downloads": fetched.downloads,
            "provenance": fetched.sidecar,
        },
        "orientation_hint": hint_json,
        "caller_rotation_z": caller_rz,
        "solution": solution_json(&solution),
        "attribution": EASYEDA_ATTRIBUTION,
        "commit_policy": "do not commit the fetched .step (EasyEDA's terms grant no redistribution; see model.provenance.license): commit the sidecar, and add '3dmodels/lcsc/*.step' to .gitignore",
        "fit": fit_json,
        "fit_passes": passes,
        "before": before.first().map(|r| json!({"verdict": r.verdict.name(), "truthful": r.truthful, "reasons": r.json["reasons"].clone(), "model": r.json["model"]["path"].clone()})),
        "thresholds": thresholds_json(),
        "apply_args": {
            "tool": "set_placed_footprint_models",
            "mode": if fp.models.is_empty() { "append" } else { "replace" },
            "model_index": if fp.models.is_empty() { Value::Null } else { json!(model_index) },
            "model": {"path": path_written, "offset_mm": {"x": solution.best.placement.offset[0], "y": solution.best.placement.offset[1], "z": solution.best.placement.offset[2]}, "rotation_degrees": {"x": 0.0, "y": 0.0, "z": solution.best.rotation_z}},
        },
    });
    if refresh || !shared_with.is_empty() {
        out["shared_with"] = json!(shared_with);
    }
    let candidates_named = || solution.ambiguous_rotations.iter().map(|r| format!("{r}")).collect::<Vec<_>>().join(", ");
    if !apply {
        out["status"] = json!(if passes && !solution.resolved { "ambiguous_rotation" } else if same { "unchanged" } else { "dry_run" });
        out["would_apply"] = json!(passes && !same && solution.resolved);
        if !passes {
            out["refusal_if_applied"] = json!("the fit fails; nothing would be written");
        } else if !solution.resolved {
            out["refusal_if_applied"] = json!(format!("rotations {} fit equally and the model differs between them; pass rotation_z", candidates_named()));
        }
        return Ok(CallToolResult::json(&out));
    }
    if !passes {
        out["status"] = json!("refused");
        return Ok(refusal("fit_failed", format!("{lcsc}'s model does not fit {reference}: {}", solution.best.report.reasons.join("; ")), out));
    }
    if !solution.resolved {
        out["status"] = json!("refused");
        return Ok(refusal(
            "ambiguous_rotation",
            format!("{lcsc}'s model fits {reference} equally at rotations {} and its shape differs between them (pin 1 or polarity would move); no orientation hint decides. Pass rotation_z (one of {}) from the part's drawing.", candidates_named(), candidates_named()),
            out,
        ));
    }
    if same {
        out["status"] = json!("unchanged");
        out["after"] = out["before"].clone();
        return Ok(CallToolResult::json(&out));
    }
    // Apply: live when KiCad holds the board, else the saved file.
    let placement = solution.best.placement;
    let ipc_model = konnect_ipc::IpcFootprint3DModel {
        filename: path_written.clone(),
        offset_mm: konnect_ipc::IpcVector3 { x: placement.offset[0], y: placement.offset[1], z: placement.offset[2] },
        rotation_degrees: konnect_ipc::IpcVector3 { x: placement.rotation_deg[0], y: placement.rotation_deg[1], z: placement.rotation_deg[2] },
        scale: konnect_ipc::IpcVector3 { x: 1.0, y: 1.0, z: 1.0 },
        visible: true,
        opacity: 1.0,
    };
    let (board_ipc, ref_ipc) = (board.clone(), reference.clone());
    let has_models = !fp.models.is_empty();
    let write = crate::tools::pcb_board::attempt_ipc_write(ctx, &board, "3D model update", move |client| {
        live_model_edit(client, &board_ipc, &ref_ipc, ipc_model, has_models, model_index)
    })
    .await?;
    let (method, after_text) = match write {
        crate::tools::pcb_board::BoardWrite::Ipc(Ok(LiveFit::Applied(text))) => ("ipc: one KiCad undo step", text),
        crate::tools::pcb_board::BoardWrite::Ipc(Ok(LiveFit::NotApplied(outcome))) => {
            let mut r = refusal("live_edit_not_applied", format!("KiCad did not apply the model edit: {outcome}"), out);
            r = crate::tools::commit_outcome::with_outcome(r, konnect_ipc::CommitOutcome::NotCommitted);
            return Ok(r);
        }
        crate::tools::pcb_board::BoardWrite::Ipc(Ok(LiveFit::Unknown(reason))) => {
            return Ok(crate::tools::ipc_uncertain_result(&format!("fit_3d_model: KiCad's 3D-model edit of {reference} has an unknown outcome ({reason})")));
        }
        crate::tools::pcb_board::BoardWrite::Ipc(Err(after)) => {
            return Ok(crate::tools::commit_outcome::after_commit_reply(
                "fit_3d_model",
                &format!("the 3D model of {reference}, one KiCad undo step ('Edit placed footprint 3D models')"),
                &after,
                json!({"reference": reference, "lcsc": lcsc}),
            ));
        }
        crate::tools::pcb_board::BoardWrite::File(_) => {
            let current_text = match konnect_sexp::writer::read_consistent(&board) {
                Ok(t) => t,
                Err(e) => return Ok(refusal("io_error", format!("read {}: {e}", board.display()), out)),
            };
            if current_text != text {
                return Ok(refusal("stale_board", "the board file changed while the model was fetched; run again".into(), out));
            }
            let new = match edit_model_in_text(&current_text, &reference, model_index, &path_written, &placement) {
                Ok(n) => n,
                Err(e) => return Ok(refusal("edit_failed", format!("{e:#}"), out)),
            };
            if let Err(e) = konnect_sexp::writer::write_atomic_if_unchanged(&board, &current_text, &new) {
                return Ok(refusal("write_failed", format!("write {}: {e}", board.display()), out));
            }
            ("file: the saved board was edited (KiCad does not hold it)", new)
        }
        crate::tools::pcb_board::BoardWrite::Refused(r) => return Ok(r),
    };
    // Check again on what the board now holds.
    let tree = konnect_sexp::parse_sexp(&after_text).context("parse the board after the edit")?;
    let after_fps = read_footprints(&tree);
    let after = tokio::task::spawn_blocking({
        let (board_dir, vars, reference) = (board_dir.clone(), vars.clone(), reference.clone());
        move || {
            let mut cache = ShapeCache::new();
            fit_rows(&after_fps, &board_dir, &vars, Some(std::slice::from_ref(&reference)), &mut cache)
        }
    })
    .await
    .unwrap_or_default();
    let after_row = after.into_iter().find(|r| r.json["model"]["index"] == json!(model_index) || r.json["model"].is_null());
    out["status"] = json!("applied");
    out["method"] = json!(method);
    out["after"] = after_row.as_ref().map(|r| json!({"verdict": r.verdict.name(), "truthful": r.truthful, "reasons": r.json["reasons"].clone(), "pins": r.json["pins"].clone()})).unwrap_or(Value::Null);
    if after_row.as_ref().map(|r| !r.truthful).unwrap_or(true) {
        return Ok(crate::tools::commit_outcome::with_outcome(refusal("readback_mismatch", format!("the model was written but the board's fit check of {reference} does not pass"), out), konnect_ipc::CommitOutcome::Committed));
    }
    Ok(CallToolResult::json(&out))
}

/// The live 3D-model edit of `reference`: replace model `model_index` (or
/// append), then read the board back.
pub(crate) fn live_model_edit(
    client: &konnect_ipc::KiCadIpcClient,
    board: &Path,
    reference: &str,
    model: konnect_ipc::IpcFootprint3DModel,
    has_models: bool,
    model_index: usize,
) -> anyhow::Result<konnect_ipc::AfterCommit<LiveFit>> {
    let document = client.find_open_board(board)?;
    let snapshot = client.footprint_3d_model_snapshot_in(document.clone(), reference)?;
    let edit = if has_models && model_index < snapshot.models.len() {
        konnect_ipc::IpcFootprint3DModelEdit::Replace { index: model_index, model }
    } else {
        konnect_ipc::IpcFootprint3DModelEdit::Append { model }
    };
    let outcome = client.edit_footprint_3d_models_in(document.clone(), reference, snapshot, edit)?;
    // Review F-COMMIT1: once KiCad applied the edit, a failed read of the
    // board is a step after the commit, not a rejection.
    Ok(Ok(match outcome {
        konnect_ipc::IpcFootprint3DModelEditOutcome::Applied { changed: true, .. } => {
            LiveFit::Applied(konnect_ipc::after_commit!("read_back", client.save_document_to_string_in(document)))
        }
        konnect_ipc::IpcFootprint3DModelEditOutcome::Applied { changed: false, .. } => LiveFit::Applied(client.save_document_to_string_in(document)?),
        konnect_ipc::IpcFootprint3DModelEditOutcome::Uncertain { reason, .. } => LiveFit::Unknown(reason),
        other @ konnect_ipc::IpcFootprint3DModelEditOutcome::Conflict { .. } => LiveFit::NotApplied(format!("{other:?}")),
    }))
}

/// What KiCad did with a live 3D-model edit.
#[derive(Debug)]
pub(crate) enum LiveFit {
    /// Applied; the board text read after it.
    Applied(String),
    /// Not applied (the footprint changed under the edit).
    NotApplied(String),
    /// KiCad's answer and the read-back prove neither state.
    Unknown(String),
}

// ─── 3D render ──────────────────────────────────────────────────────────────

pub(crate) fn render_3d_tool() -> ToolDef {
    tool!(
        "render_board_3d",
        "Render the board in 3D with kicad-cli's renderer (the real models, as KiCad's 3D viewer \
         draws them) and say beside the picture which models can be trusted: every model is \
         fit-checked first (as check_model_fit). Untruthful = any verdict but pass: fail, \
         stand_in, undeclared (fits, source not declared), missing, unreadable, unsupported. \
         'untruthful': 'flag' (default) renders all and lists them; 'hide' hides, in the render \
         copy only (the board is not changed), the drawn models whose place or identity is known \
         wrong (fail, stand_in, unreadable) and lists the undeclared ones, which stay; 'refuse' \
         renders nothing while any model is untruthful. A reply with fetched models carries \
         their attribution. model_vars are passed to kicad-cli as --define-var.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string" },
                "side": { "type": "string", "enum": ["top", "bottom", "left", "right", "front", "back"], "default": "top" },
                "rotate": { "type": "object", "properties": { "x": { "type": "number" }, "y": { "type": "number" }, "z": { "type": "number" } }, "additionalProperties": false, "description": "Board rotation in degrees, e.g. {x: -45, z: 45} for isometric" },
                "zoom": { "type": "number", "minimum": 0.1, "maximum": 20, "default": 1 },
                "perspective": { "type": "boolean", "default": false },
                "quality": { "type": "string", "enum": ["basic", "high"], "default": "basic", "description": "'high' ray-traces (slower)" },
                "width_px": { "type": "integer", "minimum": 100, "maximum": 4000, "default": 1200 },
                "height_px": { "type": "integer", "minimum": 100, "maximum": 4000, "default": 900 },
                "untruthful": { "type": "string", "enum": ["flag", "hide", "refuse"], "default": "flag" },
                "output": { "type": "string", "description": "Also write the PNG here (absolute path)" },
                "model_vars": model_vars_schema(),
                "board_source": crate::tools::board_source::board_source_schema()
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_render_board_3d(args, ctx).await }
    )
}

async fn handle_render_board_3d(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    use base64::Engine;
    let board = get_path(args, "board")?;
    let vars = match vars_arg(args) {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let side = args.get("side").and_then(Value::as_str).unwrap_or("top").to_string();
    if !["top", "bottom", "left", "right", "front", "back"].contains(&side.as_str()) {
        return Ok(invalid_arg("side", "must be top, bottom, left, right, front or back"));
    }
    let untruthful = args.get("untruthful").and_then(Value::as_str).unwrap_or("flag");
    if !["flag", "hide", "refuse"].contains(&untruthful) {
        return Ok(invalid_arg("untruthful", "must be flag, hide or refuse"));
    }
    let quality = args.get("quality").and_then(Value::as_str).unwrap_or("basic");
    if !["basic", "high"].contains(&quality) {
        return Ok(invalid_arg("quality", "must be basic or high"));
    }
    let width = args.get("width_px").and_then(Value::as_u64).unwrap_or(1200).clamp(100, 4000);
    let height = args.get("height_px").and_then(Value::as_u64).unwrap_or(900).clamp(100, 4000);
    let zoom = args.get("zoom").and_then(Value::as_f64).unwrap_or(1.0).clamp(0.1, 20.0);
    let perspective = args.get("perspective").and_then(Value::as_bool).unwrap_or(false);
    let rotate = args.get("rotate").filter(|v| v.is_object()).map(|r| {
        let g = |k: &str| r.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        format!("{},{},{}", g("x"), g("y"), g("z"))
    });
    let output = match args.get("output").and_then(Value::as_str) {
        Some(o) if !Path::new(o).is_absolute() => return Ok(invalid_arg("output", "must be an absolute path")),
        Some(o) => Some(PathBuf::from(o)),
        None => None,
    };
    let (text, from) = match board_text(ctx, &board, args, "3D render").await? {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let board_dir = board.parent().map(Path::to_path_buf).unwrap_or_default();
    let tree = konnect_sexp::parse_sexp(&text).context("parse board")?;
    let footprints = read_footprints(&tree);
    let rows = tokio::task::spawn_blocking({
        let (vars, board_dir) = (vars.clone(), board_dir.clone());
        move || fit_rows(&footprints, &board_dir, &vars, None, &mut ShapeCache::new())
    })
    .await?;
    let bad: Vec<&Row> = rows.iter().filter(|r| r.verdict != Verdict::NoModel && !r.truthful).collect();
    let notes = render_notes(&rows, untruthful == "hide");
    let attribution = attribution_of(&rows);
    let bad_json: Vec<Value> = bad
        .iter()
        .map(|r| json!({"reference": r.reference, "verdict": r.verdict.name(), "model": r.json["model"]["path"], "reasons": r.json["reasons"]}))
        .collect();
    if untruthful == "refuse" && !bad.is_empty() {
        return Ok(refusal(
            "untruthful_models",
            format!("{} model(s) are untruthful: {}", bad.len(), headline(&rows)),
            json!({"untruthful_models": bad_json, "next_step": "fetch_lcsc_model for parts with an LCSC number, a provenance sidecar for undeclared models, or render with untruthful='hide' or 'flag'"}),
        ));
    }
    // A render-only copy: ${KIPRJMOD} pinned to the board's folder, and the
    // untruthful models hidden when asked.
    let mut copy_text = text.replace("${KIPRJMOD}", &board_dir.to_string_lossy());
    let mut hidden = Vec::new();
    if untruthful == "hide" {
        let targets: Vec<(String, usize)> = bad
            .iter()
            .filter(|r| hidden_by_hide(r.verdict))
            .filter_map(|r| Some((r.reference.clone(), r.json["model"]["index"].as_u64()? as usize)))
            .collect();
        copy_text = hide_models_in_text(&copy_text, &targets)?;
        hidden = targets.iter().map(|t| t.0.clone()).collect();
    }
    let dir = tempfile::tempdir()?;
    let stem = board.file_stem().context("board has no name")?;
    let copy = dir.path().join(stem).with_extension("kicad_pcb");
    std::fs::write(&copy, &copy_text)?;
    if board.with_extension("kicad_pro").is_file() {
        std::fs::copy(board.with_extension("kicad_pro"), copy.with_extension("kicad_pro"))?;
    }
    let png = dir.path().join("render.png");
    let mut cmd: Vec<String> = vec![
        "pcb".into(), "render".into(), "--output".into(), png.to_string_lossy().into_owned(),
        "--width".into(), width.to_string(), "--height".into(), height.to_string(),
        "--side".into(), side.clone(), "--quality".into(), quality.into(), "--background".into(), "opaque".into(),
        "--zoom".into(), zoom.to_string(),
    ];
    if perspective {
        cmd.push("--perspective".into());
    }
    if let Some(r) = &rotate {
        cmd.push("--rotate".into());
        cmd.push(r.clone());
    }
    for (k, v) in &vars {
        cmd.push("--define-var".into());
        cmd.push(format!("{k}={v}"));
    }
    cmd.push(copy.to_string_lossy().into_owned());
    let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
    if let Err(e) = crate::tools::cli::run_cli_public(&ctx.config.kicad_cli, &refs).await {
        return Ok(refusal("render_failed", format!("kicad-cli pcb render failed: {e:#}"), json!({"hint": "the 3D renderer needs OpenGL (Mesa's software renderer works headless); see kicad-cli pcb render --help"})));
    }
    let bytes = std::fs::read(&png).context("kicad-cli wrote no image")?;
    if let Some(o) = &output {
        std::fs::write(o, &bytes).with_context(|| format!("write {}", o.display()))?;
    }
    let meta = json!({
        "board": board,
        "source": from,
        "side": side,
        "rotate": rotate,
        "quality": quality,
        "output": output,
        "untruthful_mode": untruthful,
        "model_fit": summary_json(&rows),
        "untruthful_models": bad_json,
        "hidden_in_render": hidden,
        "note": notes.join(" "),
        "notes": notes,
    });
    let mut meta = meta;
    if !attribution.is_empty() {
        meta["attribution"] = json!(attribution);
    }
    Ok(CallToolResult {
        content: vec![
            ToolContent::Text { text: meta.to_string() },
            ToolContent::Image { data: base64::engine::general_purpose::STANDARD.encode(&bytes), mime_type: "image/png".into() },
        ],
        is_error: false,
    })
}

/// `untruthful: hide` hides drawn models whose place or identity is known
/// wrong; an undeclared model fits and stays (it is listed).
pub(crate) fn hidden_by_hide(v: Verdict) -> bool {
    matches!(v, Verdict::Fail | Verdict::StandIn | Verdict::Unreadable)
}

/// What a picture of these rows can and cannot be trusted for, one
/// sentence per group (L5: a missing model is not "in the picture").
pub(crate) fn render_notes(rows: &[Row], hide: bool) -> Vec<String> {
    let refs = |v: Verdict| -> Vec<&str> { rows.iter().filter(|r| r.verdict == v).map(|r| r.reference.as_str()).collect() };
    let list = |r: &[&str]| {
        let mut s = r.iter().take(10).copied().collect::<Vec<_>>().join(", ");
        if r.len() > 10 {
            s.push_str(&format!(" +{}", r.len() - 10));
        }
        s
    };
    let mut out = Vec::new();
    let checked = rows.iter().filter(|r| r.verdict != Verdict::NoModel).count();
    let truthful = rows.iter().filter(|r| r.truthful).count();
    if truthful == checked {
        out.push(format!("All {checked} models fit their footprints and have a declared source that is the part's own."));
    } else {
        out.push(format!("{truthful} of {checked} models are truthful."));
    }
    let wrong: Vec<&str> = [Verdict::Fail, Verdict::StandIn, Verdict::Unreadable].iter().flat_map(|v| refs(*v)).collect();
    if !wrong.is_empty() {
        if hide {
            out.push(format!("Hidden in this picture (misplaced, stand-in or unreadable): {}.", list(&wrong)));
        } else {
            let fail = refs(Verdict::Fail);
            let stand = refs(Verdict::StandIn);
            if !fail.is_empty() {
                out.push(format!("Drawn but not where the part is (or not its shape): {}; do not judge those parts from this picture.", list(&fail)));
            }
            if !stand.is_empty() {
                out.push(format!("Drawn with another part's model (declared stand-ins): {}.", list(&stand)));
            }
            let unr = refs(Verdict::Unreadable);
            if !unr.is_empty() {
                out.push(format!("Unreadable STEP, so unchecked (kicad-cli may still draw it): {}.", list(&unr)));
            }
        }
    }
    let und = refs(Verdict::Undeclared);
    if !und.is_empty() {
        out.push(format!("Drawn and fitting, but with no declared source (no or stale provenance sidecar), so not known to be the real part: {}.", list(&und)));
    }
    let missing = refs(Verdict::Missing);
    if !missing.is_empty() {
        out.push(format!("Not in the picture (model file not found): {}.", list(&missing)));
    }
    let uns = refs(Verdict::Unsupported);
    if !uns.is_empty() {
        out.push(format!("Drawn but not checked (no STEP beside the model): {}.", list(&uns)));
    }
    let none = refs(Verdict::NoModel);
    if !none.is_empty() {
        out.push(format!("No model, nothing drawn: {}.", list(&none)));
    }
    out
}

/// Attribution lines for fetched models among the rows (L6).
pub(crate) fn attribution_of(rows: &[Row]) -> Vec<String> {
    let fetched: Vec<&str> = rows.iter().filter(|r| r.json["source"]["kind"] == "fetched" || r.json["source"]["claimed"] == "fetched").map(|r| r.reference.as_str()).collect();
    if fetched.is_empty() {
        Vec::new()
    } else {
        vec![format!("{EASYEDA_ATTRIBUTION}: {}", fetched.join(", "))]
    }
}

#[cfg(test)]
#[path = "model_fit_tests.rs"]
mod tests;

#[cfg(test)]
mod fix2c_tests {
    use super::*;

    /// Review E-L7: replacing a model keeps `(hide yes)` and `(opacity …)`.
    #[test]
    fn a_replaced_model_keeps_hide_and_opacity() {
        let text = "(kicad_pcb\n\t(footprint \"R\"\n\t\t(layer \"F.Cu\")\n\t\t(at 1 1)\n\t\t(property \"Reference\" \"U1\")\n\t\t(model \"old (1).step\"\n\t\t\t(hide yes)\n\t\t\t(opacity 0.4)\n\t\t\t(offset\n\t\t\t\t(xyz 0 0 0)\n\t\t\t)\n\t\t\t(scale\n\t\t\t\t(xyz 1 1 1)\n\t\t\t)\n\t\t\t(rotate\n\t\t\t\t(xyz 0 0 0)\n\t\t\t)\n\t\t)\n\t)\n)\n";
        let p = Placement { offset: [0.5, 0.0, 0.0], rotation_deg: [0.0, 0.0, 90.0], scale: [1.0; 3] };
        let out = edit_model_in_text(text, "U1", 0, "new.step", &p).unwrap();
        assert!(out.contains("(model \"new.step\"\n\t\t\t(hide yes)\n\t\t\t(opacity 0.4)\n\t\t\t(offset"), "{out}");
        assert_eq!(out.matches("(offset").count(), 1);
        assert!(out.contains("(xyz 0.5 0 0)") && out.contains("(xyz 0 0 90)"), "{out}");
        let heads: Vec<String> = model_children("(model \"a (b)\" (hide yes) (offset (xyz 0 0 0)))").into_iter().map(|c| c.0).collect();
        assert_eq!(heads, ["hide", "offset"]);
    }
}
