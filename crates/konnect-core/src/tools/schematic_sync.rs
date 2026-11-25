//! Does the schematic still say what the board says? (Pass 29 review, H1.)
//!
//! A pin swap changes the schematic and the board together, but several ways
//! back change only the board: KiCad's Ctrl-Z, and any checkpoint written
//! before checkpoints carried the schematic. Then the schematic still holds
//! the swap, KiCad's DRC reports `net_conflict`s, and "Update PCB from
//! Schematic" would silently put the undone swap back on the board.
//!
//! [`check`] compares KiCad's own netlist export of the schematic, pin by
//! pin, with the board's pad nets. [`plan_resync`] says what to do: restore
//! the labels of the pads an undone pin swap explains, and ask the user
//! about every other pad (re-review R-H1: Konnect cannot tell a user's
//! schematic edit from a stale board).

use crate::tools::ToolContext;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type PadKey = (String, String);

/// Shown per response at most.
const SHOWN: usize = 20;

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

/// Upper bound for one netlist export by the sync check and the apply's verify.
const NETLIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// KiCad's netlist of a schematic: `(ref, pad)` → net. `Err` when the export
/// or its parse fails.
pub(crate) async fn netlist(cli: &str, schematic: &Path) -> Result<BTreeMap<PadKey, String>, String> {
    let temp = tempfile::Builder::new().suffix(".net").tempfile().map_err(|e| e.to_string())?;
    // The sync check runs on every pre-check, so a hung kicad-cli must not
    // stall it: a netlist export takes ~1 s on the benchmark boards (Pass 29
    // final check F1).
    crate::tools::cli::export_netlist_within(cli, schematic, temp.path(), "kicadsexpr", NETLIST_TIMEOUT).await.map_err(|e| format!("KiCad's netlist export failed: {e:#}"))?;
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

/// The mismatched pads an undone pin swap explains: the route log has a
/// `pin_swap` that started from this very board state (so it was undone on
/// the board, e.g. by Ctrl-Z) and that put on this pad exactly the net the
/// schematic now shows. Returns them, and the checkpoint taken before that
/// swap (its schematic holds the pre-swap labels).
pub(crate) fn explained_by_undone_swap(log: &[crate::tools::route_log::Event], board_sha: &str, mismatched: &[Mismatch]) -> (Vec<Mismatch>, Option<String>) {
    let free = |n: &str| n.is_empty() || n.starts_with("unconnected-");
    let mut out = Vec::new();
    let mut checkpoint = None;
    for e in log.iter().rev().filter(|e| e.kind == "pin_swap" && e.before_sha256.as_deref() == Some(board_sha) && e.board_sha256.as_deref() != Some(board_sha)) {
        let moves: BTreeMap<String, String> = e.swaps.iter().flat_map(|k| k.split(';')).filter_map(|m| m.split_once('=')).map(|(p, n)| (p.to_string(), n.to_string())).collect();
        let mine: Vec<Mismatch> = mismatched
            .iter()
            .filter(|m| !out.contains(*m))
            .filter(|m| moves.get(&format!("{}.{}", m.pad.0, m.pad.1)).is_some_and(|after| *after == m.schematic || (free(after) && free(&m.schematic))))
            .cloned()
            .collect();
        if !mine.is_empty() && checkpoint.is_none() {
            checkpoint = e.checkpoint.clone();
        }
        out.extend(mine);
    }
    (out, checkpoint)
}

/// What to do about a mismatch (Pass 29 re-review, R-H1, user decision):
/// - the pads an undone pin swap explains: `resync_schematic`, restoring
///   only those pads' labels from the checkpoint taken before the swap
///   (`restore_checkpoint` with `only: "schematic"` and `pads`; it keeps a
///   safety copy of the current schematic first);
/// - every other pad: `ask_user_schematic_or_board`. Konnect cannot tell a
///   user's schematic edit (the board not updated yet) from a board edit, so
///   it reports both nets and asks; it restores nothing.
pub(crate) fn plan_resync(board: &Path, report: &Report, log: &[crate::tools::route_log::Event], board_sha: &str) -> Vec<Value> {
    let mut actions = Vec::new();
    if report.in_sync != Some(false) {
        return actions;
    }
    let (explained, checkpoint) = explained_by_undone_swap(log, board_sha, &report.mismatched);
    let rest: Vec<&Mismatch> = report.mismatched.iter().filter(|m| !explained.contains(m)).collect();
    let row = |m: &Mismatch| json!({"pad": format!("{}.{}", m.pad.0, m.pad.1), "schematic": m.schematic, "board": m.board});
    if let (false, Some(id)) = (explained.is_empty(), &checkpoint) {
        let pads: Vec<String> = explained.iter().map(|m| format!("{}.{}", m.pad.0, m.pad.1)).collect();
        actions.push(json!({
            "action": "resync_schematic",
            "count": explained.len(),
            "pads": explained.iter().take(SHOWN).map(row).collect::<Vec<_>>(),
            "tool": "restore_checkpoint",
            "args": {"board": board, "checkpoint": id, "only": "schematic", "pads": pads},
            "why": format!(
                "a pin swap logged from this board state was undone on the board only (e.g. Ctrl-Z in KiCad), and the schematic still carries it on these {} pad(s): restore just their labels from checkpoint '{id}' (taken before the swap). The restore keeps a safety copy of the current schematic first. Do not use update_pcb_from_schematic: it would put the undone swap back on the board and rip its routes",
                explained.len()
            ),
        }));
    }
    if !rest.is_empty() {
        actions.push(json!({
            "action": "ask_user_schematic_or_board",
            "count": rest.len(),
            "pads": rest.iter().take(SHOWN).map(|m| row(m)).collect::<Vec<_>>(),
            "tool": null,
            "why": format!(
                "the schematic and the board disagree on {} pad(s) that no undone pin swap explains: a schematic edit not yet pushed to the board, or a board edit not in the schematic. Konnect cannot tell which side is right, so ask the user. If the schematic is right: update_pcb_from_schematic. If the board is right: change the schematic labels of these pads. Nothing is restored automatically",
                rest.len()
            ),
        }));
    }
    actions
}

/// One line for a recommendation, from [`plan_resync`]'s actions.
pub(crate) fn headline(actions: &[Value]) -> Option<String> {
    let mut parts = Vec::new();
    for a in actions {
        match a["action"].as_str() {
            Some("resync_schematic") => parts.push(format!(
                "FIRST RESYNC THE SCHEMATIC on {} pad(s) an undone pin swap left in it (needs_action[resync_schematic]: restore_checkpoint '{}' with only 'schematic' and those pads).",
                a["count"], a["args"]["checkpoint"].as_str().unwrap_or("")
            )),
            Some("ask_user_schematic_or_board") => parts.push(format!(
                "THE SCHEMATIC AND THE BOARD DISAGREE on {} pad(s) no undone swap explains: ask the user which side is right (needs_action[ask_user_schematic_or_board]); nothing is restored automatically.",
                a["count"]
            )),
            _ => {}
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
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
