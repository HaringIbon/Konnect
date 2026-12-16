//! Review G-M1: a board item that KiCad sends with fields Konnect does not
//! edit (10.0.8's teardrop, free-via flag, zone-layer overrides, embedded
//! files, variants, unit info, and a field no KiCad declares yet) goes back
//! with every one of them when a tool edits the item and sends it back.

use crate::tools::commit_outcome_tests::FakeBoard;
use crate::tools::pass31_tests::{call, handler_with};
use konnect_ipc::builders::pack_any;
use konnect_ipc::gen::kiapi;
use prost::Message;
use serde_json::json;

/// Field 30 of the message, which no KiCad declares yet (a later KiCad's
/// field): one length-delimited entry of two bytes.
const UNKNOWN_30: [u8; 5] = [0xf2, 0x01, 0x02, 0x08, 0x03];

fn with_unknown(mut any: prost_types::Any) -> prost_types::Any {
    any.value.extend_from_slice(&UNKNOWN_30);
    any
}

fn board_file(dir: &std::path::Path) -> std::path::PathBuf {
    let board = dir.join("t.kicad_pcb");
    std::fs::write(&board, crate::tools::pass31_tests::two_part_board()).unwrap();
    board
}

#[tokio::test]
async fn lock_routing_keeps_a_vias_teardrop_free_flag_and_unknown_fields() {
    use kiapi::board::types as b;
    let dir = tempfile::tempdir().unwrap();
    let board = board_file(dir.path());
    let mut via = konnect_ipc::builders::build_via("A", 1, 15.0, 12.0, 0.3, 0.6);
    via.id = Some(kiapi::common::types::Kiid { value: "v-1".into() });
    via.is_free = true;
    via.teardrop = Some(b::PadTeardropSettings { mode: b::PadTeardropMode::PtmEnabled as i32, curved_edges: true, best_length_ratio: 0.5, ..Default::default() });
    via.zone_layer_overrides = vec![b::ZoneLayerOverrideEntry { layer: b::BoardLayer::BlFCu as i32, r#override: b::ZoneLayerOverride::ZloForceFlashed as i32 }];
    let fake = FakeBoard::new(&crate::tools::pass31_tests::two_part_board(), &["A"], vec![with_unknown(pack_any(&via, "kiapi.board.types.Via"))]);
    let server = fake.serve(&board);
    let h = handler_with("", server.address()).await;
    let (err, body) = call(&h, "lock_routing", json!({"board": board, "locked": true})).await;
    assert!(!err, "{body}");
    let sent = fake.items.lock().unwrap()[0].clone();
    let back = b::Via::decode(sent.value.as_slice()).unwrap();
    assert_eq!(back.locked, kiapi::common::types::LockedState::LsLocked as i32, "the edit");
    assert!(back.is_free, "free via kept: {back:?}");
    let td = back.teardrop.expect("teardrop kept");
    assert!(td.mode == b::PadTeardropMode::PtmEnabled as i32 && td.curved_edges && td.best_length_ratio == 0.5);
    assert_eq!(back.zone_layer_overrides.len(), 1);
    assert!(sent.value.windows(UNKNOWN_30.len()).any(|w| w == UNKNOWN_30), "a later KiCad's field kept");
}

#[tokio::test]
async fn set_footprint_text_keeps_embedded_files_variants_units_and_unknown_fields() {
    use kiapi::board::types as b;
    let dir = tempfile::tempdir().unwrap();
    let board = board_file(dir.path());
    let field = |name: &str, text: &str| b::Field {
        name: name.into(),
        text: Some(b::BoardText { text: Some(kiapi::common::types::Text { text: text.into(), ..Default::default() }), ..Default::default() }),
        visible: true,
        ..Default::default()
    };
    let fp = b::FootprintInstance {
        id: Some(kiapi::common::types::Kiid { value: "fp-1".into() }),
        layer: b::BoardLayer::BlFCu as i32,
        reference_field: Some(field("Reference", "R1")),
        value_field: Some(field("Value", "10k")),
        embedded_files: Some(kiapi::common::types::EmbeddedFiles {
            files: vec![kiapi::common::types::EmbeddedFile { name: "model.step".into(), ..Default::default() }],
            ..Default::default()
        }),
        variants: vec![b::FootprintVariant { name: "lite".into(), do_not_populate: true, ..Default::default() }],
        symbol_units: vec![b::FootprintUnitInfo { name: "A".into(), pin_numbers: vec!["1".into(), "2".into()] }],
        ..Default::default()
    };
    let fake = FakeBoard::new(&crate::tools::pass31_tests::two_part_board(), &["A"], vec![with_unknown(pack_any(&fp, "kiapi.board.types.FootprintInstance"))]);
    let server = fake.serve(&board);
    let h = handler_with("", server.address()).await;
    let (err, body) = call(&h, "set_footprint_text", json!({"board": board, "references": ["R1"], "thickness_mm": 0.15})).await;
    assert!(!err, "{body}");
    let sent = fake.items.lock().unwrap()[0].clone();
    let back = b::FootprintInstance::decode(sent.value.as_slice()).unwrap();
    let stroke = back.reference_field.as_ref().and_then(|f| f.text.as_ref()).and_then(|t| t.text.as_ref()).and_then(|t| t.attributes.as_ref()).and_then(|a| a.stroke_width.as_ref()).map(|d| d.value_nm);
    assert_eq!(stroke, Some(150_000), "the edit");
    assert_eq!(back.embedded_files.expect("embedded files kept").files[0].name, "model.step");
    assert_eq!(back.variants.len(), 1, "variants kept, once: {:?}", back.variants);
    assert!(back.variants[0].do_not_populate);
    assert_eq!(back.symbol_units[0].pin_numbers, vec!["1", "2"]);
    assert!(sent.value.windows(UNKNOWN_30.len()).any(|w| w == UNKNOWN_30), "a later KiCad's field kept");
}

/// Review G-M3 (rest): set_footprint_attributes sets KiCad's "not in
/// schematic" flag (and the two exclude flags) on the named footprint only,
/// keeps every other field, and a dry run sends nothing.
#[tokio::test]
async fn set_footprint_attributes_marks_a_fiducial_board_only_and_keeps_the_rest() {
    use kiapi::board::types as b;
    let dir = tempfile::tempdir().unwrap();
    let board = board_file(dir.path());
    let field = |name: &str, text: &str| b::Field {
        name: name.into(),
        text: Some(b::BoardText { text: Some(kiapi::common::types::Text { text: text.into(), ..Default::default() }), ..Default::default() }),
        visible: true,
        ..Default::default()
    };
    let fp = |id: &str, reference: &str| b::FootprintInstance {
        id: Some(kiapi::common::types::Kiid { value: id.into() }),
        layer: b::BoardLayer::BlFCu as i32,
        reference_field: Some(field("Reference", reference)),
        value_field: Some(field("Value", "Fiducial")),
        attributes: Some(b::FootprintAttributes { exempt_from_courtyard_requirement: true, ..Default::default() }),
        variants: vec![b::FootprintVariant { name: "lite".into(), ..Default::default() }],
        ..Default::default()
    };
    let items = vec![with_unknown(pack_any(&fp("fp-1", "FID1"), "kiapi.board.types.FootprintInstance")), pack_any(&fp("fp-2", "FID2"), "kiapi.board.types.FootprintInstance")];
    let fake = FakeBoard::new(&crate::tools::pass31_tests::two_part_board(), &["A"], items);
    let server = fake.serve(&board);
    let h = handler_with("", server.address()).await;
    let (err, body) = call(&h, "set_footprint_attributes", json!({"board": board, "references": ["FID1"], "board_only": true, "exclude_from_bom": true, "dry_run": true})).await;
    assert!(!err, "{body}");
    assert_eq!(body["footprints"][0]["after"]["board_only"], true, "{body}");
    assert!(fake.commits.lock().unwrap().is_empty(), "a dry run commits nothing");
    let (err, body) = call(&h, "set_footprint_attributes", json!({"board": board, "references": ["FID1"], "board_only": true, "exclude_from_bom": true})).await;
    assert!(!err, "{body}");
    assert_eq!(body["count"], 1, "{body}");
    assert_eq!(fake.commits.lock().unwrap().len(), 1, "one commit: {:?}", fake.commits.lock().unwrap());
    let stored = fake.items.lock().unwrap().clone();
    let of = |i: usize| b::FootprintInstance::decode(stored[i].value.as_slice()).unwrap();
    assert!(!of(1).attributes.unwrap().not_in_schematic, "FID2 is not touched");
    let sent = vec![stored[0].clone()];
    let back = of(0);
    let a = back.attributes.unwrap();
    assert!(a.not_in_schematic && a.exclude_from_bill_of_materials && !a.exclude_from_position_files, "{a:?}");
    assert!(a.exempt_from_courtyard_requirement, "an attribute the edit does not set is kept");
    assert_eq!(back.variants.len(), 1);
    assert!(sent[0].value.windows(UNKNOWN_30.len()).any(|w| w == UNKNOWN_30), "a later KiCad's field kept");
    let (err, body) = call(&h, "set_footprint_attributes", json!({"board": board, "references": ["NOPE"], "board_only": true})).await;
    assert!(err || body.to_string().contains("NOPE"), "an unknown reference is refused: {body}");
}

/// Review G-M1: every place that decodes an item KiCad sent, edits it and
/// packs it again uses `wire::pack_keeping_unknown`. The scan lists each
/// `pack_any` of a variable decoded in the 60 lines before it, outside test
/// modules; the allowed ones are items Konnect built itself.
#[test]
fn every_decode_edit_send_of_a_kicad_item_keeps_unknown_fields() {
    // (file, variable): why its bytes are Konnect's, not KiCad's.
    let allowed: &[(&str, &str, &str)] = &[
        ("tools/pcb_components.rs", "pad", "a pad of the clean library footprint Konnect built; only KiCad's id, net and lock are copied in"),
        ("tools/pcb_footprint_update.rs", "pad", "a pad of the footprint Konnect built from the library"),
        ("tools/pcb_footprint_update.rs", "text", "a text of the footprint Konnect built from the library"),
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") && !path.to_string_lossy().contains("test") {
                files.push(path);
            }
        }
    }
    let mut found = Vec::new();
    let mut unprotected = Vec::new();
    for path in files {
        let rel = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let in_test_module = |i: usize| {
            let start = (0..i).rev().find(|&j| lines[j] == "#[cfg(test)]" && lines.get(j + 1).is_some_and(|l| l.starts_with("mod ") || l.starts_with("pub(crate) mod ")));
            start.is_some_and(|j| (j + 1..lines.len()).find(|&k| lines[k] == "}").is_none_or(|k| k > i))
        };
        for (i, line) in lines.iter().enumerate() {
            let Some(at) = line.find("pack_any(&") else { continue };
            let var: String = line[at + "pack_any(&".len()..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let window = lines[i.saturating_sub(60)..i].join("\n");
            let decoded = [format!("let mut {var} ="), format!("Ok(mut {var}) ="), format!("Some(mut {var}) =")]
                .iter()
                .any(|p| window.lines().any(|l| l.contains(p.as_str()) && l.contains("decode(")));
            if !decoded || in_test_module(i) {
                continue;
            }
            found.push(format!("{rel}:{} {var}", i + 1));
            if !allowed.iter().any(|(f, v, _)| *f == rel && *v == var) {
                unprotected.push(format!("{rel}:{} pack_any(&{var}, ..) of a decoded KiCad item", i + 1));
            }
        }
    }
    assert!(found.len() >= allowed.len(), "the scan finds the allowed sites: {found:?}");
    assert!(unprotected.is_empty(), "use konnect_ipc::wire::pack_keeping_unknown: {unprotected:#?}");
}
