//! The board side of a pin swap (Pass 29): pad nets, and the copper attached
//! to swapped pads when the caller asked for it to be ripped up.
//!
//! - Live (KiCad holds the board): one commit "Swap pins", footprint pad nets
//!   through `UpdateItems` (as `update_pcb_from_schematic` reassigns pads)
//!   and the ripped copper through `DeleteItems`, so one Ctrl-Z undoes it.
//! - Closed board: the pad `(net …)` tokens and the ripped blocks are edited
//!   in the saved text, revision-checked (`write_atomic_if_unchanged`; KiCad's
//!   editor lock refuses it). The `HeldBoard` exception is never used.
//!
//! Both read the result back: every changed pad must carry its new net and
//! every ripped item must be gone.

use super::PadKey;
use anyhow::{bail, Context, Result};
use konnect_sexp::writer::{find_balanced_block, find_block_starts, find_block_with_leading_whitespace, SexpEdit};
use std::collections::{BTreeMap, BTreeSet};

/// The board edit: each changed pad's new net (always a name: a free pad
/// gets KiCad's `unconnected-(…)` net) and the KIIDs of the copper to delete.
#[derive(Debug, Clone, Default)]
pub(crate) struct BoardEdit {
    pub pads: BTreeMap<PadKey, String>,
    pub rip: BTreeSet<String>,
}

/// Every pad's net in a board text.
pub(crate) fn pad_nets(content: &str) -> Result<BTreeMap<PadKey, Option<String>>> {
    let tree = konnect_sexp::parse_sexp(content).context("parse the board")?;
    Ok(crate::tools::fanout::copper_pads(&tree).into_iter().map(|p| ((p.reference, p.number), p.net)).collect())
}

fn quote(net: &str) -> String {
    format!("\"{}\"", net.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The saved-file edit.
pub(crate) fn edit_text(content: &str, edit: &BoardEdit) -> Result<String> {
    let mut edits: Vec<SexpEdit> = Vec::new();
    let mut done: BTreeSet<PadKey> = BTreeSet::new();
    for start in find_block_starts(content, "footprint") {
        let Some((s, e)) = find_balanced_block(content, start) else { continue };
        let block = &content[s..e];
        let Ok(node) = konnect_sexp::parse_sexp(block) else { continue };
        let reference = node
            .find_all("property")
            .into_iter()
            .find(|p| p.get(1).and_then(|n| n.as_str()) == Some("Reference"))
            .and_then(|p| p.get(2).and_then(|n| n.as_str()).map(str::to_string))
            .unwrap_or_default();
        if !edit.pads.keys().any(|(r, _)| *r == reference) {
            continue;
        }
        for pad_start in find_block_starts(block, "pad") {
            let Some((ps, pe)) = find_balanced_block(block, pad_start) else { continue };
            let pad = &block[ps..pe];
            let number = konnect_sexp::parse_sexp(pad).ok().and_then(|n| n.get(1).and_then(|x| x.as_str()).map(str::to_string)).unwrap_or_default();
            let key = (reference.clone(), number);
            let Some(net) = edit.pads.get(&key) else { continue };
            let replacement = format!("(net {})", quote(net));
            match find_block_starts(pad, "net").into_iter().next().and_then(|n| find_balanced_block(pad, n)) {
                Some((ns, ne)) => edits.push(SexpEdit::replace(s + ps + ns, s + ps + ne, replacement)),
                None => {
                    let at = pad.rfind("(uuid").unwrap_or(pad.len() - 1);
                    edits.push(SexpEdit::insert(s + ps + at, format!("{replacement} ")));
                }
            }
            done.insert(key);
        }
    }
    let missing: Vec<String> = edit.pads.keys().filter(|k| !done.contains(*k)).map(|(r, p)| format!("{r}.{p}")).collect();
    if !missing.is_empty() {
        bail!("the board has no pad {}", missing.join(", "));
    }
    for uuid in &edit.rip {
        let tag = format!("(uuid \"{uuid}\")");
        let Some(at) = content.find(&tag) else { bail!("no copper item with KIID {uuid}") };
        let block = ["segment", "arc", "via"]
            .iter()
            .filter_map(|t| konnect_sexp::writer::find_enclosing_block(content, t, at))
            .min_by_key(|(s, e)| e - s)
            .ok_or_else(|| anyhow::anyhow!("KIID {uuid} is not a track, arc or via"))?;
        let (ws, we) = find_block_with_leading_whitespace(content, block.0).unwrap_or(block);
        edits.push(SexpEdit::delete(ws, we));
    }
    let out = konnect_sexp::writer::apply_edits(content.to_string(), edits);
    konnect_sexp::parse_sexp(&out).context("the edited board would not parse")?;
    Ok(out)
}

/// Check a board text against the edit: new nets on every changed pad, no
/// ripped item left.
pub(crate) fn check_text(content: &str, edit: &BoardEdit) -> Result<()> {
    let nets = pad_nets(content)?;
    let wrong: Vec<String> = edit
        .pads
        .iter()
        .filter(|(k, n)| nets.get(*k).cloned().flatten().as_deref() != Some(n.as_str()))
        .map(|((r, p), n)| format!("{r}.{p} has {:?}, not {n}", nets.get(&(r.clone(), p.clone())).cloned().flatten()))
        .collect();
    if !wrong.is_empty() {
        bail!("read-back: {}", wrong.join("; "));
    }
    let left: Vec<&String> = edit.rip.iter().filter(|u| content.contains(&format!("(uuid \"{u}\")"))).collect();
    if !left.is_empty() {
        bail!("read-back: {} ripped item(s) still present", left.len());
    }
    Ok(())
}

/// The live edit, in one KiCad commit, then read back.
pub(crate) fn apply_live(client: &konnect_ipc::KiCadIpcClient, document: konnect_ipc::gen::kiapi::common::types::DocumentSpecifier, edit: &BoardEdit) -> Result<()> {
    use konnect_ipc::gen::kiapi;
    use kiapi::common::types::KiCadObjectType as ObjectType;
    use prost::Message;
    let codes: BTreeMap<String, i32> = client.get_nets_in(document.clone())?.into_iter().map(|n| (n.name, n.netcode)).collect();
    let mut updates = Vec::new();
    let mut seen: BTreeSet<PadKey> = BTreeSet::new();
    for item in client.get_items_in(document.clone(), ObjectType::KotPcbFootprint)? {
        let mut fp = kiapi::board::types::FootprintInstance::decode(item.value.as_slice()).context("KiCad returned an invalid footprint")?;
        let reference = fp.reference_field.as_ref().and_then(|f| f.text.as_ref()).and_then(|t| t.text.as_ref()).map(|t| t.text.clone()).unwrap_or_default();
        if !edit.pads.keys().any(|(r, _)| *r == reference) {
            continue;
        }
        let Some(definition) = fp.definition.as_mut() else { bail!("footprint {reference} has no definition") };
        let mut changed = false;
        for child in &mut definition.items {
            if !konnect_ipc::builders::any_is(child, "kiapi.board.types.Pad") {
                continue;
            }
            let mut pad = kiapi::board::types::Pad::decode(child.value.as_slice()).with_context(|| format!("footprint {reference} has a pad Konnect cannot read"))?;
            let key = (reference.clone(), pad.number.clone());
            if let Some(net) = edit.pads.get(&key) {
                pad.net = Some(kiapi::board::types::Net { code: codes.get(net).map(|&value| kiapi::board::types::NetCode { value }), name: net.clone() });
                // Keep the pad fields the vendored proto lacks (Pass 30).
                let mut packed = konnect_ipc::builders::pack_any(&pad, "kiapi.board.types.Pad");
                packed.value = konnect_ipc::wire::carry_unknown_fields(&child.value, packed.value, konnect_ipc::wire::PAD_MAX_KNOWN_FIELD)?;
                *child = packed;
                seen.insert(key);
                changed = true;
            }
        }
        if changed {
            let mut packed = konnect_ipc::builders::pack_any(&fp, "kiapi.board.types.FootprintInstance");
            packed.value = konnect_ipc::wire::carry_unknown_fields(&item.value, packed.value, konnect_ipc::wire::FOOTPRINT_INSTANCE_MAX_KNOWN_FIELD)?;
            updates.push(packed);
        }
    }
    let missing: Vec<String> = edit.pads.keys().filter(|k| !seen.contains(*k)).map(|(r, p)| format!("{r}.{p}")).collect();
    if !missing.is_empty() {
        bail!("the live board has no pad {}", missing.join(", "));
    }
    let ids: Vec<String> = edit.rip.iter().cloned().collect();
    client.run_commit("Swap pins", |c| {
        c.update_items_in(document.clone(), updates.clone())?;
        if !ids.is_empty() {
            c.delete_items_in(document.clone(), ids.clone())?;
        }
        Ok(())
    })?;
    // Read back from KiCad itself.
    let text = client.save_document_to_string_in(document)?;
    check_text(&text, edit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOARD: &str = r#"(kicad_pcb (version 20260206)
	(footprint "QFP" (layer "F.Cu") (at 10 10)
		(property "Reference" "U1")
		(pad "1" smd rect (at 0 0) (size 0.3 1) (layers "F.Cu") (net "/A") (uuid "p1"))
		(pad "2" smd rect (at 0.5 0) (size 0.3 1) (layers "F.Cu") (net "unconnected-(U1-PA1-Pad2)") (uuid "p2"))
		(pad "3" smd rect (at 1 0) (size 0.3 1) (layers "F.Cu") (uuid "p3"))
	)
	(segment (start 10 10) (end 12 10) (width 0.2) (layer "F.Cu") (net "/A") (uuid "s1"))
	(via (at 12 10) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "/A") (uuid "v1"))
)"#;

    #[test]
    fn the_file_edit_changes_pad_nets_and_rips_named_copper_only() {
        let mut edit = BoardEdit::default();
        edit.pads.insert(("U1".into(), "1".into()), "unconnected-(U1-PA0-Pad1)".into());
        edit.pads.insert(("U1".into(), "2".into()), "/A".into());
        edit.pads.insert(("U1".into(), "3".into()), "/B".into());
        edit.rip.insert("s1".into());
        let out = edit_text(BOARD, &edit).unwrap();
        check_text(&out, &edit).unwrap();
        assert!(out.contains("(uuid \"v1\")"), "only named copper goes");
        assert!(check_text(BOARD, &edit).is_err());
        // An unknown pad or KIID refuses the whole edit.
        let mut bad = edit.clone();
        bad.pads.insert(("U1".into(), "9".into()), "/C".into());
        assert!(edit_text(BOARD, &bad).unwrap_err().to_string().contains("U1.9"));
        let mut bad = edit;
        bad.rip.insert("nope".into());
        assert!(edit_text(BOARD, &bad).is_err());
    }
}
