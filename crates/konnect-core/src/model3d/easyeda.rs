//! LCSC/EasyEDA component records: the 3D model's uuid and the orientation
//! EasyEDA declares for it (Pass 36).
//!
//! `https://easyeda.com/api/products/<C#>/components` answers with the
//! component (`result`), whose `packageDetail.dataStr.shape` lists the
//! footprint's primitives as `~`-separated strings. Two of them matter here:
//!
//! - `SVGNODE~{json}` with `attrs.c_etype == "outline3D"`: the 3D model.
//!   `attrs.uuid` names the STEP at `https://modules.easyeda.com/qAxj6KHrDKw4blvCG8QJPs7Y/<uuid>`;
//!   `attrs.c_rotation` is "rx,ry,rz" in degrees.
//! - `PAD~shape~x~y~w~h~layer~net~number~…`: the footprint's pads, in canvas
//!   units of 10 mil (0.254 mm), Y down, around `head.x`/`head.y`.
//!
//! Observed on the stored records (docdb `easyeda-c12074-component`,
//! `easyeda-c621425-component`): the model of C621425 (LAN8742A, VQFN-24)
//! has its EP pin-1 chamfer at the top-left of its own frame and EasyEDA's
//! footprint has pin 1 at the bottom-left; `c_rotation` z = 90 brings one to
//! the other only as a counter-clockwise turn seen from above. So EasyEDA's
//! z rotation is counter-clockwise, while KiCad's `(rotate)` is applied
//! negated (clockwise). The record and the STEP are only ever used to break
//! a tie between rotations that fit the pads equally well.

use anyhow::{bail, Context, Result};
use serde_json::Value;

/// EasyEDA canvas unit in mm (10 mil).
pub const CANVAS_UNIT_MM: f64 = 0.254;

/// The STEP endpoint EasyEDA's own client uses for a model uuid.
pub fn step_url(uuid: &str) -> String {
    format!("https://modules.easyeda.com/qAxj6KHrDKw4blvCG8QJPs7Y/{uuid}")
}

/// The component record endpoint for an LCSC part number.
pub fn component_url(lcsc: &str) -> String {
    format!("https://easyeda.com/api/products/{lcsc}/components?version=6.4.19.5")
}

/// A valid LCSC part number: `C` followed by digits.
pub fn valid_lcsc(s: &str) -> bool {
    s.len() >= 2 && s.len() <= 12 && s.starts_with('C') && s[1..].bytes().all(|b| b.is_ascii_digit())
}

#[derive(Debug, Clone, PartialEq)]
pub struct EasyPad {
    pub number: String,
    /// Relative to the footprint origin, mm, Y down.
    pub at: (f64, f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Component {
    pub lcsc: String,
    pub title: String,
    pub manufacturer_part: Option<String>,
    pub manufacturer: Option<String>,
    pub package: Option<String>,
    pub model_uuid: String,
    pub model_title: Option<String>,
    pub model_rotation: [f64; 3],
    pub pads: Vec<EasyPad>,
    /// EasyEDA's licence text for its official library, kept with provenance.
    pub license: Option<String>,
}

/// Parse a component record.
pub fn parse_component(json: &Value, lcsc: &str) -> Result<Component> {
    if json.get("success").and_then(Value::as_bool) == Some(false) {
        bail!("EasyEDA answered success=false for {lcsc}");
    }
    let r = json.get("result").context("EasyEDA record has no result")?;
    if r.is_null() {
        bail!("EasyEDA has no component for {lcsc}");
    }
    let number = r.pointer("/lcsc/number").and_then(Value::as_str).or_else(|| r.pointer("/szlcsc/number").and_then(Value::as_str));
    if let Some(n) = number {
        if n != lcsc {
            bail!("EasyEDA answered for {n}, not {lcsc}");
        }
    }
    let para = r.pointer("/dataStr/head/c_para");
    let s = |v: Option<&Value>, k: &str| v.and_then(|p| p.get(k)).and_then(Value::as_str).map(str::to_string);
    let pkg = r.pointer("/packageDetail/dataStr").context("EasyEDA record has no footprint (packageDetail)")?;
    let ox = pkg.pointer("/head/x").and_then(as_f64).unwrap_or(0.0);
    let oy = pkg.pointer("/head/y").and_then(as_f64).unwrap_or(0.0);
    let shapes = pkg.get("shape").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut model = None;
    let mut pads = Vec::new();
    for sh in shapes.iter().filter_map(Value::as_str) {
        if let Some(rest) = sh.strip_prefix("SVGNODE~") {
            let Ok(node) = serde_json::from_str::<Value>(rest) else { continue };
            let attrs = &node["attrs"];
            if attrs["c_etype"].as_str() == Some("outline3D") {
                let rot: Vec<f64> = attrs["c_rotation"].as_str().unwrap_or("0,0,0").split(',').map(|v| v.trim().parse().unwrap_or(0.0)).collect();
                model = Some((
                    attrs["uuid"].as_str().unwrap_or_default().to_string(),
                    attrs["title"].as_str().map(str::to_string),
                    [rot.first().copied().unwrap_or(0.0), rot.get(1).copied().unwrap_or(0.0), rot.get(2).copied().unwrap_or(0.0)],
                ));
            }
        } else if let Some(rest) = sh.strip_prefix("PAD~") {
            let f: Vec<&str> = rest.split('~').collect();
            let (Some(x), Some(y), Some(num)) = (f.get(1).and_then(|v| v.parse::<f64>().ok()), f.get(2).and_then(|v| v.parse::<f64>().ok()), f.get(7)) else {
                continue;
            };
            pads.push(EasyPad { number: num.to_string(), at: ((x - ox) * CANVAS_UNIT_MM, (y - oy) * CANVAS_UNIT_MM) });
        }
    }
    let Some((uuid, model_title, model_rotation)) = model else {
        bail!("EasyEDA's footprint for {lcsc} has no 3D model");
    };
    if uuid.len() < 8 || !uuid.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("EasyEDA's 3D model uuid for {lcsc} is not a hex id: {uuid:?}");
    }
    Ok(Component {
        lcsc: lcsc.to_string(),
        title: r.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
        manufacturer_part: s(para, "Manufacturer Part"),
        manufacturer: s(para, "Manufacturer"),
        package: s(para, "package"),
        model_uuid: uuid,
        model_title,
        model_rotation,
        pads,
        license: r.pointer("/dataStr/head/license").and_then(Value::as_str).map(str::to_string),
    })
}

fn as_f64(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// The counter-clockwise turn (degrees, a multiple of 90) that carries
/// EasyEDA's footprint onto KiCad's, from pads with the same number.
/// `kicad` pads are front-equivalent local coordinates (Y down). Returns the
/// turn, its RMS residual after the best translation, and the pad count.
pub fn footprint_turn(easy: &[EasyPad], kicad: &[(String, (f64, f64))]) -> Option<(f64, f64, usize)> {
    let pairs: Vec<((f64, f64), (f64, f64))> = easy
        .iter()
        .filter_map(|e| {
            let mine: Vec<&(f64, f64)> = kicad.iter().filter(|(n, _)| *n == e.number).map(|(_, p)| p).collect();
            (mine.len() == 1 && easy.iter().filter(|o| o.number == e.number).count() == 1).then(|| (e.at, *mine[0]))
        })
        .collect();
    if pairs.len() < 2 {
        return None;
    }
    let mut best: Option<(f64, f64, usize)> = None;
    for turn in [0.0f64, 90.0, 180.0, 270.0] {
        // Counter-clockwise on screen in Y-down coordinates.
        let rot = |(x, y): (f64, f64)| konnect_sexp::geometry::transform_pad(x, y, 0.0, 0.0, turn);
        let n = pairs.len() as f64;
        let (mut tx, mut ty) = (0.0, 0.0);
        for (e, k) in &pairs {
            let r = rot(*e);
            tx += k.0 - r.0;
            ty += k.1 - r.1;
        }
        let (tx, ty) = (tx / n, ty / n);
        let rms = (pairs
            .iter()
            .map(|(e, k)| {
                let r = rot(*e);
                (r.0 + tx - k.0).powi(2) + (r.1 + ty - k.1).powi(2)
            })
            .sum::<f64>()
            / n)
            .sqrt();
        if best.map_or(true, |b| rms < b.1) {
            best = Some((turn, rms, pairs.len()));
        }
    }
    best
}

/// The KiCad `(rotate)` z that the EasyEDA record implies for its model on a
/// KiCad footprint turned `turn` degrees counter-clockwise from EasyEDA's.
pub fn kicad_rotation_hint(model_rotation_z: f64, turn: f64) -> f64 {
    let r = (-(model_rotation_z + turn)).rem_euclid(360.0);
    if r == 0.0 || (r - 360.0).abs() < 1e-9 { 0.0 } else { r }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(rot: &str) -> Value {
        json!({"success": true, "result": {
            "title": "X_C1", "lcsc": {"number": "C1"},
            "dataStr": {"head": {"c_para": {"Manufacturer Part": "X", "package": "P"}, "license": "L"}},
            "packageDetail": {"dataStr": {"head": {"x": 4000, "y": 3000}, "shape": [
                format!("SVGNODE~{}", json!({"attrs": {"c_etype": "outline3D", "uuid": "0123456789abcdef", "title": "M", "c_rotation": rot}})),
                "PAD~RECT~3990~3000~2~2~1~~1~0~~0~id1~0~~Y~0~~~",
                "PAD~RECT~4010~3000~2~2~1~~2~0~~0~id2~0~~Y~0~~~"
            ]}}
        }})
    }

    #[test]
    fn parses_model_uuid_rotation_and_pads() {
        let c = parse_component(&record("0,0,90"), "C1").unwrap();
        assert_eq!(c.model_uuid, "0123456789abcdef");
        assert_eq!(c.model_rotation, [0.0, 0.0, 90.0]);
        assert_eq!(c.pads.len(), 2);
        assert!((c.pads[0].at.0 + 2.54).abs() < 1e-9);
        assert_eq!(c.manufacturer_part.as_deref(), Some("X"));
    }

    #[test]
    fn refuses_a_record_for_another_part_or_without_model() {
        assert!(parse_component(&record("0,0,0"), "C2").is_err());
        let mut r = record("0,0,0");
        r["result"]["packageDetail"]["dataStr"]["shape"] = json!(["PAD~RECT~3990~3000~2~2~1~~1~0~~0~id1"]);
        assert!(parse_component(&r, "C1").unwrap_err().to_string().contains("no 3D model"));
        assert!(parse_component(&json!({"success": true, "result": null}), "C1").is_err());
    }

    #[test]
    fn footprint_turn_by_pad_numbers() {
        let easy = vec![EasyPad { number: "1".into(), at: (-1.0, 2.0) }, EasyPad { number: "2".into(), at: (1.0, 2.0) }, EasyPad { number: "3".into(), at: (1.0, -2.0) }];
        // KiCad's has pin 1 where EasyEDA's turned 90° counter-clockwise puts it.
        let kicad: Vec<(String, (f64, f64))> = easy
            .iter()
            .map(|e| (e.number.clone(), konnect_sexp::geometry::transform_pad(e.at.0, e.at.1, 0.0, 0.0, 90.0)))
            .collect();
        let (turn, rms, n) = footprint_turn(&easy, &kicad).unwrap();
        assert_eq!((turn, n), (90.0, 3));
        assert!(rms < 1e-9);
        assert_eq!(kicad_rotation_hint(90.0, 0.0), 270.0);
        assert_eq!(kicad_rotation_hint(180.0, 0.0), 180.0);
    }

    #[test]
    fn lcsc_numbers_are_checked() {
        assert!(valid_lcsc("C12074"));
        assert!(!valid_lcsc("c12074"));
        assert!(!valid_lcsc("C12/../x"));
        assert!(!valid_lcsc("C"));
    }
}
