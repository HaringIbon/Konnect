//! Does the schematic still say what the board says? (Pass 29 review, H1.)
//!
//! A pin swap changes the schematic and the board together, but several ways
//! back change only the board: KiCad's Ctrl-Z, and any checkpoint written
//! before checkpoints carried the schematic. Then the schematic still holds
//! the swap, KiCad's DRC reports `net_conflict`s, and "Update PCB from
//! Schematic" would silently put the undone swap back on the board.
//!
//! [`check`] compares KiCad's own netlist export of the schematic, pin by
//! pin, with the board's pad nets. [`fix`] looks for the step that resyncs
//! without touching the board: a checkpoint whose schematic matches this
//! board (verified the same way), restored with `only: "schematic"`.

use crate::tools::ToolContext;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type PadKey = (String, String);

/// Shown per response at most.
const SHOWN: usize = 20;
/// Checkpoints whose schematic is tried as the fix, newest first.
const FIX_CANDIDATES: usize = 12;

/// The `kicad-cli` Konnect runs, and whether it exists. A configured path
/// must exist; a bare name must be on `PATH`.
pub(crate) fn kicad_cli(ctx: &ToolContext) -> (String, bool) {
    let cli = if ctx.config.kicad_cli.is_empty() { "kicad-cli".to_string() } else { ctx.config.kicad_cli.clone() };
    let exists = if cli.contains('/') {
        Path::new(&cli).is_file()
    } else {
        std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(&cli).is_file()))
    };
    (cli, exists)
}

/// KiCad's netlist of a schematic: `(ref, pad)` → net. `Err` when the export
/// or its parse fails.
pub(crate) async fn netlist(cli: &str, schematic: &Path) -> Result<BTreeMap<PadKey, String>, String> {
    let temp = tempfile::Builder::new().suffix(".net").tempfile().map_err(|e| e.to_string())?;
    crate::tools::cli::export_netlist(cli, schematic, temp.path(), "kicadsexpr").await.map_err(|e| format!("KiCad's netlist export failed: {e:#}"))?;
    let text = std::fs::read_to_string(temp.path()).map_err(|e| e.to_string())?;
    crate::tools::pcb_sync::netlist_pad_nets(&text).map_err(|e| format!("the exported netlist does not parse: {e:#}"))
}

/// One pad where the two disagree.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mismatch {
    pub pad: PadKey,
    pub board: Option<String>,
    pub schematic: String,
}

/// The pads whose board net differs from the schematic's. Pads the netlist
/// does not name (board-only footprints) and pads the board lacks are
/// skipped; a no-connect pin matches a pad with no net.
pub(crate) fn compare(board: &BTreeMap<PadKey, Option<String>>, netlist: &BTreeMap<PadKey, String>) -> Vec<Mismatch> {
    let free = |n: &str| n.is_empty() || n.starts_with("unconnected-");
    netlist
        .iter()
        .filter_map(|(pad, sch)| {
            let b = board.get(pad)?;
            let same = match b {
                Some(b) => b == sch || (free(b) && free(sch)),
                None => free(sch),
            };
            (!same).then(|| Mismatch { pad: pad.clone(), board: b.clone(), schematic: sch.clone() })
        })
        .collect()
}

/// The result of a sync check, as JSON for a response.
#[derive(Debug, Clone)]
pub(crate) struct Report {
    /// `None`: could not be checked (`note` says why).
    pub in_sync: Option<bool>,
    pub mismatched: Vec<Mismatch>,
    pub note: Option<String>,
}

impl Report {
    pub(crate) fn json(&self) -> Value {
        json!({
            "in_sync": self.in_sync,
            "mismatched_count": self.mismatched.len(),
            "mismatched": self.mismatched.iter().take(SHOWN).map(|m| json!({"pad": format!("{}.{}", m.pad.0, m.pad.1), "board": m.board, "schematic": m.schematic})).collect::<Vec<_>>(),
            "note": self.note,
        })
    }
}

/// The schematic beside a board.
pub(crate) fn schematic_of(board: &Path) -> PathBuf {
    board.with_extension("kicad_sch")
}

/// Compare the schematic beside `board` with the board text `board_text`.
pub(crate) async fn check(ctx: &ToolContext, board_text: &str, schematic: &Path) -> Report {
    if !schematic.is_file() {
        return Report { in_sync: None, mismatched: vec![], note: Some(format!("no schematic at {}", schematic.display())) };
    }
    let (cli, exists) = kicad_cli(ctx);
    if !exists {
        return Report { in_sync: None, mismatched: vec![], note: Some(format!("not checked: {cli} was not found")) };
    }
    let pads = match crate::tools::pin_swap::board::pad_nets(board_text) {
        Ok(p) => p,
        Err(e) => return Report { in_sync: None, mismatched: vec![], note: Some(format!("not checked: {e:#}")) },
    };
    match netlist(&cli, schematic).await {
        Ok(n) => {
            let mismatched = compare(&pads, &n);
            Report { in_sync: Some(mismatched.is_empty()), mismatched, note: None }
        }
        Err(e) => Report { in_sync: None, mismatched: vec![], note: Some(format!("not checked: {e}")) },
    }
}

/// The step that puts back the schematic matching this board, without
/// touching the board: the newest checkpoint whose schematic KiCad's netlist
/// shows to match `board_text`. `undone_swap` adds the warning against
/// "Update PCB from Schematic" when the schematic holds a swap the board no
/// longer has.
pub(crate) async fn fix(ctx: &ToolContext, board: &Path, board_text: &str, undone_swap: bool) -> Value {
    let caution = if undone_swap {
        "Do not use update_pcb_from_schematic (or KiCad's Update PCB from Schematic): the schematic still holds a pin swap the board no longer has, and the update would put that swap back on the board and rip its routes."
    } else {
        "update_pcb_from_schematic would make the board follow the schematic instead, ripping the routes of every changed pad; use it only if the schematic is the side to keep."
    };
    let (cli, exists) = kicad_cli(ctx);
    let pads = crate::tools::pin_swap::board::pad_nets(board_text).ok();
    if exists {
        if let Some(pads) = &pads {
            for (id, path) in crate::tools::board_history::checkpoint_schematics(board).into_iter().take(FIX_CANDIDATES) {
                let Ok(n) = netlist(&cli, &path).await else { continue };
                if compare(pads, &n).is_empty() {
                    return json!({
                        "tool": "restore_checkpoint",
                        "args": {"board": board, "checkpoint": id, "only": "schematic"},
                        "why": format!("checkpoint '{id}' holds a schematic whose KiCad netlist matches this board pad for pad; restoring only it leaves the board as it is"),
                        "do_not": caution,
                    });
                }
            }
        }
    }
    json!({
        "tool": null,
        "why": "no checkpoint holds a schematic that matches this board: move the listed labels by hand in the schematic (or apply_pin_swaps them back once a checkpoint matches), or restore one checkpoint for both sides with restore_checkpoint",
        "do_not": caution,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(r: &str, p: &str) -> PadKey {
        (r.into(), p.into())
    }

    #[test]
    fn mismatches_are_pads_whose_nets_differ_and_free_pins_match_free_pads() {
        let board: BTreeMap<PadKey, Option<String>> = [
            (k("J5", "3"), Some("/PA0".into())),
            (k("J5", "4"), Some("/PB1".into())),
            (k("U1", "9"), Some("unconnected-(U1-PA9-Pad9)".into())),
            (k("U1", "10"), None),
            (k("H1", "1"), None),
        ]
        .into();
        let netlist: BTreeMap<PadKey, String> = [
            (k("J5", "3"), "/PB1".into()),
            (k("J5", "4"), "/PB1".into()),
            (k("U1", "9"), "unconnected-(U1-PA9-Pad9)".into()),
            (k("U1", "10"), "unconnected-(U1-PA10-Pad10)".into()),
            (k("U7", "1"), "/X".into()),
        ]
        .into();
        let m = compare(&board, &netlist);
        assert_eq!(m, vec![Mismatch { pad: k("J5", "3"), board: Some("/PA0".into()), schematic: "/PB1".into() }]);
    }
}
