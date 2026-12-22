//! `tune_track_length`: lengthen a routed net with a meander on one of its
//! straight tracks, to a length or to match another net.
//!
//! Lengths are the ones `check_design_intent` judges skew by (tracks and
//! arcs, vias excluded), so a net tuned here is the net that check measures.
//! The meander replaces one unlocked straight segment. Every placement tried
//! is judged as `tidy_routes` judges its edits: KiCad's DRC with the project's
//! rules must add no error and no unconnected item, and no design-intent check
//! may get worse. A bump must also stay a track width from the net's own pads,
//! vias and tracks. A pour of the same net is not looked at: a meander inside
//! one is shorted by it, and its length does not count.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::design_intent::{routed_length, RoutedLength};
use crate::tools::route_quality::{self, Seg, TidyEdit};
use crate::tools::{get_path, invalid_arg, require_str, BoardAccess, ToolContext, ToolDef};
use anyhow::Context;
use serde_json::{json, Value};

type Pt = (f64, f64);

const TOOL: &str = "tune_track_length";
const UNDO_LABEL: &str = "Tune track length";

/// Length a leg loses to its two 45° chamfers, in chamfer sizes: each replaces
/// 2c of right-angle path by √2·c, on both ends: 2·(2 − √2).
const CHAMFER_LOSS: f64 = 4.0 - 2.0 * std::f64::consts::SQRT_2;

/// Edge-to-edge gap between neighbouring legs, in track widths. Closer legs
/// couple and the signal takes a shortcut across them, so the added length
/// counts for less than it measures. 3 widths is the usual layout guideline.
const DEFAULT_SPACING_WIDTHS: f64 = 3.0;

/// Default tolerance on the target, mm.
const DEFAULT_TOLERANCE_MM: f64 = 0.05;

pub(crate) fn tool() -> ToolDef {
    tool!(
        "tune_track_length",
        "Lengthen a fully routed net by replacing one of its unlocked straight tracks with a \
         meander (45° chamfered bumps), to target_length_mm or to match_net's length. Use it for \
         skew inside a pair (tune the shorter half) or across a bus (tune each net to the \
         longest). Lengths are those check_design_intent uses: tracks and arcs, vias excluded. \
         Tries the longest straight tracks first, few tall bumps before many low ones, on both \
         sides. A placement is accepted only when KiCad's DRC of the board with it (project \
         rules, zones refilled) adds no error and no unconnected item and no design-intent check \
         gets worse. It never shortens a net, moves a via or touches locked copper. The new \
         tracks are locked, so tidy_routes and the autorouter keep them (lock_routing unlocks). \
         Dry run by default. Live: one KiCad undo step after a checkpoint; KiCad closed: the saved file, \
         after a checkpoint.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string" },
                "net": { "type": "string", "description": "The net to lengthen" },
                "target_length_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Give this or match_net" },
                "match_net": { "type": "string", "description": "Match this net's routed length; give this or target_length_mm" },
                "tolerance_mm": { "type": "number", "minimum": 0.001, "maximum": 5, "default": DEFAULT_TOLERANCE_MM, "description": "Already within this of the target: nothing is changed" },
                "max_amplitude_mm": { "type": "number", "minimum": 0.1, "maximum": 20, "default": 2.0, "description": "How far a bump may stand off the original track, centre to centre" },
                "spacing_widths": { "type": "number", "minimum": 1, "maximum": 10, "default": DEFAULT_SPACING_WIDTHS, "description": "Edge-to-edge gap between neighbouring legs, in track widths. Closer legs couple, and the added length counts for less" },
                "segment": { "type": "string", "description": "KIID of the straight track to use; default: the longest unlocked ones are tried" },
                "side": { "type": "string", "enum": ["both", "left", "right"], "default": "both", "description": "Side of the track, looking from its start to its end; both: try each" },
                "max_trials": { "type": "integer", "minimum": 1, "maximum": 40, "default": 12, "description": "Placements to check; each is one KiCad DRC run" },
                "dry_run": { "type": "boolean", "default": true }
            },
            "required": ["board", "net"]
        }),
        |args, ctx| async move { handle_tune_track_length(args, ctx).await }
    )
    .with_board_access(BoardAccess::LivePreferredWithFallback)
}

// ─── Geometry ────────────────────────────────────────────────────────────────

/// One meander shape: `bumps` equal bumps of height `amplitude`, corners
/// chamfered by `chamfer`, neighbouring legs `pitch` apart (centres).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Meander {
    pub bumps: usize,
    pub amplitude: f64,
    pub chamfer: f64,
    pub pitch: f64,
}

impl Meander {
    /// Length along the track the bumps take: 2 legs per bump, and the flat
    /// between bumps.
    fn footprint(&self) -> f64 {
        (2 * self.bumps - 1) as f64 * self.pitch + self.chamfer * 2.0
    }

    #[cfg(test)]
    fn added(&self) -> f64 {
        2.0 * self.bumps as f64 * (self.amplitude - CHAMFER_LOSS * self.chamfer)
    }
}

/// The meanders that add exactly `extra` on a straight run of `run` mm, fewest
/// bumps first. Each stays under `max_amplitude` and keeps a track width of
/// straight copper at both ends.
pub(crate) fn meanders(run: f64, width: f64, extra: f64, max_amplitude: f64, spacing_widths: f64) -> Vec<Meander> {
    let pitch = width * (1.0 + spacing_widths);
    let mut out = Vec::new();
    for bumps in 1.. {
        // Per leg: extra / 2n = amplitude − k·chamfer. The chamfer is one
        // width, or half the amplitude when the bump is too low for that (two
        // chamfers then meet and the leg is all diagonal).
        let per_leg = extra / (2.0 * bumps as f64);
        let full = per_leg + CHAMFER_LOSS * width;
        let (amplitude, chamfer) = if full >= 2.0 * width {
            (full, width)
        } else {
            let a = per_leg / (1.0 - CHAMFER_LOSS / 2.0);
            (a, a / 2.0)
        };
        let m = Meander { bumps, amplitude, chamfer, pitch: pitch.max(2.0 * chamfer) };
        if m.footprint() + 2.0 * width > run {
            break;
        }
        if amplitude <= max_amplitude {
            out.push(m);
        }
    }
    out
}

/// The most length one straight run can take under the limits.
pub(crate) fn capacity(run: f64, width: f64, max_amplitude: f64, spacing_widths: f64) -> f64 {
    let pitch = width * (1.0 + spacing_widths);
    let chamfer = width.min(max_amplitude / 2.0);
    let room = (run - 2.0 * width - 2.0 * chamfer) / pitch;
    if room < 1.0 {
        return 0.0;
    }
    let bumps = ((room + 1.0) / 2.0 + 1e-9).floor();
    (2.0 * bumps * (max_amplitude - CHAMFER_LOSS * chamfer)).max(0.0)
}

/// The path from `a` to `b` with the meander centred on it, `left` of the
/// direction of travel (board coordinates, y down) or right.
pub(crate) fn path(a: Pt, b: Pt, m: &Meander, left: bool) -> Vec<Pt> {
    let run = (b.0 - a.0).hypot(b.1 - a.1);
    let u = ((b.0 - a.0) / run, (b.1 - a.1) / run);
    let v = if left { (u.1, -u.0) } else { (-u.1, u.0) };
    let at = |x: f64, y: f64| (a.0 + u.0 * x + v.0 * y, a.1 + u.1 * x + v.1 * y);
    let (c, h) = (m.chamfer, m.amplitude);
    let mut pts = vec![a];
    // The first leg's centre line.
    let first = (run - m.footprint()) / 2.0 + c;
    for i in 0..m.bumps {
        let up = first + 2.0 * i as f64 * m.pitch;
        let down = up + m.pitch;
        pts.extend([at(up - c, 0.0), at(up, c), at(up, h - c), at(up + c, h), at(down - c, h), at(down, h - c), at(down, c), at(down + c, 0.0)]);
    }
    pts.push(b);
    pts.dedup_by(|p, q| (p.0 - q.0).hypot(p.1 - q.1) < 1e-6);
    pts
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0 + 0.0
}

fn seg_len(s: &Seg) -> f64 {
    (s.b.0 - s.a.0).hypot(s.b.1 - s.a.1)
}

fn edit_for(s: &Seg, m: &Meander, left: bool) -> TidyEdit {
    let pts = path(s.a, s.b, m, left);
    let add: Vec<_> = pts.windows(2).map(|w| (s.layer.clone(), s.width, w[0], w[1])).collect();
    let after: f64 = add.iter().map(|(_, _, a, b)| (b.0 - a.0).hypot(b.1 - a.1)).sum();
    let remove = vec![s.uuid.clone()];
    TidyEdit {
        net: s.net.clone(),
        kind: route_quality::MEANDER,
        at: ((s.a.0 + s.b.0) / 2.0, (s.a.1 + s.b.1) / 2.0),
        key: route_quality::edit_key(&s.net, &remove, &pts),
        remove,
        add,
        length_before: seg_len(s),
        length_after: after,
        alternatives: Vec::new(),
        locked: false,
        defects_before: 0,
        defects_after: 0,
        shape: json!({"bumps": m.bumps, "amplitude_mm": r3(m.amplitude), "leg_pitch_mm": r3(m.pitch), "side": if left { "left" } else { "right" }}),
    }
}

/// How close the meander's bumps come to the net's own other copper, mm. The
/// parts that stay on the old track's line are not counted: they are where
/// copper already was.
fn own_net_clearance(tree: &konnect_sexp::SexpNode, edit: &TidyEdit) -> f64 {
    let (first, last) = (edit.add[0].2, edit.add[edit.add.len() - 1].3);
    let run = (last.0 - first.0).hypot(last.1 - first.1);
    let off_line = |p: Pt| ((last.0 - first.0) * (p.1 - first.1) - (last.1 - first.1) * (p.0 - first.0)).abs() / run > 1e-6;
    let bumps: Vec<(Pt, Pt)> = edit.add.iter().filter(|t| off_line(t.2) || off_line(t.3)).map(|t| (t.2, t.3)).collect();
    crate::tools::hidden_shorts::own_net_gap(tree, &edit.net, &edit.remove[0], &edit.add[0].0, edit.add[0].1, &bumps)
}

// ─── Handler ─────────────────────────────────────────────────────────────────

fn refuse(field: &str, reason: String) -> CallToolResult {
    CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: field.into(), reason: reason.clone() }, format!("{TOOL} refused: {reason}. Nothing was changed"))
}

/// A net's length, refused unless its routed copper joins every pad: a partial
/// route's length says nothing about the finished one.
fn whole_length(tree: &konnect_sexp::SexpNode, intent: &crate::tools::design_intent::DesignIntent, net: &str, field: &str) -> Result<RoutedLength, CallToolResult> {
    let Some(l) = routed_length(tree, intent, net) else {
        return Err(refuse(field, format!("net '{net}' has no routed track on this board")));
    };
    if !l.unjoined.is_empty() {
        return Err(refuse(field, format!("net '{net}' is not fully routed: its tracks and vias do not join {}, so its length is partial", l.unjoined.join(", "))));
    }
    Ok(l)
}

fn number(args: &Value, field: &str, default: f64, lo: f64, hi: f64) -> Result<f64, CallToolResult> {
    match &args[field] {
        Value::Null => Ok(default),
        v => v.as_f64().filter(|n| (lo..=hi).contains(n)).ok_or_else(|| invalid_arg(field, &format!("must be a number from {lo} to {hi}"))),
    }
}

async fn handle_tune_track_length(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let net = match require_str(args, "net") {
        Ok(n) => n.to_string(),
        Err(e) => return Ok(e),
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let limits = (|| {
        Ok((
            number(args, "tolerance_mm", DEFAULT_TOLERANCE_MM, 0.001, 5.0)?,
            number(args, "max_amplitude_mm", 2.0, 0.1, 20.0)?,
            number(args, "spacing_widths", DEFAULT_SPACING_WIDTHS, 1.0, 10.0)?,
            number(args, "max_trials", 12.0, 1.0, 40.0)? as usize,
        ))
    })();
    let (tolerance, max_amplitude, spacing, max_trials) = match limits {
        Ok(l) => l,
        Err(refusal) => return Ok(refusal),
    };
    let sides: &[bool] = match args["side"].as_str().unwrap_or("both") {
        "both" => &[true, false],
        "left" => &[true],
        "right" => &[false],
        _ => return Ok(invalid_arg("side", "must be both, left or right")),
    };
    let match_net = args["match_net"].as_str();
    let fixed = args["target_length_mm"].as_f64().filter(|t| *t > 0.0);
    if fixed.is_none() && !args["target_length_mm"].is_null() {
        return Ok(invalid_arg("target_length_mm", "must be a number above 0"));
    }
    if args["max_trials"].as_f64().is_some_and(|n| n.fract() != 0.0) {
        return Ok(invalid_arg("max_trials", "must be a whole number"));
    }
    if match_net.is_some() == fixed.is_some() {
        return Ok(invalid_arg("target_length_mm", "give exactly one of target_length_mm and match_net"));
    }
    if match_net == Some(net.as_str()) {
        return Ok(invalid_arg("match_net", "is the net being tuned"));
    }

    let file = board.canonicalize().unwrap_or_else(|_| board.clone());
    let intent = match crate::tools::design_intent::intent_or_refusal(&board, TOOL) {
        Ok((intent, _)) => intent,
        Err(reason) => return Ok(CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: "board".into(), reason: reason.clone() }, reason)),
    };
    let saved = || konnect_sexp::writer::read_consistent(&file).map_err(|e| anyhow::anyhow!("read {}: {e}", file.display()));
    let live = crate::tools::with_bound_board_ipc_classified(ctx, &board, |client, document| client.save_document_to_string_in(document)).await?;
    let (before, basis) = match live {
        Ok(crate::tools::BoardBinding::Bound(text)) => (text, "live"),
        Ok(crate::tools::BoardBinding::Unserved { .. }) | Err(konnect_ipc::IpcFailure::Unreachable(_)) => (saved()?, "saved_file"),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => (saved()?, "saved_file"),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) => return Ok(crate::tools::ipc_target_error_result(&error)),
        Err(failure) => return Ok(CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: failure.message().to_string() }, format!("{TOOL} refused: {}", failure.message()))),
    };
    let tree = konnect_sexp::parse_sexp(&before).context("parse the board")?;
    let mine = match whole_length(&tree, &intent, &net, "net") {
        Ok(l) => l,
        Err(refusal) => return Ok(refusal),
    };
    let mut notes: Vec<String> = Vec::new();
    let target = match match_net {
        Some(other) => {
            let theirs = match whole_length(&tree, &intent, other, "match_net") {
                Ok(l) => l,
                Err(refusal) => return Ok(refusal),
            };
            if theirs.vias != mine.vias {
                notes.push(format!("'{net}' has {} via(s) and '{other}' {}: via length is not in these numbers", mine.vias, theirs.vias));
            }
            if theirs.pads > 2 {
                notes.push(format!("'{other}' joins {} pads: its length is the sum of all its branches, not one pin-to-pin path", theirs.pads));
            }
            theirs.mm
        }
        None => fixed.unwrap_or_default(),
    };
    if mine.pads > 2 {
        notes.push(format!("'{net}' joins {} pads: its length is the sum of all its branches. Name the segment to lengthen, so the right branch grows", mine.pads));
    }
    let extra = target - mine.mm;
    let mut body = json!({
        "basis": basis, "dry_run": dry_run, "net": net, "match_net": match_net,
        "length_before_mm": r3(mine.mm), "target_length_mm": r3(target), "tolerance_mm": tolerance,
        "max_skew_mm": mine.max_skew_mm, "notes": notes,
        "measured": "tracks and arcs, vias excluded, as check_design_intent",
    });
    if extra.abs() <= tolerance {
        body["edits"] = json!([]);
        body["next_step"] = json!("already within the tolerance; nothing to do");
        return Ok(CallToolResult::json(&body));
    }
    if extra < 0.0 {
        return Ok(refuse(
            "net",
            match match_net {
                Some(other) => format!("'{net}' is {:.3} mm longer than '{other}'; a meander only adds length, so tune '{other}' to match '{net}'", -extra),
                None => format!("'{net}' is {:.3} mm, already {:.3} mm over the target; a meander only adds length", mine.mm, -extra),
            },
        ));
    }

    // The straight tracks a meander may replace, longest first.
    let mut runs: Vec<Seg> = route_quality::segments(&tree).into_iter().filter(|s| s.net == net).collect();
    if let Some(id) = args["segment"].as_str() {
        runs.retain(|s| s.uuid == id);
        match runs.first() {
            None => return Ok(refuse("segment", format!("no straight track of '{net}' has the KIID {id}"))),
            Some(s) if s.locked => return Ok(refuse("segment", "that track is locked; lock_routing unlocks it".into())),
            _ => {}
        }
    }
    let locked = runs.iter().filter(|s| s.locked).count();
    runs.retain(|s| !s.locked);
    if runs.is_empty() {
        return Ok(refuse("net", format!("every straight track of '{net}' is locked ({locked}); lock_routing unlocks them")));
    }
    runs.sort_by(|a, b| seg_len(b).total_cmp(&seg_len(a)));
    let best = runs.iter().map(|s| capacity(seg_len(s), s.width, max_amplitude, spacing)).fold(0.0, f64::max);
    // Round by round over the runs, so one blocked place does not use up the
    // trials: each run's fewest-bump shape first, then its lower ones.
    let shapes: Vec<(Seg, Vec<Meander>)> = runs
        .into_iter()
        .map(|s| {
            let m = meanders(seg_len(&s), s.width, extra, max_amplitude, spacing);
            (s, m)
        })
        .filter(|(_, m)| !m.is_empty())
        .collect();
    if shapes.is_empty() {
        return Ok(refuse(
            "net",
            format!("no single straight track of '{net}' can take {extra:.3} mm more: the best holds {best:.3} mm at max_amplitude_mm {max_amplitude} and spacing_widths {spacing}. Raise max_amplitude_mm, tune in two calls with a nearer target_length_mm first, or reroute with a longer straight run"),
        ));
    }
    let rounds = shapes.iter().map(|(_, m)| m.len()).max().unwrap_or(0);
    let candidates: Vec<TidyEdit> = (0..rounds)
        .flat_map(|round| shapes.iter().filter_map(move |(s, m)| m.get(round).map(|m| (s, m))))
        .flat_map(|(s, m)| sides.iter().map(move |left| edit_for(s, m, *left)))
        .collect();
    let planned = candidates.len();
    let mut rejected = Vec::new();
    let mut chosen = None;
    let mut trials = 0;
    for edit in candidates {
        if trials == max_trials {
            break;
        }
        // DRC allows copper of one net to touch; a bump that does adds length
        // on paper only. One track width keeps it clear.
        let gap = own_net_clearance(&tree, &edit);
        if gap < edit.add[0].1 {
            rejected.push(json!({"segment": edit.remove, "at": [r3(edit.at.0), r3(edit.at.1)], "shape": edit.shape, "why": format!("a bump comes within {:.3} mm of this net's own copper (pad, via or track), which would shorten the path", gap.max(0.0))}));
            continue;
        }
        trials += 1;
        let (accepted, refused, _) = route_quality::accept(&ctx.config.kicad_cli, &file, &before, vec![edit], Some(&intent)).await?;
        rejected.extend(refused.into_iter().map(|(e, why)| json!({"segment": e.remove, "at": [r3(e.at.0), r3(e.at.1)], "shape": e.shape, "why": why})));
        if let Some(edit) = accepted.into_iter().next() {
            chosen = Some(edit);
            break;
        }
    }
    body["placements_possible"] = json!(planned);
    body["drc_trials"] = json!(trials);
    body["rejected"] = json!(rejected);
    let Some(edit) = chosen else {
        let message = format!(
            "{TOOL} found no placement that keeps clear of the net's own copper and that KiCad's DRC and the design intent accept ({} of {planned} looked at, {trials} with DRC; rejected says why). Nothing was changed. Try a lower max_amplitude_mm, another segment, more max_trials, or make room beside the net",
            rejected.len()
        );
        body["message"] = json!(message);
        body["error"] = json!(ToolErrorKind::HandlerError { reason: message });
        return Ok(CallToolResult::error(body.to_string()));
    };
    let (after_text, _) = route_quality::apply_edits(&before, &[&edit])?;
    let after_tree = konnect_sexp::parse_sexp(&after_text).context("parse the tuned board")?;
    let after = routed_length(&after_tree, &intent, &net).context("the tuned net has no copper")?;
    if (after.mm - target).abs() > tolerance || !after.unjoined.is_empty() {
        return Ok(refuse("tolerance_mm", format!("the meander measures {:.4} mm on the board's grid for a {target:.4} mm target; allow a larger tolerance_mm", after.mm)));
    }
    body["length_after_mm"] = json!(r3(after.mm));
    body["edits"] = json!([{"segment_replaced": edit.remove, "layer": edit.add[0].0, "at": [r3(edit.at.0), r3(edit.at.1)], "segments_added": edit.add.len(), "added_mm": r3(edit.length_after - edit.length_before), "shape": edit.shape}]);
    if dry_run {
        body["next_step"] = json!("call again with dry_run false to apply it");
        return Ok(CallToolResult::json(&body));
    }
    if basis == "saved_file" {
        if let Some(hold) = crate::tools::pcb_board::saved_file_hold(ctx, &file, "length tuning").await? {
            return Ok(crate::tools::pcb_routing::saved_file_held_refusal(TOOL, &file, hold));
        }
        let checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-length-tuning", "saved file")?;
        match konnect_sexp::writer::write_atomic_if_unchanged(&file, &before, &after_text) {
            Ok(()) => {}
            Err(konnect_sexp::SexpError::Conflict { .. }) => {
                return Ok(CallToolResult::error_kind(ToolErrorKind::Conflict { paths: vec![file.display().to_string()] }, format!("{TOOL} refused: the board file changed while it was checked; nothing was written")))
            }
            Err(e) => return Err(e.into()),
        }
        body["written"] = json!(file);
        body["checkpoint_before"] = json!(checkpoint);
        body["undo"] = json!(format!("restore_checkpoint '{checkpoint}'"));
        body["next_step"] = json!("check_design_intent confirms the skew");
        return Ok(CallToolResult::json(&body));
    }
    let checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-length-tuning", "live")?;
    body["checkpoint_before"] = json!(checkpoint);
    match route_quality::commit_edits_live(ctx, &board, &file, &before, vec![edit], TOOL, UNDO_LABEL).await? {
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply(TOOL, "refused", &failure)),
        Ok(Err(after)) => {
            // Committed, but the gate could not run: unchecked copper goes back.
            let recovery = crate::tools::board_history::restore_for_recovery(ctx, &board, &checkpoint).await;
            let after = if recovery.restored {
                after.with_outcome(konnect_ipc::CommitOutcome::NotCommitted).with_rollback(format!("checkpoint '{checkpoint}' was restored: {}", recovery.summary))
            } else {
                after.with_rollback(format!("restoring checkpoint '{checkpoint}' failed ({}): the unchecked meander is still on KiCad's board; call restore_checkpoint '{checkpoint}' before anything else", recovery.summary))
            };
            Ok(crate::tools::commit_outcome::after_commit_reply(TOOL, &format!("one KiCad undo step ('{UNDO_LABEL}')"), &after, json!({"checkpoint_before": checkpoint, "rolled_back": recovery.restored})))
        }
        Ok(Ok(mut gate)) => {
            let failed = route_quality::gate_failed(&gate);
            if let Some(o) = gate.as_object_mut() {
                o.remove("board_after_sha256");
            }
            body["drc_gate"] = gate;
            body["undo"] = json!(format!("one KiCad undo step ('{UNDO_LABEL}'), or restore_checkpoint '{checkpoint}'"));
            if failed {
                let recovery = crate::tools::board_history::restore_for_recovery(ctx, &board, &checkpoint).await;
                return Ok(CallToolResult::error(route_quality::gate_failure_body_for(TOOL, UNDO_LABEL, body, &checkpoint, &recovery).to_string()));
            }
            body["next_step"] = json!("check_design_intent confirms the skew");
            Ok(CallToolResult::json(&body))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path_len(p: &[Pt]) -> f64 {
        p.windows(2).map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1)).sum()
    }

    #[test]
    fn every_meander_adds_exactly_what_was_asked() {
        for width in [0.1, 0.2] {
            for extra in [0.02, 0.1, 0.5, 3.0, 11.7] {
                let all = meanders(30.0, width, extra, 2.0, 3.0);
                assert!(!all.is_empty(), "{width} {extra}");
                for m in all {
                    assert!((m.added() - extra).abs() < 1e-9, "{m:?}");
                    for (a, b) in [((0.0, 0.0), (30.0, 0.0)), ((5.0, 5.0), (5.0, -25.0)), ((1.0, 2.0), (1.0 + 30.0 / 2f64.sqrt(), 2.0 + 30.0 / 2f64.sqrt()))] {
                        for left in [true, false] {
                            let p = path(a, b, &m, left);
                            assert!((path_len(&p) - 30.0 - extra).abs() < 1e-6, "{m:?} {}", path_len(&p));
                            assert_eq!((p[0], *p.last().unwrap()), (a, b));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn legs_keep_their_spacing_and_the_bumps_their_height_and_side() {
        for m in meanders(20.0, 0.2, 4.0, 1.5, 3.0) {
            let p = path((0.0, 0.0), (20.0, 0.0), &m, true);
            // Left of +x with y down is −y.
            let top = p.iter().map(|q| -q.1).fold(0.0, f64::max);
            assert!((top - m.amplitude).abs() < 1e-9 && m.amplitude <= 1.5);
            assert!(p.iter().all(|q| q.1 <= 1e-9 && (0.0..=20.0).contains(&q.0)));
            assert!(p.windows(2).all(|w| w[1].0 >= w[0].0 - 1e-9), "never runs backwards");
            let mut legs: Vec<f64> = p.windows(2).filter(|w| (w[0].0 - w[1].0).abs() < 1e-9).map(|w| w[0].0).collect();
            legs.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
            assert!(legs.windows(2).all(|w| w[1] - w[0] >= 0.8 - 1e-9), "{legs:?}");
        }
    }

    /// Review B1: a bump on the net's own pad, via or track adds no length.
    #[test]
    fn a_bump_over_the_nets_own_copper_is_seen() {
        let clear = |more: &str, m: &Meander| {
            let tree = konnect_sexp::parse_sexp(&board(more, false)).unwrap();
            let seg = route_quality::segments(&tree).into_iter().find(|s| s.uuid.ends_with("a1")).unwrap();
            own_net_clearance(&tree, &edit_for(&seg, m, true))
        };
        let two = Meander { bumps: 2, amplitude: 1.2, chamfer: 0.2, pitch: 0.8 };
        assert!(clear("", &two) > 5.0, "{}", clear("", &two));
        // A via of A where the bumps go, and a stub of A beside them.
        let via = "\t(via (at 25 9.2) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"A\") (uuid \"00000000-0000-4000-8000-0000000000c1\"))\n";
        assert!(clear(via, &two) < 0.0);
        // Bumps along the whole run reach the end pads.
        let long = Meander { bumps: 18, amplitude: 1.0, chamfer: 0.2, pitch: 0.838 };
        assert!(clear("", &long) < 0.2, "{}", clear("", &long));
    }

    #[test]
    fn capacity_is_what_the_shapes_reach() {
        for run in [1.0, 2.0, 5.0, 12.3, 40.0] {
            let cap = capacity(run, 0.2, 1.0, 3.0);
            if cap == 0.0 {
                assert!(meanders(run, 0.2, 0.05, 1.0, 3.0).is_empty(), "{run}");
                continue;
            }
            assert!(!meanders(run, 0.2, cap - 1e-6, 1.0, 3.0).is_empty(), "{run} {cap}");
            assert!(meanders(run, 0.2, cap + 1e-3, 1.0, 3.0).is_empty(), "{run} {cap}");
        }
    }

    /// Two 2-pad nets, A 30 mm and B 34 mm; `wall` puts tracks of net C beside A.
    fn board(wall: &str, locked: bool) -> String {
        let pad = |r: &str, x: f64, y: f64, net: &str| {
            format!("\t(footprint \"T:{r}\" (layer \"F.Cu\") (uuid \"{}\") (at {x} {y}) (property \"Reference\" \"{r}\" (at 0 -3 0) (layer \"F.Fab\") (uuid \"{}\")) (pad \"1\" smd rect (at 0 0) (size 0.6 0.6) (layers \"F.Cu\" \"F.Mask\") (net \"{net}\") (uuid \"{}\")))\n", uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), uuid::Uuid::new_v4())
        };
        let seg = |x1: f64, y1: f64, x2: f64, y2: f64, net: &str, id: &str| {
            let lock = if locked { " (locked yes)" } else { "" };
            format!("\t(segment (start {x1} {y1}) (end {x2} {y2}) (width 0.2) (layer \"F.Cu\"){lock} (net \"{net}\") (uuid \"{id}\"))\n")
        };
        let mut b = String::from("(kicad_pcb\n\t(version 20260206)\n\t(generator \"pcbnew\")\n\t(generator_version \"10.0\")\n\t(general (thickness 1.6))\n\t(paper \"A4\")\n\t(layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (1 \"F.Mask\" user) (3 \"B.Mask\" user) (25 \"Edge.Cuts\" user) (35 \"F.Fab\" user))\n\t(setup (pad_to_mask_clearance 0))\n");
        b += "\t(gr_rect (start 0 0) (end 60 40) (stroke (width 0.1) (type solid)) (fill no) (layer \"Edge.Cuts\") (uuid \"00000000-0000-4000-8000-000000000001\"))\n";
        b += &(pad("R1", 10.0, 10.0, "A") + &pad("R2", 40.0, 10.0, "A") + &pad("R3", 10.0, 25.0, "B") + &pad("R4", 44.0, 25.0, "B"));
        b += &seg(10.0, 10.0, 40.0, 10.0, "A", "00000000-0000-4000-8000-0000000000a1");
        b += &seg(10.0, 25.0, 44.0, 25.0, "B", "00000000-0000-4000-8000-0000000000b1");
        b + wall + ")\n"
    }

    fn wall(y: f64) -> String {
        format!("\t(segment (start 9 {y}) (end 41 {y}) (width 0.2) (layer \"F.Cu\") (net \"C\") (uuid \"{}\"))\n", uuid::Uuid::new_v4())
    }

    async fn call(text: &str, cli: &str, extra: Value) -> (bool, Value, String) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.kicad_pcb");
        std::fs::write(&file, text).unwrap();
        let config = crate::tools::ServerConfig { kicad_cli: cli.into(), ..Default::default() };
        let ctx = ToolContext::new(config, std::sync::Arc::new(crate::router::ToolRouter::new()));
        let mut args = json!({"board": file, "net": "A"});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let r = handle_tune_track_length(&args, &ctx).await.unwrap();
        let text = match r.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("{other:?}"),
        };
        let body = serde_json::from_str(&text).unwrap_or(json!({ "text": text }));
        (r.is_error, body, std::fs::read_to_string(&file).unwrap())
    }

    #[tokio::test]
    async fn calls_that_cannot_be_served_are_refused_with_the_reason() {
        let text = board("", false);
        for (extra, why) in [
            (json!({}), "exactly one"),
            (json!({"target_length_mm": 31, "match_net": "B"}), "exactly one"),
            (json!({"match_net": "A"}), "being tuned"),
            (json!({"match_net": "NOPE"}), "no routed track"),
            (json!({"target_length_mm": 20}), "only adds length"),
            (json!({"net": "B", "match_net": "A"}), "tune 'A' to match 'B'"),
            (json!({"target_length_mm": 500}), "can take"),
            (json!({"match_net": "B", "segment": "00000000-0000-4000-8000-0000000000b1"}), "KIID"),
            (json!({"match_net": "B", "side": "up"}), "both, left or right"),
            (json!({"target_length_mm": "34"}), "must be a number"),
            (json!({"match_net": "B", "max_trials": 2.5}), "whole number"),
            (json!({"match_net": "B", "spacing_widths": 0}), "from 1 to 10"),
        ] {
            let (err, body, after) = call(&text, "", extra.clone()).await;
            assert!(err && body.to_string().contains(why), "{extra}: {body}");
            assert_eq!(after, text);
        }
        let (err, body, _) = call(&board("", true), "", json!({"match_net": "B"})).await;
        assert!(err && body.to_string().contains("locked"), "{body}");
        // An unfinished net has no length to match.
        let open = text.replace("(end 40 10)", "(end 35 10)");
        let (err, body, _) = call(&open, "", json!({"match_net": "B"})).await;
        assert!(err && body.to_string().contains("not fully routed"), "{body}");
        // Within tolerance: no change, no error, no kicad-cli needed.
        let (err, body, _) = call(&text, "", json!({"target_length_mm": 30.02})).await;
        assert!(!err && body["edits"] == json!([]), "{body}");
    }

    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn a_net_is_matched_under_kicads_drc_and_dodges_a_neighbour() {
        let cli = crate::kicad_install::find_cli("").expect("installed kicad-cli").display().to_string();
        let text = board("", false);
        let (err, body, after) = call(&text, &cli, json!({"match_net": "B"})).await;
        assert!(!err, "{body}");
        assert_eq!((body["length_after_mm"].as_f64(), after == text), (Some(34.0), true), "a dry run writes nothing: {body}");
        let (err, body, after) = call(&text, &cli, json!({"match_net": "B", "dry_run": false})).await;
        assert!(!err && body["checkpoint_before"].is_string(), "{body}");
        let tree = konnect_sexp::parse_sexp(&after).unwrap();
        let l = routed_length(&tree, &Default::default(), "A").unwrap();
        assert!((l.mm - 34.0).abs() < 1e-3 && l.unjoined.is_empty(), "{l:?}");
        assert!(route_quality::segments(&tree).iter().filter(|s| s.net == "A").all(|s| s.locked), "tidy_routes would undo an unlocked meander");
        // A track 0.6 mm to the left (−y): only the right side is free.
        let (err, body, _) = call(&board(&wall(9.4), false), &cli, json!({"match_net": "B"})).await;
        assert!(!err, "{body}");
        assert_eq!(body["edits"][0]["shape"]["side"], "right", "{body}");
        assert!(!body["rejected"].as_array().unwrap().is_empty());
        // Boxed in on both sides: refused, with KiCad's reasons, unchanged.
        let boxed = board(&(wall(9.65) + &wall(10.35)), false);
        let (err, body, after) = call(&boxed, &cli, json!({"match_net": "B", "dry_run": false, "max_trials": 4})).await;
        assert!(err && body["rejected"].as_array().unwrap().len() == 4, "{body}");
        assert_eq!(after, boxed);
    }
}
