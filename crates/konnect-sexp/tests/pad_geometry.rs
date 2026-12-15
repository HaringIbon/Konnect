//! Review F-PAD1 / C-M2: a pad's copper is at its position plus the rotated
//! shape offset, its hole at its position. Checked against KiCad 10.0.8's own
//! answers for stock offset-pad footprints (`fixtures/offset_pads/`).

use konnect_sexp::bounds::{pad_bbox, pad_geometry};
use konnect_sexp::parse_sexp;

const BOARD: &str = include_str!("fixtures/offset_pads/offset_pads.kicad_pcb");
const KICAD: &str = include_str!("fixtures/offset_pads/offset_pads.kicad10.json");

fn close(a: (f64, f64), b: (f64, f64), tol: f64) -> bool {
    (a.0 - b.0).abs() <= tol && (a.1 - b.1).abs() <= tol
}

fn pair(v: &serde_json::Value, i: usize) -> (f64, f64) {
    (v[i].as_f64().unwrap(), v[i + 1].as_f64().unwrap())
}

/// Every copper pad of the board with its KiCad row.
fn pads() -> Vec<(String, konnect_sexp::bounds::PadGeometry, Option<(f64, f64, f64, f64)>, serde_json::Value)> {
    let tree = parse_sexp(BOARD).unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_str(KICAD).unwrap();
    let mut out = Vec::new();
    for fp in konnect_sexp::board::footprints(&tree) {
        let at = fp.find("at").unwrap();
        let (fx, fy, rot) = (at.get_f64(1).unwrap(), at.get_f64(2).unwrap(), at.get_f64(3).unwrap_or(0.0));
        let reference = fp
            .find_all("property")
            .into_iter()
            .find(|p| p.get(1).and_then(|n| n.as_str()) == Some("Reference"))
            .and_then(|p| p.get(2)?.as_str().map(str::to_string))
            .unwrap();
        for pad in fp.find_all("pad") {
            let copper = pad
                .find("layers")
                .and_then(|l| l.children())
                .unwrap()
                .iter()
                .filter_map(|c| c.as_str())
                .any(|l| l == "F.Cu" || l == "B.Cu" || l == "*.Cu");
            if !copper {
                continue;
            }
            let number = pad.get(1).and_then(|n| n.as_str()).unwrap().to_string();
            let geometry = pad_geometry(pad, fx, fy, rot).unwrap();
            let row = rows
                .iter()
                .find(|r| r["ref"] == reference.as_str() && r["pad"] == number.as_str() && close(pair(&r["pos"], 0), geometry.frame.anchor, 1e-6))
                .unwrap_or_else(|| panic!("no KiCad row for {reference}.{number} at {:?}", geometry.frame.anchor))
                .clone();
            out.push((format!("{reference}.{number}"), geometry, pad_bbox(pad, fx, fy, rot), row));
        }
    }
    out
}

#[test]
fn every_offset_pads_copper_is_where_kicad_puts_it_and_its_hole_stays_at_the_pad() {
    let pads = pads();
    assert_eq!(pads.len(), 115, "every copper pad of the board is checked");
    let mut offset = 0;
    for (name, geometry, _, row) in &pads {
        let shape_pos = pair(&row["shape_pos"], 0);
        assert!(close(geometry.frame.copper_center, shape_pos, 1e-6), "{name}: copper centre {:?}, KiCad ShapePos {shape_pos:?}", geometry.frame.copper_center);
        if geometry.frame.offset != (0.0, 0.0) {
            offset += 1;
        }
        match (&row["hole"], geometry.hole) {
            (serde_json::Value::Null, None) => {}
            (hole, Some((a, b, r))) => {
                let (ka, kb, kr) = (pair(hole, 0), pair(hole, 2), hole[4].as_f64().unwrap());
                assert!((close(a, ka, 1e-6) && close(b, kb, 1e-6)) || (close(a, kb, 1e-6) && close(b, ka, 1e-6)), "{name}: hole {a:?}-{b:?}, KiCad {ka:?}-{kb:?}");
                assert!((r - kr).abs() < 1e-6, "{name}: hole radius {r}, KiCad {kr}");
            }
            (hole, ours) => panic!("{name}: hole {ours:?}, KiCad {hole}"),
        }
    }
    assert!(offset >= 12, "the fixture exercises offset pads ({offset})");
}

#[test]
fn every_offset_pads_outline_spans_kicads_copper() {
    for (name, geometry, bbox, row) in pads() {
        let outline = geometry.outline();
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for (x, y) in &outline {
            (x0, y0, x1, y1) = (x0.min(*x), y0.min(*y), x1.max(*x), y1.max(*y));
        }
        let k = &row["bbox"];
        let kicad = (k[0].as_f64().unwrap(), k[1].as_f64().unwrap(), k[2].as_f64().unwrap(), k[3].as_f64().unwrap());
        // KiCad's polygon is ERROR_INSIDE (chords inside the arcs, at most
        // its 5 µm error); the outline samples arc extremes exactly; a
        // rotated round corner's extreme can lie between two samples.
        let tol = 0.02;
        assert!(
            (x0 - kicad.0).abs() < tol && (y0 - kicad.1).abs() < tol && (x1 - kicad.2).abs() < tol && (y1 - kicad.3).abs() < tol,
            "{name}: outline box {:?}, KiCad {kicad:?}",
            (x0, y0, x1, y1)
        );
        // The two computations of the same pad agree (the drift F-PAD1 found).
        let b = bbox.unwrap();
        assert!((b.0 - x0).abs() < tol && (b.1 - y0).abs() < tol && (b.2 - x1).abs() < tol && (b.3 - y1).abs() < tol, "{name}: pad_bbox {b:?}, outline {:?}", (x0, y0, x1, y1));
    }
}

/// A trapezoid's outline is its four corners, not the rectangle.
#[test]
fn a_trapezoid_pads_outline_is_its_four_corners() {
    let tree = parse_sexp("(pad \"1\" smd trapezoid (at 0 0) (size 2 1) (rect_delta 0 0.4) (layers \"F.Cu\"))").unwrap();
    let g = pad_geometry(&tree, 10.0, 10.0, 0.0).unwrap();
    let outline = g.outline();
    assert_eq!(outline.len(), 4);
    let xs: Vec<f64> = outline.iter().map(|p| p.0).collect();
    assert!(xs.iter().any(|x| (x - 8.8).abs() < 1e-9) && xs.iter().any(|x| (x - 9.2).abs() < 1e-9), "{outline:?}");
    let bbox = pad_bbox(&tree, 10.0, 10.0, 0.0).unwrap();
    assert!((bbox.0 - 8.8).abs() < 1e-9 && (bbox.2 - 11.2).abs() < 1e-9, "{bbox:?}");
}

/// Review H-1: every corner of a trapezoid where KiCad 10.0.8 puts it
/// (`fixtures/trapezoid/`, the reviewer's `trap_oracle.py`): delta along x
/// and along y, pad and footprint rotation, a shape offset. The old test
/// checked only the x extents, which are the same mirrored.
#[test]
fn every_trapezoid_corner_is_where_kicad_puts_it() {
    let board = include_str!("fixtures/trapezoid/trap_board.kicad_pcb");
    let rows: Vec<serde_json::Value> = serde_json::from_str(include_str!("fixtures/trapezoid/trap_kicad.json")).unwrap();
    let tree = parse_sexp(board).unwrap();
    let mut checked = 0;
    for fp in konnect_sexp::board::footprints(&tree) {
        let at = fp.find("at").unwrap();
        let (fx, fy, rot) = (at.get_f64(1).unwrap(), at.get_f64(2).unwrap(), at.get_f64(3).unwrap_or(0.0));
        let reference = fp
            .find_all("property")
            .into_iter()
            .find(|p| p.get(1).and_then(|n| n.as_str()) == Some("Reference"))
            .and_then(|p| p.get(2)?.as_str().map(str::to_string))
            .unwrap();
        if !reference.starts_with('T') {
            continue;
        }
        let row = rows.iter().find(|r| r["ref"] == reference.as_str()).unwrap();
        let kicad: Vec<(f64, f64)> = row["poly"].as_array().unwrap().iter().map(|p| (p[0].as_f64().unwrap(), p[1].as_f64().unwrap())).collect();
        let pad = fp.find("pad").unwrap();
        let ours = pad_geometry(pad, fx, fy, rot).unwrap().outline();
        assert_eq!(ours.len(), 4, "{reference}");
        for o in &ours {
            assert!(kicad.iter().any(|k| close(*o, *k, 1e-4)), "{reference}: corner {o:?} is not one of KiCad's {kicad:?} (ours {ours:?})");
        }
        for k in &kicad {
            assert!(ours.iter().any(|o| close(*o, *k, 1e-4)), "{reference}: KiCad's corner {k:?} missing from {ours:?}");
        }
        let b = pad_bbox(pad, fx, fy, rot).unwrap();
        let kb = row["bbox"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect::<Vec<_>>();
        assert!((b.0 - kb[0]).abs() < 1e-4 && (b.1 - kb[1]).abs() < 1e-4 && (b.2 - kb[2]).abs() < 1e-4 && (b.3 - kb[3]).abs() < 1e-4, "{reference}: pad_bbox {b:?}, KiCad {kb:?}");
        checked += 1;
    }
    assert_eq!(checked, 5);
}

/// Review 2b2 L-5 (kills R-M7): an oval drill is a slot along its longer
/// side, turned with the pad and the footprint, centred on the pad
/// position (not the shape offset). KiCad 10.0.8's
/// `GetEffectiveHoleShape` for six pads (`fixtures/slots/slot_oracle.py`).
#[test]
fn every_oval_drill_slot_is_where_kicad_puts_it() {
    let board = include_str!("fixtures/slots/slot_board.kicad_pcb");
    let rows: Vec<serde_json::Value> = serde_json::from_str(include_str!("fixtures/slots/slot_kicad.json")).unwrap();
    let tree = parse_sexp(board).unwrap();
    let mut checked = 0;
    for fp in konnect_sexp::board::footprints(&tree) {
        let at = fp.find("at").unwrap();
        let (fx, fy, rot) = (at.get_f64(1).unwrap(), at.get_f64(2).unwrap(), at.get_f64(3).unwrap_or(0.0));
        let reference = fp
            .find_all("property")
            .into_iter()
            .find(|p| p.get(1).and_then(|n| n.as_str()) == Some("Reference"))
            .and_then(|p| p.get(2)?.as_str().map(str::to_string))
            .unwrap();
        let row = rows.iter().find(|r| r["ref"] == reference.as_str()).unwrap();
        let (ka, kb, kr) = (pair(&row["a"], 0), pair(&row["b"], 0), row["r"].as_f64().unwrap());
        let (a, b, r) = pad_geometry(fp.find("pad").unwrap(), fx, fy, rot).unwrap().hole.unwrap();
        assert!((close(a, ka, 1e-4) && close(b, kb, 1e-4)) || (close(a, kb, 1e-4) && close(b, ka, 1e-4)), "{reference}: slot {a:?}-{b:?}, KiCad {ka:?}-{kb:?}");
        assert!((r - kr).abs() < 1e-6, "{reference}: radius {r}, KiCad {kr}");
        checked += 1;
    }
    assert_eq!(checked, 6);
}
