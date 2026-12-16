//! Board checkpoints, a semantic diff against them, and restore.
//!
//! An agent iterating on a layout needs to answer "what did that change, did
//! it help, keep it or go back?". KiCad's undo is not reachable headless and a
//! file copy says nothing about what changed. A checkpoint is the exact board
//! text (live snapshot when KiCad holds the board) kept under
//! `<project dir>/.konnect/checkpoints/<board stem>/`; the diff compares parts,
//! routing and zones by name, not by bytes.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::board_source::{self, BoardRead, BoardSource};
use crate::tools::{get_path, BoardAccess, ToolContext, ToolDef};
use anyhow::Context;
use konnect_sexp::SexpNode;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "checkpoint_board",
            "Save the board's current state (the live snapshot when KiCad holds it, else the \
             saved file) as a named checkpoint under .konnect/checkpoints/, to diff against or \
             restore later. Returns the checkpoint id.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "label": { "type": "string", "description": "Short name, e.g. 'before-autoroute'" },
                    "board_source": board_source::board_source_schema()
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_checkpoint(args, ctx).await }
        ),
        tool!(
            "diff_board",
            "What changed between a checkpoint (default: the latest) and the board now: parts \
             added, removed, moved, rotated or flipped; per net, routed length, segment and via \
             counts; zones. Also lists the board's checkpoints.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "checkpoint": { "type": "string", "description": "Checkpoint id; default the latest" },
                    "board_source": board_source::board_source_schema()
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_diff(args, ctx).await }
        ),
        tool!(
            "restore_checkpoint",
            "Write a checkpoint back to the board file; the current state is checkpointed first \
             ('pre-restore') so the restore itself can be undone. While KiCad holds the board (no \
             need to close it), the board file is written past KiCad's own editor lock and KiCad \
             reloads it (IPC RevertDocument): unsaved editor changes are replaced by the checkpoint \
             (kept as 'pre-restore'; the saved file as 'pre-restore-saved' when it differs), \
             KiCad's undo history starts afresh, and only the board is restored (project, rules and \
             intent files that differ are named; close the project in KiCad and restore again to \
             restore them). Every checkpoint also carries the schematic, which is put back with \
             the ordinary writer, and the response's schematic_sync compares KiCad's netlist of the \
             schematic with the board (with the step that resyncs when they disagree; only: \
             'schematic' restores just the schematic). KiCad's reload is verified item by item by KIID \
             (KiCad lists tracks in another order after a reload; angles modulo 360°; an item \
             without a KIID is matched by content). If KiCad does not reload (busy, an error), the \
             previous board file is put back; if its reload really differs from the checkpoint, \
             KiCad's board from before the restore is written to the file and reloaded, so the \
             editor and the file never disagree, and the error names the differing item, gives \
             board_state, retry false and the way out (restore with the board closed in KiCad). \
             Revision-checked write.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "checkpoint": { "type": "string" },
                    "only": { "type": "string", "enum": ["schematic"], "description": "Restore only the checkpoint's schematic and leave the board as it is; a safety checkpoint of the current schematic is taken first and named" },
                    "pads": { "type": "array", "items": { "type": "string" }, "description": "With only 'schematic': put back only these pads' labels (REF.PAD), as the checkpoint's schematic has them (the step resync_schematic names); every other pin must keep its net" }
                },
                "required": ["board", "checkpoint"]
            }),
            |args, ctx| async move { handle_restore(args, ctx).await }
        )
        // Review L1: live first (KiCad reloads the open board), the file
        // restore only when no KiCad holds it. `konnect install` builds its
        // Claude Code hooks from this: `pre-pcb-closed` would tell the AI to
        // have the user close the board this call reloads.
        .with_board_access(BoardAccess::LivePreferredWithFallback),
    ]
}

fn checkpoint_dir(board: &Path) -> PathBuf {
    let stem = board.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    board.parent().unwrap_or(Path::new(".")).join(".konnect").join("checkpoints").join(stem)
}

fn list(board: &Path) -> Vec<(String, Value)> {
    let dir = checkpoint_dir(board);
    let mut out: Vec<(String, Value)> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "json"))
                .filter_map(|p| {
                    // Only `<id>.json` is metadata: ids have no dots, and the
                    // saved `<id>.intent.json` sidecar is not a checkpoint.
                    let id = p.file_stem()?.to_string_lossy().to_string();
                    if !valid_id(&id) {
                        return None;
                    }
                    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
                    (meta["id"].as_str() == Some(id.as_str())).then_some((id, meta))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn sanitize(label: &str) -> String {
    label.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(40).collect()
}

/// The project files saved beside each checkpoint, by suffix: the rules and
/// intent the design tools write change as much as the board does, and the
/// schematic (Pass 29 review, H1, user decision): a pin swap changes it with
/// the board, so every restore must put both back. Checkpoints written
/// before carry no schematic; restoring one says so and checks the sync.
const SIDECARS: [&str; 4] = ["kicad_pro", "kicad_dru", "intent.json", "kicad_sch"];

fn sidecar_path(board: &Path, suffix: &str) -> PathBuf {
    let stem = board.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    board.with_file_name(format!("{stem}.{suffix}"))
}

/// A checkpoint id names files in the checkpoint directory only.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 80 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) fn write_checkpoint(board: &Path, content: &str, label: &str, source: &str) -> anyhow::Result<String> {
    write_checkpoint_with(board, content, label, source)
}

/// The board text of checkpoint `id` of `board`, if it exists (Pass 34
/// review M3b: what a net's copper was before an import).
pub(crate) fn checkpoint_board_text(board: &Path, id: &str) -> Option<String> {
    if !valid_id(id) {
        return None;
    }
    std::fs::read_to_string(checkpoint_dir(board).join(format!("{id}.kicad_pcb"))).ok()
}

/// The schematic a checkpoint of `board` carries.
pub(crate) fn checkpoint_schematic_path(board: &Path) -> PathBuf {
    sidecar_path(board, "kicad_sch")
}

/// Remove a checkpoint a refused call wrote and never used (Pass 29 review,
/// Low 10: nothing changed, so nothing to go back to).
pub(crate) fn discard_checkpoint(board: &Path, id: &str) {
    if !valid_id(id) {
        return;
    }
    let dir = checkpoint_dir(board);
    for suffix in ["kicad_pcb", "json"].iter().chain(SIDECARS.iter()) {
        let _ = std::fs::remove_file(dir.join(format!("{id}.{suffix}")));
    }
}

/// What a recovery restore did (Pass 31 final check N1: the caller's
/// `rolled_back` must come from this, not be assumed).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Recovery {
    pub restored: bool,
    /// The outcome in one line ("failed: …" when not restored).
    pub summary: String,
}

/// Restore a checkpoint as `restore_checkpoint` does, from another tool's
/// failure path (`apply_pin_swaps` after a board commit it could not verify,
/// `tidy_routes` after a failed live gate).
pub(crate) async fn restore_for_recovery(ctx: &ToolContext, board: &Path, id: &str) -> Recovery {
    match handle_restore(&json!({"board": board, "checkpoint": id}), ctx).await {
        Ok(result) => {
            let text = result.content.iter().find_map(|c| match c {
                crate::mcp::protocol::ToolContent::Text { text } => Some(text.clone()),
                _ => None,
            }).unwrap_or_default();
            Recovery { restored: !result.is_error, summary: format!("{}{}", if result.is_error { "failed: " } else { "" }, text.chars().take(400).collect::<String>()) }
        }
        Err(e) => Recovery { restored: false, summary: format!("failed: {e:#}") },
    }
}

fn write_checkpoint_with(board: &Path, content: &str, label: &str, source: &str) -> anyhow::Result<String> {
    let dir = checkpoint_dir(board);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    // Checkpoints are local state: `.konnect/checkpoints/` ignores itself
    // (Pass 28, Low 9; the route log does the same).
    if let Some(parent) = dir.parent() {
        crate::tools::route_log::ensure_ignored(parent, "Konnect's board checkpoints (checkpoint_board, restore_checkpoint)")?;
    }
    let stamp = chrono_like_stamp();
    let mut id = format!("{stamp}-{}", sanitize(label));
    let mut n = 1;
    while dir.join(format!("{id}.kicad_pcb")).exists() {
        n += 1;
        id = format!("{stamp}-{}-{n}", sanitize(label));
    }
    konnect_sexp::write_new_atomic(&dir.join(format!("{id}.kicad_pcb")), content)?;
    let mut sidecars = serde_json::Map::new();
    // Review A-3: the project files beside the real board file, as restore
    // writes them (a board named through a symlink elsewhere has none, or
    // another project's, beside the link).
    let real = board.canonicalize().unwrap_or_else(|_| board.to_path_buf());
    for suffix in SIDECARS {
        if let Ok(text) = std::fs::read_to_string(sidecar_path(&real, suffix)) {
            konnect_sexp::write_new_atomic(&dir.join(format!("{id}.{suffix}")), &text)?;
            sidecars.insert(suffix.to_string(), json!(sha256(&text)));
        }
    }
    let meta = json!({
        "id": id,
        "label": label,
        "source": source,
        "sha256": sha256(content),
        "bytes": content.len(),
        "sidecars": sidecars,
    });
    konnect_sexp::write_new_atomic(&dir.join(format!("{id}.json")), &serde_json::to_string_pretty(&meta)?)?;
    Ok(id)
}

/// `YYYYMMDD-HHMMSS` in UTC, sortable.
pub(crate) fn chrono_like_stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

async fn current(args: &Value, ctx: &ToolContext, board: &Path) -> anyhow::Result<Result<(String, String), CallToolResult>> {
    let source = match BoardSource::from_args(args) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e)),
    };
    Ok(match board_source::read_board(ctx, board, source, "board checkpoint", |c, d| c.save_document_to_string_in(d)).await? {
        BoardRead::Live(text) => Ok((text, "live".into())),
        BoardRead::Saved(saved) => Ok((
            std::fs::read_to_string(board).with_context(|| format!("read {}", board.display()))?,
            format!("saved file ({})", saved.detail()),
        )),
        BoardRead::Refused(result) => Err(result),
    })
}

async fn handle_checkpoint(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let label = args["label"].as_str().unwrap_or("checkpoint");
    let (content, source) = match current(args, ctx, &board).await? {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let id = write_checkpoint(&board, &content, label, &source)?;
    Ok(CallToolResult::json(&json!({
        "checkpoint": id,
        "source": source,
        "path": checkpoint_dir(&board).join(format!("{id}.kicad_pcb")),
        "checkpoints": list(&board).len(),
    })))
}

// ─── Semantic diff ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
struct Part {
    reference: String,
    footprint: String,
    x: f64,
    y: f64,
    rotation: f64,
    back: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct NetRouting {
    segments: usize,
    vias: usize,
    length_mm: f64,
    /// Routed length per `layer@width`, so a reroute at another width or on
    /// another layer shows even when counts and length are unchanged.
    copper: BTreeMap<String, f64>,
}

/// Footprints keyed by their UUID (references repeat: `REF**`, `H1`
/// twice, an unannotated `R?`), falling back to the reference.
fn parts(tree: &SexpNode) -> BTreeMap<String, Part> {
    let mut out = BTreeMap::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for fp in konnect_sexp::board::footprints(tree) {
        let Some(reference) = fp
            .find_all("property")
            .into_iter()
            .find(|p| p.get(1).and_then(SexpNode::as_str) == Some("Reference"))
            .and_then(|p| p.get(2))
            .and_then(SexpNode::as_str)
        else {
            continue;
        };
        let at = fp.find("at");
        let key = match fp.find_str("uuid") {
            Some(uuid) => uuid.to_string(),
            None => {
                let n = seen.entry(reference.to_string()).or_insert(0);
                *n += 1;
                if *n == 1 { reference.to_string() } else { format!("{reference}#{n}") }
            }
        };
        out.insert(
            key,
            Part {
                reference: reference.to_string(),
                footprint: fp.get(1).and_then(SexpNode::as_str).unwrap_or("").to_string(),
                x: at.and_then(|a| a.get_f64(1)).unwrap_or(0.0),
                y: at.and_then(|a| a.get_f64(2)).unwrap_or(0.0),
                rotation: at.and_then(|a| a.get_f64(3)).unwrap_or(0.0),
                back: fp.find_str("layer") == Some("B.Cu"),
            },
        );
    }
    out
}

fn routing(tree: &SexpNode) -> BTreeMap<String, NetRouting> {
    let mut out: BTreeMap<String, NetRouting> = BTreeMap::new();
    for t in konnect_sexp::board::tracks(tree).items {
        let e = out.entry(t.net.unwrap_or_default()).or_default();
        let len = (t.x2 - t.x1).hypot(t.y2 - t.y1);
        e.segments += 1;
        e.length_mm += len;
        *e.copper.entry(format!("{}@{:.3}", t.layer, t.width)).or_insert(0.0) += len;
    }
    // Review A-5: an arc's net through the net table, so a KiCad <= 9 board's
    // numeric (net 3) names its net (tracks and vias already do).
    let table = konnect_sexp::board::net_table(tree);
    for arc in tree.find_all("arc") {
        let p = |tag: &str| arc.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
        if let (Some(s), Some(m), Some(e)) = (p("start"), p("mid"), p("end")) {
            let net = table.item_net(arc).unwrap_or_default();
            let pts = crate::tools::fanout::sample_arc(s, m, e, 16);
            let entry = out.entry(net).or_default();
            let len = pts.windows(2).map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1)).sum::<f64>();
            entry.segments += 1;
            entry.length_mm += len;
            let key = format!("{}@{:.3}", arc.find_str("layer").unwrap_or(""), arc.find_f64("width").unwrap_or(0.0));
            *entry.copper.entry(key).or_insert(0.0) += len;
        }
    }
    for v in konnect_sexp::board::vias(tree).items {
        out.entry(v.net.unwrap_or_default()).or_default().vias += 1;
    }
    out
}

fn zones(tree: &SexpNode) -> BTreeSet<String> {
    konnect_sexp::board::zones(tree)
        .items
        .into_iter()
        .map(|z| format!("{} on {}", z.net.unwrap_or_else(|| "(keep-out)".into()), z.layers.join(",")))
        .collect()
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Hashes of what the part, routing and zone summaries do not cover. Zone
/// fills are left out (a refill is not a design change).
fn other_digests(tree: &SexpNode) -> BTreeMap<&'static str, String> {
    let digest = |parts: Vec<String>| sha256(&parts.join("\n"));
    let on_edge = |n: &SexpNode| n.find_str("layer") == Some("Edge.Cuts");
    let mut edge = Vec::new();
    for node in tree.children().unwrap_or(&[]) {
        if node.head().is_some_and(|h| h.starts_with("gr_")) && on_edge(node) {
            edge.push(format!("{node:?}"));
        }
    }
    for fp in konnect_sexp::board::footprints(tree) {
        for node in fp.children().unwrap_or(&[]) {
            if node.head().is_some_and(|h| h.starts_with("fp_")) && on_edge(node) {
                edge.push(format!("{:?}|{node:?}", fp.find("at")));
            }
        }
    }
    let zones = tree
        .find_all("zone")
        .iter()
        .map(|z| {
            let kept: Vec<String> = z
                .children()
                .unwrap_or(&[])
                .iter()
                .filter(|c| !matches!(c.head(), Some("filled_polygon" | "fill_segments")))
                .map(|c| format!("{c:?}"))
                .collect();
            kept.join("|")
        })
        .collect();
    let mut pads: Vec<String> = crate::tools::fanout::copper_pads(tree)
        .into_iter()
        .map(|p| format!("{}.{}={}", p.reference, p.number, p.net.unwrap_or_default()))
        .collect();
    pads.sort();
    let setup = ["setup", "layers", "general"].iter().map(|t| format!("{:?}", tree.find(t))).collect();
    BTreeMap::from([
        ("edge_cuts", digest(edge)),
        ("zone_outlines_and_settings", digest(zones)),
        ("pad_nets", digest(pads)),
        ("board_setup_and_stackup", digest(setup)),
    ])
}

pub(crate) fn diff_trees(before: &SexpNode, after: &SexpNode) -> Value {
    let (pa, pb) = (parts(before), parts(after));
    let added: Vec<&String> = pb.iter().filter(|(k, _)| !pa.contains_key(*k)).map(|(_, p)| &p.reference).collect();
    let removed: Vec<&String> = pa.iter().filter(|(k, _)| !pb.contains_key(*k)).map(|(_, p)| &p.reference).collect();
    let mut moved = Vec::new();
    for (key, a) in &pa {
        let Some(b) = pb.get(key) else { continue };
        let distance = (b.x - a.x).hypot(b.y - a.y);
        let rotated = (b.rotation - a.rotation).rem_euclid(360.0) > 1e-6;
        if distance > 1e-4 || rotated || a.back != b.back || a.footprint != b.footprint || a.reference != b.reference {
            moved.push(json!({
                "reference": b.reference,
                "renamed_from": (a.reference != b.reference).then(|| a.reference.clone()),
                "from": { "x": a.x, "y": a.y, "rotation": a.rotation },
                "to": { "x": b.x, "y": b.y, "rotation": b.rotation },
                "distance_mm": r3(distance),
                "flipped": a.back != b.back,
                "footprint_changed": (a.footprint != b.footprint).then(|| json!({"from": a.footprint, "to": b.footprint})),
            }));
        }
    }
    let (ra, rb) = (routing(before), routing(after));
    let nets: BTreeSet<&String> = ra.keys().chain(rb.keys()).collect();
    let mut routed = Vec::new();
    for net in nets {
        let a = ra.get(net).cloned().unwrap_or_default();
        let b = rb.get(net).cloned().unwrap_or_default();
        let keys: BTreeSet<&String> = a.copper.keys().chain(b.copper.keys()).collect();
        let copper_changed = keys.iter().any(|k| (a.copper.get(*k).unwrap_or(&0.0) - b.copper.get(*k).unwrap_or(&0.0)).abs() > 1e-3);
        if a.segments != b.segments || a.vias != b.vias || (a.length_mm - b.length_mm).abs() > 1e-3 || copper_changed {
            let per = |r: &NetRouting| r.copper.iter().map(|(k, v)| (k.clone(), json!(r3(*v)))).collect::<serde_json::Map<_, _>>();
            routed.push(json!({
                "net": net,
                "segments": [a.segments, b.segments],
                "vias": [a.vias, b.vias],
                "length_mm": [r3(a.length_mm), r3(b.length_mm)],
                "length_by_layer_and_width": [per(&a), per(&b)],
            }));
        }
    }
    let (za, zb) = (zones(before), zones(after));
    let total = |r: &BTreeMap<String, NetRouting>| {
        (r.values().map(|n| n.segments).sum::<usize>(), r.values().map(|n| n.vias).sum::<usize>(), r3(r.values().map(|n| n.length_mm).sum::<f64>()))
    };
    let (ta, tb) = (total(&ra), total(&rb));
    let (da, db) = (other_digests(before), other_digests(after));
    let other: Vec<&str> = da.iter().filter(|(k, v)| db.get(*k) != Some(*v)).map(|(k, _)| *k).collect();
    json!({
        "summary": {
            "parts_added": added.len(),
            "parts_removed": removed.len(),
            "parts_moved": moved.len(),
            "nets_with_routing_changes": routed.len(),
            "segments": [ta.0, tb.0],
            "vias": [ta.1, tb.1],
            "routed_length_mm": [ta.2, tb.2],
            "zones_added": zb.difference(&za).count(),
            "zones_removed": za.difference(&zb).count(),
            "other_changes": other.len(),
        },
        "other_changes": other,
        "parts": { "added": added, "removed": removed, "moved": moved },
        "routing": routed,
        "zones": { "added": zb.difference(&za).collect::<Vec<_>>(), "removed": za.difference(&zb).collect::<Vec<_>>() },
        "note": "pairs are [checkpoint, now]",
    })
}

async fn handle_diff(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let checkpoints = list(&board);
    let wanted = args["checkpoint"].as_str();
    let Some((id, meta)) = (match wanted {
        Some(id) => checkpoints.iter().find(|(i, _)| i == id).cloned(),
        None => checkpoints.last().cloned(),
    }) else {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: "checkpoint".into(), reason: "no such checkpoint; call checkpoint_board first".into() },
            "No such checkpoint for this board",
        ));
    };
    let (now, source) = match current(args, ctx, &board).await? {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let before_text = std::fs::read_to_string(checkpoint_dir(&board).join(format!("{id}.kicad_pcb")))?;
    let before = konnect_sexp::parse_sexp(&before_text).context("parse checkpoint")?;
    let after = konnect_sexp::parse_sexp(&now).context("parse board")?;
    let mut body = diff_trees(&before, &after);
    body["checkpoint"] = json!(id);
    body["checkpoint_label"] = meta["label"].clone();
    body["source"] = json!(source);
    body["identical"] = json!(sha256(&now) == meta["sha256"].as_str().unwrap_or(""));
    let mut files = serde_json::Map::new();
    for suffix in SIDECARS {
        let then = meta["sidecars"][suffix].as_str();
        // Review A-3: compared with the files beside the real board file.
        let current = std::fs::read_to_string(sidecar_path(&board.canonicalize().unwrap_or_else(|_| board.to_path_buf()), suffix)).ok().map(|t| sha256(&t));
        let state = match (then, current.as_deref()) {
            (None, None) => continue,
            (Some(a), Some(b)) if a == b => "unchanged",
            (Some(_), Some(_)) => "changed",
            (None, Some(_)) => if meta.get("sidecars").is_some() { "added" } else { "not in checkpoint" },
            (Some(_), None) => "removed",
        };
        files.insert(suffix.to_string(), json!(state));
    }
    body["project_files"] = Value::Object(files);
    body["checkpoints"] = json!(checkpoints.iter().map(|(i, m)| json!({"id": i, "label": m["label"]})).collect::<Vec<_>>());
    Ok(CallToolResult::json(&body))
}

// ─── Restore into the board KiCad holds ─────────────────────────────────────

/// What a restore into the open board did, with the two checkpoints that keep
/// the state before it (review M1: KiCad's live board, and the board file
/// when it held another state, e.g. an unsaved round in KiCad).
struct LiveRestore {
    live_before: String,
    saved_before: Option<String>,
    outcome: LiveOutcome,
}

enum LiveOutcome {
    /// KiCad reloaded the checkpoint, and its board matches it.
    Restored,
    /// The board file was (or may have been) written, then the restore
    /// failed at `stage`; `put_back` says whether the previous file bytes
    /// were written back (review M1).
    Failed { stage: FailStage, put_back: Result<PutBack, PutBackFailed> },
}

/// Writing the previous bytes back failed (re-review R3): the error, and
/// what the board file was found to hold afterwards (re-read and hashed,
/// never assumed).
struct PutBackFailed {
    error: String,
    disk: String,
}

enum FailStage {
    /// The write past the lock reported an error, and the file changed.
    Write(String),
    /// `RevertDocument` failed; `busy` when KiCad said AS_BUSY (it checks
    /// for busy before reloading: `handleRevertDocument`, doc DB
    /// `kicad-10-0-8-api-handler-pcb` line 278).
    Reload { busy: bool, failure: konnect_ipc::IpcFailure },
    /// KiCad reloaded, but its board could not be read back.
    Readback(konnect_ipc::IpcFailure),
    /// KiCad reloaded, but its board does not match the checkpoint: where.
    Mismatch(String),
}

enum PutBack {
    /// The previous bytes are on disk again.
    Written,
    /// The file was never changed (it already held the checkpoint's bytes).
    Untouched,
    /// Pass 33: KiCad had reloaded the checkpoint (which then read back
    /// differently), so putting the old file back would leave the editor and
    /// the file disagreeing. Instead KiCad's board from before the restore
    /// was written to the file and KiCad reloaded it: both hold that board.
    /// `None` when the second read-back matches it by KIID, else the
    /// difference (KiCad still shows what the file holds: it read it).
    EditorBack(Option<String>),
    /// Pass 33: the second reload failed; the file holds the checkpoint
    /// again, which is what KiCad loaded the first time.
    CheckpointKept(String),
    /// Pass 33: KiCad reloaded but could not be read back; the file keeps
    /// the checkpoint KiCad loaded (unverified), so they agree.
    LoadedUnverified,
}

/// What the board file holds, re-read and hashed (re-review R3).
fn disk_state(file: &Path, saved: &str, restored: &str) -> String {
    match std::fs::read_to_string(file) {
        Ok(now) if now == saved => "the board file holds its previous bytes after all".to_string(),
        Ok(now) if now == restored => format!("the board file holds the checkpoint (sha256 {})", &sha256(&now)[..12]),
        Ok(now) => format!(
            "the board file holds neither its previous bytes nor the checkpoint (sha256 {}; e.g. a save in KiCad in between): read it before saving anything",
            &sha256(&now)[..12]
        ),
        Err(e) => format!("the board file cannot be read ({e})"),
    }
}

/// Inside the IPC call that bound the board in the connected KiCad (`held`:
/// the proof and the resolved file, re-review R1/R2): checkpoint the live
/// board and (when it differs) the saved file, write the checkpoint to the
/// board file past KiCad's own lock (`HeldBoard::replace_file_past_lock`,
/// the one such write), have KiCad reload it, verify. Any failure after the
/// write puts the previous file bytes back (review M1). Errors returned as
/// `Err` happened before anything was written. Checkpoints are kept under
/// `requested`, where restore_checkpoint finds them.
fn restore_into_open_board(
    client: &konnect_ipc::client::KiCadIpcClient,
    held: crate::tools::held_board::HeldBoard,
    requested: &Path,
    restored: &str,
) -> anyhow::Result<LiveRestore> {
    use crate::tools::route_log::sha256_hex;
    let file = held.path();
    let live_text = client.save_document_to_string_in(held.document())?;
    let saved = konnect_sexp::writer::read_consistent(file).map_err(|e| anyhow::anyhow!("read {}: {e}", file.display()))?;
    let live_before = write_checkpoint(requested, &live_text, "pre-restore", "live")?;
    // The saved file is kept too when it holds another state than KiCad's
    // board (an unsaved round), so even a failed put-back loses nothing.
    let saved_before = if sha256_hex(&saved) != sha256_hex(&live_text) {
        Some(write_checkpoint(requested, &saved, "pre-restore-saved", "saved file")?)
    } else {
        None
    };
    let put_back = |written: bool| -> Result<PutBack, PutBackFailed> {
        if !written {
            return Ok(PutBack::Untouched);
        }
        held.replace_file_past_lock(restored, &saved)
            .map(|()| PutBack::Written)
            .map_err(|e| PutBackFailed { error: format!("{e:#}"), disk: disk_state(file, &saved, restored) })
    };
    let finish = |outcome| Ok(LiveRestore { live_before: live_before.clone(), saved_before: saved_before.clone(), outcome });
    let written = saved != restored;
    if written {
        if let Err(error) = held.replace_file_past_lock(&saved, restored) {
            // Refused before the rename (a conflict, a scratch-file error):
            // nothing was written, a plain refusal.
            if std::fs::read_to_string(file).ok().as_deref() == Some(saved.as_str()) {
                return Err(error);
            }
            return finish(LiveOutcome::Failed { stage: FailStage::Write(format!("{error:#}")), put_back: put_back(true) });
        }
    }
    if let Err(error) = client.revert_document_in(held.document()) {
        let busy = konnect_ipc::ApiStatusError::from_error(&error)
            .is_some_and(|s| s.code == konnect_ipc::gen::kiapi::common::ApiStatusCode::AsBusy as i32);
        return finish(LiveOutcome::Failed { stage: FailStage::Reload { busy, failure: konnect_ipc::IpcFailure::from_error(error) }, put_back: put_back(written) });
    }
    // Pass 33 (board run N1): compared by KIID, not in item order. KiCad 10
    // writes tracks sorted by net code (`cmp_tracks`, docdb
    // `kicad-10-0-8-pcb-io-kicad-sexpr`), the file names nets only, and a
    // reload renumbers them: the same board, another order.
    match client.save_document_to_string_in(held.document()) {
        Ok(after) => match same_board_difference_named(&after, restored, ("KiCad's reload", "the checkpoint")) {
            None => finish(LiveOutcome::Restored),
            Some(diff) => {
                // KiCad shows its reading of the checkpoint file now. The
                // editor and the file must not be left disagreeing (Pass 33):
                // put KiCad's own board from before the restore in the file
                // and have KiCad reload it.
                let back = editor_back(client, &held, restored, &live_text);
                finish(LiveOutcome::Failed { stage: FailStage::Mismatch(diff), put_back: back })
            }
        },
        // KiCad loaded the checkpoint file; it stays in the file (Pass 33).
        Err(error) => finish(LiveOutcome::Failed { stage: FailStage::Readback(konnect_ipc::IpcFailure::from_error(error)), put_back: Ok(PutBack::LoadedUnverified) }),
    }
}

/// After a reload that read back differently: write KiCad's pre-restore
/// board (`live_text`) to the file and reload it, so KiCad and the file
/// hold the same board again (Pass 33). If that reload fails, the
/// checkpoint goes back into the file: KiCad still shows its first reload of
/// it, so they agree on that.
fn editor_back(client: &konnect_ipc::client::KiCadIpcClient, held: &crate::tools::held_board::HeldBoard, restored: &str, live_text: &str) -> Result<PutBack, PutBackFailed> {
    let file = held.path();
    if let Err(e) = held.replace_file_past_lock(restored, live_text) {
        return Err(PutBackFailed { error: format!("{e:#}"), disk: disk_state(file, live_text, restored) });
    }
    match client.revert_document_in(held.document()) {
        Ok(()) => match client.save_document_to_string_in(held.document()) {
            Ok(now) => Ok(PutBack::EditorBack(same_board_difference_named(&now, live_text, ("KiCad's second reload", "KiCad's board before the restore")))),
            Err(e) => Ok(PutBack::EditorBack(Some(format!("not read back: {}", konnect_ipc::IpcFailure::from_error(e).message())))),
        },
        Err(e) => {
            let why = konnect_ipc::IpcFailure::from_error(e).message().to_string();
            held.replace_file_past_lock(live_text, restored)
                .map(|()| PutBack::CheckpointKept(why))
                .map_err(|e| PutBackFailed { error: format!("{e:#}"), disk: disk_state(file, live_text, restored) })
        }
    }
}

/// Where two board texts differ as KiCad reads them in order (kept for the
/// tests that pin what the KIID comparison adds), or `None` when they
/// hold the same board. Equal byte for byte, or equal as trees (whitespace
/// aside; a footprint's own `version`/`generator` ignored, which the editor's
/// text carries and the file does not) with angles compared modulo 360°
/// (Pass 31, board run #2): `SaveDocumentToString`
/// writes a text angle as the editor holds it (`FormatAngle(GetTextAngle())`,
/// docdb `kicad-10-0-8-pcb-io-kicad-sexpr`), and a footprint rotated over IPC
/// holds `-90`; KiCad's file loader normalises it, so the reload reads `270`.
/// An offline load and save of the module's checkpoints by KiCad's own
/// loader differs in nothing else. Angles are the third value of `(at x y a)`
/// and the value of `(angle a)`.
#[cfg(test)]
pub(crate) fn board_text_difference(a: &str, b: &str) -> Option<String> {
    if a == b {
        return None;
    }
    let (Ok(ta), Ok(tb)) = (konnect_sexp::parse_sexp(a), konnect_sexp::parse_sexp(b)) else {
        return Some("a board text does not parse".to_string());
    };
    let mut path = Vec::new();
    tree_difference(&ta, &tb, None, &mut path)
}

/// As [`board_text_difference`], but the board's top-level items that carry
/// a KIID are compared as a set keyed by it, not in order (Pass 31 review
/// H2): KiCad's file save and its `SaveDocumentToString` list tracks in a
/// different order, so the same board read from both differs in item order
/// only. Items without a KIID (header, layers, setup) are compared in order.
pub(crate) fn same_board_difference(a: &str, b: &str) -> Option<String> {
    same_board_difference_named(a, b, ("the first board", "the second board"))
}

/// As [`same_board_difference`], naming the two sides (`names.0` for `a`).
/// Review L4: an item without a KIID on one side (KiCad's loader gives one
/// to an item that had none) is matched to the other side by its content,
/// not reported as a difference; a real difference names the item (kind,
/// net, place, KIID) and the side that has it.
pub(crate) fn same_board_difference_named(a: &str, b: &str, names: (&str, &str)) -> Option<String> {
    if a == b {
        return None;
    }
    let (Ok(ta), Ok(tb)) = (konnect_sexp::parse_sexp(a), konnect_sexp::parse_sexp(b)) else {
        return Some("a board text does not parse".to_string());
    };
    let split = |t: &SexpNode| -> (Vec<SexpNode>, BTreeMap<String, SexpNode>, usize) {
        let mut plain = Vec::new();
        let mut keyed = BTreeMap::new();
        let mut duplicates = 0;
        for item in t.children().unwrap_or(&[]).iter().skip(1) {
            match item_kiid(item) {
                Some(id) => {
                    if keyed.insert(id, item.clone()).is_some() {
                        duplicates += 1;
                    }
                }
                None => plain.push(item.clone()),
            }
        }
        (plain, keyed, duplicates)
    };
    let (pa, ka, da) = split(&ta);
    let (pb, kb, db) = split(&tb);
    if da + db > 0 {
        return Some("a board text repeats a KIID".to_string());
    }
    // Items on both sides by KIID: compared field by field.
    for (id, item) in &ka {
        if let Some(other) = kb.get(id) {
            let mut path = vec![format!("kicad_pcb > {}", describe_item(item))];
            if let Some(diff) = tree_difference(item, other, None, &mut path) {
                return Some(diff);
            }
        }
    }
    // The rest (items without a KIID, and KIIDs on one side only): matched
    // by content without the KIID, as a multiset.
    let rest_a: Vec<&SexpNode> = pa.iter().chain(ka.iter().filter(|(k, _)| !kb.contains_key(*k)).map(|(_, v)| v)).collect();
    let mut rest_b: Vec<(String, &SexpNode)> = pb.iter().chain(kb.iter().filter(|(k, _)| !ka.contains_key(*k)).map(|(_, v)| v)).map(|n| (content_key(n, None), n)).collect();
    for item in rest_a {
        let key = content_key(item, None);
        match rest_b.iter().position(|(k, _)| *k == key) {
            Some(i) => {
                rest_b.swap_remove(i);
            }
            None => return Some(format!("{} is only in {}", describe_item(item), names.0)),
        }
    }
    rest_b.first().map(|(_, item)| format!("{} is only in {}", describe_item(item), names.1))
}

fn item_kiid(item: &SexpNode) -> Option<String> {
    item.children().and_then(|c| c.iter().find(|n| n.head() == Some("uuid"))).and_then(|u| u.children().and_then(|c| c.get(1)).and_then(|v| v.as_str().map(str::to_string)))
}

/// An item's content without its KIID (and a footprint's own
/// version/generator), angles modulo 360°: the key that matches an item KiCad
/// gave a KIID to with the same item without one.
fn content_key(node: &SexpNode, parent: Option<&str>) -> String {
    use konnect_sexp::SexpNode as N;
    match node {
        N::Atom(x) => x.clone(),
        N::Str(x) => format!("{x:?}"),
        N::List(xs) => {
            let head = node.head().unwrap_or("");
            let mut out = String::from("(");
            let mut i = 0;
            for x in xs {
                if matches!(x.head(), Some("uuid")) || (head == "footprint" && matches!(x.head(), Some("version" | "generator" | "generator_version"))) {
                    continue;
                }
                let angle = (head == "at" && i == 3) || (head == "angle" && i == 1);
                let text = match (angle, x) {
                    (true, N::Atom(v)) => v.parse::<f64>().map(|f| { let r = f.rem_euclid(360.0); format!("{:.6}", if (360.0 - r).abs() < 1e-9 { 0.0 } else { r }) }).unwrap_or_else(|_| v.clone()),
                    _ => content_key(x, Some(head)),
                };
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(&text);
                i += 1;
            }
            let _ = parent;
            out.push(')');
            out
        }
    }
}

/// A board item in a few words: kind, reference or net, place, KIID.
fn describe_item(item: &SexpNode) -> String {
    let child = |h: &str| item.children().and_then(|c| c.iter().find(|n| n.head() == Some(h)));
    let atom = |n: &SexpNode, i: usize| n.children().and_then(|c| c.get(i)).and_then(|v| v.as_str()).map(str::to_string);
    let kind = item.head().unwrap_or("item").to_string();
    let mut parts = Vec::new();
    if kind == "footprint" {
        if let Some(r) = item.children().and_then(|c| c.iter().find(|n| n.head() == Some("property") && atom(n, 1).as_deref() == Some("Reference"))).and_then(|n| atom(n, 2)) {
            parts.push(r);
        }
    }
    if let Some(net) = child("net").and_then(|n| atom(n, 1)) {
        parts.push(format!("net {net}"));
    }
    for h in ["start", "at"] {
        if let Some(p) = child(h) {
            if let (Some(x), Some(y)) = (atom(p, 1), atom(p, 2)) {
                parts.push(format!("{h} {x} {y}"));
                break;
            }
        }
    }
    if let Some(layer) = child("layer").and_then(|n| atom(n, 1)) {
        parts.push(layer);
    }
    match item_kiid(item) {
        Some(id) => parts.push(format!("KIID {id}")),
        None => parts.push("no KIID".to_string()),
    }
    format!("{kind} ({})", parts.join(", "))
}

fn angles_equal(a: &str, b: &str) -> bool {
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => {
            let d = (x - y).rem_euclid(360.0);
            d < 1e-6 || 360.0 - d < 1e-6
        }
        _ => false,
    }
}

fn tree_difference(a: &SexpNode, b: &SexpNode, angle: Option<()>, path: &mut Vec<String>) -> Option<String> {
    use konnect_sexp::SexpNode as N;
    let at = |path: &[String]| if path.is_empty() { "the top level".to_string() } else { path.join(" > ") };
    match (a, b) {
        (N::Atom(x), N::Atom(y)) if x == y || (angle.is_some() && angles_equal(x, y)) => None,
        (N::Str(x), N::Str(y)) if x == y => None,
        (N::List(xs), N::List(ys)) => {
            let head = a.head().unwrap_or("?").to_string();
            // A footprint's own version/generator: SaveDocumentToString
            // writes them, the board file does not (offline exports, Pass 31).
            let strip = |list: &[SexpNode]| -> Vec<SexpNode> {
                list.iter().filter(|n| head != "footprint" || !matches!(n.head(), Some("version" | "generator" | "generator_version"))).cloned().collect()
            };
            let (xs, ys) = (strip(xs), strip(ys));
            if xs.len() != ys.len() {
                return Some(format!("{} > {head}: {} vs {} elements", at(path), xs.len(), ys.len()));
            }
            path.push(head.clone());
            for (i, (x, y)) in xs.iter().zip(ys.iter()).enumerate() {
                let is_angle = (head == "at" && i == 3 && xs.len() >= 4) || (head == "angle" && i == 1 && xs.len() == 2);
                if let Some(diff) = tree_difference(x, y, is_angle.then_some(()), path) {
                    path.pop();
                    return Some(diff);
                }
            }
            path.pop();
            None
        }
        _ => Some(format!("{}: {} vs {}", at(path), a.as_str().unwrap_or("(list)"), b.as_str().unwrap_or("(list)"))),
    }
}

/// The response for a restore into the open board: on success the
/// checkpoints; on failure what is on disk and what KiCad shows (M1).
fn live_restore_result(board: &Path, id: &str, sidecars: &[(PathBuf, String)], schematics: &[String], done: LiveRestore) -> CallToolResult {
    let LiveRestore { live_before, saved_before, outcome } = done;
    let before = match &saved_before {
        Some(saved) => format!("KiCad's board before the restore is checkpoint '{live_before}', the board file before it is checkpoint '{saved}'"),
        None => format!("the board before the restore is checkpoint '{live_before}' (KiCad's board and the board file held the same state)"),
    };
    let (stage, put_back) = match outcome {
        LiveOutcome::Restored => {
            let not_restored: Vec<String> = sidecars
                .iter()
                .filter(|(path, text)| std::fs::read_to_string(path).ok().as_deref() != Some(text.as_str()))
                .map(|(path, _)| path.display().to_string())
                .collect();
            return CallToolResult::json(&json!({
                "restored": id,
                "method": "live: board file written, KiCad reloaded it (RevertDocument)",
                "files": std::iter::once(board.display().to_string()).chain(schematics.iter().cloned()).collect::<Vec<_>>(),
                "previous_state_checkpoint": live_before,
                "saved_file_checkpoint": saved_before,
                "editor_lock": "KiCad holds this board (checked over IPC), so the board file was written past KiCad's editor lock, which was left in place",
                "not_restored": not_restored,
                "note": if not_restored.is_empty() {
                    "KiCad's board and the board file now match the checkpoint; KiCad's undo history starts afresh".to_string()
                } else {
                    "KiCad's board and the board file now match the checkpoint; the project files named in not_restored differ from it: close the project in KiCad and call restore_checkpoint again to restore them".to_string()
                },
            }));
        }
        LiveOutcome::Failed { stage, put_back } => (stage, put_back),
    };
    let path = board.display().to_string();
    let (what, editor, uncertain, busy) = match &stage {
        FailStage::Write(e) => (format!("writing the board file failed after it changed ({e})"), "KiCad was not asked to reload, so its board is unchanged", false, false),
        FailStage::Reload { busy, failure } => (
            format!("KiCad did not reload the board ({})", failure.message()),
            if matches!(failure, konnect_ipc::IpcFailure::Uncertain(_)) {
                "KiCad's answer never came, so it may still reload the file: it then shows whatever the board file holds when it reads it"
            } else {
                "KiCad's board is unchanged (unsaved work in it is still there)"
            },
            matches!(failure, konnect_ipc::IpcFailure::Uncertain(_)),
            *busy,
        ),
        FailStage::Readback(failure) => (format!("KiCad reloaded the board, but it could not be read back ({})", failure.message()), "KiCad's board was reloaded from the checkpoint file but is unverified: check it before saving", true, false),
        FailStage::Mismatch(diff) => (format!("KiCad reloaded the board, but its board does not match the checkpoint (compared item by item by KIID, angles modulo 360°; first difference: {diff})"), "", false, false),
    };
    // Review L4: a reload that really differs is decision-ready: what
    // differs (named), where KiCad and the file now stand (one field), no
    // retry (KiCad's loader reads the checkpoint the same way each time), and
    // the way out (the restore with KiCad closed writes the files as they are).
    if let (FailStage::Mismatch(diff), Ok(back @ (PutBack::EditorBack(_) | PutBack::CheckpointKept(_)))) = (&stage, &put_back) {
        let (state, verified) = match back {
            PutBack::EditorBack(None) => ("KiCad's board and the board file both hold KiCad's board from before the restore (reloaded and verified)".to_string(), true),
            PutBack::EditorBack(Some(d)) => (format!("KiCad's board and the board file both hold KiCad's board from before the restore (KiCad reloaded that file; its read-back differs: {d})"), false),
            PutBack::CheckpointKept(why) => (format!("KiCad's board and the board file both hold the checkpoint as KiCad's loader reads it (reloading KiCad's earlier board failed: {why})"), false),
            _ => unreachable!(),
        };
        let message = format!(
            "Checkpoint '{id}' was not restored: KiCad's loader reads it differently from what it holds ({diff}). Calling restore_checkpoint again gives the same result. {state}. To restore the checkpoint exactly, ask the user to quit KiCad (the PCB editor and KiCad's project manager, which holds the project file the restore also writes), then call restore_checkpoint again: with KiCad not running the files are written as they are, with no reload."
        );
        let body = json!({
            "message": message,
            "error": ToolErrorKind::HandlerError { reason: message.clone() },
            "difference": diff,
            "board_state": {
                "now": state,
                "verified": verified,
                "kicad_board_before_restore_checkpoint": live_before,
                "board_file_before_restore_checkpoint": saved_before,
            },
            "retry": false,
            "needs_action": [{"action": "restore_with_kicad_closed", "tool": "restore_checkpoint", "args": {"board": board, "checkpoint": id}, "when": "after the user has quit KiCad (PCB editor and project manager)", "why": "KiCad's loader reads this checkpoint differently; with KiCad not running the restore writes the files without a reload (final check N3: closing only the board leaves pcbnew's untitled board or the project manager's project lock, and both still refuse the file restore)"}],
        });
        return CallToolResult::error(body.to_string());
    }
    match put_back {
        Ok(back) => {
            let (disk, editor) = match back {
                PutBack::Written => ("the board file was put back to what it held before, so the saved board is unchanged".to_string(), editor.to_string()),
                PutBack::Untouched => ("the board file was not changed (it already held the checkpoint's bytes)".to_string(), editor.to_string()),
                PutBack::EditorBack(None) => (
                    format!("KiCad's board and the board file both hold KiCad's board from before the restore (checkpoint '{live_before}'; KiCad reloaded it and it reads back the same)"),
                    match &saved_before {
                        Some(saved) => format!("the board file's bytes before the restore are checkpoint '{saved}'"),
                        None => "nothing else changed".to_string(),
                    },
                ),
                PutBack::EditorBack(Some(diff)) => (
                    format!("KiCad's board and the board file both hold KiCad's board from before the restore (checkpoint '{live_before}'): KiCad reloaded that file, but its read-back differs ({diff})"),
                    "check the board before saving".to_string(),
                ),
                PutBack::CheckpointKept(why) => (
                    format!("KiCad's board and the board file both hold the checkpoint as KiCad loaded it (the reload of KiCad's earlier board failed: {why})"),
                    "the reload differs from the checkpoint where named: check the board before saving".to_string(),
                ),
                PutBack::LoadedUnverified => ("the board file holds the checkpoint, which KiCad reloaded".to_string(), editor.to_string()),
            };
            let retry = if busy { "; KiCad was busy (an interactive tool or a dialog): finish or cancel that in KiCad, then call restore_checkpoint again" } else { "" };
            let editor = if editor.is_empty() { String::new() } else { format!(" {}.", sentence(&editor)) };
            let message = format!("Checkpoint '{id}' was not restored: {what}. {}.{editor} {}{retry}.", sentence(&disk), sentence(&before));
            if uncertain {
                CallToolResult::error_kind(
                    ToolErrorKind::IpcOutcomeUnknown { board_state: "unknown".into(), retry_safe: false, reason: message.clone() },
                    message,
                )
            } else {
                CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: message.clone() }, message)
            }
        }
        Err(PutBackFailed { error, disk }) => {
            let editor = if editor.is_empty() { "KiCad shows its reload of the checkpoint, which differs from it where named" } else { editor };
            let message = format!(
                "Checkpoint '{id}' was not restored: {what}. Writing the previous board file back failed ({error}); {disk}. {}. {}: restore_checkpoint with that checkpoint, or File > Save in KiCad, puts a known state back on disk.",
                sentence(editor),
                sentence(&before)
            );
            CallToolResult::error_kind(
                ToolErrorKind::MutationOutcomeUncertain { operation: "restore_checkpoint".into(), path, reason: message.clone() },
                message,
            )
        }
    }
}

/// A clause as a sentence: its first letter upper case.
fn sentence(clause: &str) -> String {
    let mut chars = clause.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// `restore_checkpoint`: the restore itself ([`restore_inner`]), or only the
/// schematic (`only: "schematic"`), then a sync check of the schematic
/// against the board (Pass 29 review, H1).
async fn handle_restore(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let id = args["checkpoint"].as_str().unwrap_or_default().to_string();
    let schematic_only = match args["only"].as_str() {
        None => false,
        Some("schematic") => true,
        Some(other) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::InvalidArgument { field: "only".into(), reason: format!("'{other}' is not 'schematic'") },
                "only must be 'schematic'",
            ))
        }
    };
    let pads: Option<Vec<String>> = args["pads"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
    if pads.is_some() && !schematic_only {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: "pads".into(), reason: "pads restores labels, so it needs only: 'schematic'".into() },
            "pads needs only: 'schematic'",
        ));
    }
    let dir = checkpoint_dir(&board);
    let meta: Value = std::fs::read_to_string(dir.join(format!("{id}.json"))).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let result = if schematic_only { restore_schematic_only(ctx, &board, &id, &meta, pads.as_deref()).await? } else { restore_inner(args, ctx).await? };
    if result.is_error {
        return Ok(result);
    }
    // The board as it is now (KiCad's when it holds it), for the sync check.
    let live = crate::tools::with_board_ipc_classified(ctx, &board, |client, document| client.save_document_to_string_in(document)).await?;
    let text = match live {
        Ok(t) => Some(t),
        Err(_) => konnect_sexp::writer::read_consistent(&board).ok(),
    };
    let Some(text) = text else { return Ok(result) };
    let schematic = crate::tools::schematic_sync::schematic_of(&board);
    let report = crate::tools::schematic_sync::check(ctx, &text, &schematic).await;
    let mut body: Value = result
        .content
        .iter()
        .find_map(|c| match c {
            crate::mcp::protocol::ToolContent::Text { text } => serde_json::from_str(text).ok(),
            _ => None,
        })
        .unwrap_or(Value::Null);
    if !body.is_object() {
        return Ok(result);
    }
    if !schematic_only && schematic.is_file() && !meta["sidecars"]["kicad_sch"].is_string() {
        body["warning"] = json!("this checkpoint holds only the board (written before checkpoints carried the schematic): the schematic was not restored; schematic_sync says whether it still matches the board");
    }
    let mut sync = report.json();
    if report.in_sync == Some(false) {
        let sha = crate::tools::route_log::sha256_hex(&text);
        let actions = crate::tools::schematic_sync::plan_resync(&board, &report, &crate::tools::route_log::read(&board), &sha);
        body["warning"] = json!(format!(
            "THE SCHEMATIC AND THE BOARD DISAGREE on {} pad(s) after this restore: {}",
            report.mismatched.len(),
            crate::tools::schematic_sync::headline(&actions).unwrap_or_default()
        ));
        sync["actions"] = json!(actions);
    }
    body["schematic_sync"] = sync;
    Ok(CallToolResult::json(&body))
}

/// Put back a checkpoint's schematic, or only the labels of `pads` (the
/// step `resync_schematic` names); the board is not touched. A safety
/// checkpoint of the current schematic comes first (re-review R-H1), and
/// KiCad's schematic lock refuses the write.
async fn restore_schematic_only(ctx: &ToolContext, board: &Path, id: &str, meta: &Value, pads: Option<&[String]>) -> anyhow::Result<CallToolResult> {
    let refuse = |reason: String| {
        CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: "checkpoint".into(), reason: reason.clone() }, format!("checkpoint '{id}': {reason}"))
    };
    if !valid_id(id) {
        return Ok(refuse("not a checkpoint id (letters, digits, '-' and '_' only)".into()));
    }
    let Some(recorded) = meta["sidecars"]["kicad_sch"].as_str() else {
        return Ok(refuse("it holds no schematic".into()));
    };
    let stored = checkpoint_dir(board).join(format!("{id}.kicad_sch"));
    let Ok(text) = std::fs::read_to_string(&stored) else {
        return Ok(refuse("its schematic file is missing".into()));
    };
    if sha256(&text) != recorded {
        return Ok(refuse("its schematic does not match the recorded sha256".into()));
    }
    let resolved = board.canonicalize().unwrap_or_else(|_| board.to_path_buf());
    let path = sidecar_path(&resolved, "kicad_sch");
    let now = std::fs::read_to_string(&path).unwrap_or_default();
    // The new schematic: the stored one, or the current one with only the
    // named pads' labels put back as the stored one has them.
    let (new, edits, verify) = match pads {
        None => (text.clone(), Value::Null, None),
        Some(pads) => {
            let (cli, exists) = crate::tools::schematic_sync::kicad_cli(ctx);
            if !exists {
                return Ok(CallToolResult::error(format!("restoring single pads needs KiCad's netlist ({cli} was not found); nothing changed")));
            }
            let then = match crate::tools::schematic_sync::netlist(&cli, &stored).await {
                Ok(n) => n,
                Err(e) => return Ok(CallToolResult::error(format!("{e} (the checkpoint's schematic); nothing changed"))),
            };
            let current = match crate::tools::schematic_sync::netlist(&cli, &path).await {
                Ok(n) => n,
                Err(e) => return Ok(CallToolResult::error(format!("{e} (the current schematic); nothing changed"))),
            };
            let free = |n: &String| n.starts_with("unconnected-");
            let mut changes = crate::tools::pin_swap::optimise::Changes::new();
            let mut before = BTreeMap::new();
            for pad in pads {
                let Some((r, n)) = pad.rsplit_once('.') else { return Ok(refuse(format!("pad '{pad}' must be REF.PAD"))) };
                let key = (r.to_string(), n.to_string());
                let (Some(was), Some(now_net)) = (then.get(&key), current.get(&key)) else {
                    return Ok(refuse(format!("{pad} is not a pin of both schematics")));
                };
                if was == now_net || (free(was) && free(now_net)) {
                    continue;
                }
                changes.insert(key.clone(), Some(was.clone()).filter(|n| !free(n)));
                before.insert(key, Some(now_net.clone()).filter(|n| !free(n)));
            }
            if changes.is_empty() {
                (now.clone(), json!([]), None)
            } else {
                match crate::tools::pin_swap::schematic::plan(&now, &changes, &before) {
                    Ok(plan) => (plan.new_content, json!(plan.edits), Some((current, changes))),
                    Err(e) => return Ok(CallToolResult::error(format!("the labels of these pads cannot be put back automatically ({e}); nothing changed"))),
                }
            }
        }
    };
    if now == new {
        return Ok(CallToolResult::json(&json!({"restored": id, "only": "schematic", "files": [], "note": "the schematic already matched; nothing was written"})));
    }
    // The safety copy: the board as saved, with the current schematic.
    let board_text = konnect_sexp::writer::read_consistent(&resolved).unwrap_or_default();
    let safety = match write_checkpoint(board, &board_text, "pre-restore-schematic", "saved file") {
        Ok(s) => s,
        Err(e) => return Ok(CallToolResult::error(format!("the safety checkpoint of the current schematic could not be written ({e:#}); nothing changed"))),
    };
    if let Err(e) = konnect_sexp::writer::write_atomic_if_unchanged(&path, &now, &new) {
        discard_checkpoint(board, &safety);
        let locked = matches!(e, konnect_sexp::SexpError::KiCadEditorLocked { .. });
        return Ok(CallToolResult::error(if locked {
            "the schematic was not restored: KiCad's schematic editor has it open (its lock refuses the write). Ask the user to save and close the schematic editor (Eeschema), then call restore_checkpoint again; nothing changed".to_string()
        } else {
            format!("the schematic was not restored: {e}; nothing changed")
        }));
    }
    // Single pads: KiCad's netlist of the result must change exactly them.
    if let Some((current, changes)) = verify {
        let (cli, _) = crate::tools::schematic_sync::kicad_cli(ctx);
        let wrong = match crate::tools::schematic_sync::netlist(&cli, &path).await {
            Ok(after) => crate::tools::pin_swap::unplanned_netlist_changes(&current, &after, &changes),
            Err(e) => vec![e],
        };
        if !wrong.is_empty() {
            let back = konnect_sexp::writer::write_atomic_if_unchanged(&path, &new, &now);
            return Ok(CallToolResult::error(format!(
                "the restored labels changed more than the named pads ({}); the schematic was put back: {back:?}; the safety copy is checkpoint '{safety}'",
                wrong.into_iter().take(6).collect::<Vec<_>>().join("; ")
            )));
        }
    }
    Ok(CallToolResult::json(&json!({
        "restored": id,
        "only": "schematic",
        "pads": pads,
        "schematic_edits": edits,
        "files": [path],
        "previous_state_checkpoint": safety,
        "note": format!("only the schematic was changed; the board was not touched. The schematic as it was is kept in checkpoint '{safety}' (restore_checkpoint with only 'schematic' puts it back)"),
    })))
}

async fn restore_inner(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    // `board`: the path as given, which keys the checkpoints (as
    // checkpoint_board, rip_up_nets and apply_specctra_ses store them).
    // `file`: that path resolved once, the board file this call reads,
    // writes, guards and names (re-review R1: written through a symlink, the
    // rename replaced the link and left the real board unwritten).
    let board = get_path(args, "board")?;
    let id = args["checkpoint"].as_str().unwrap_or_default().to_string();
    let refuse = |reason: String| {
        CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: "checkpoint".into(), reason: reason.clone() },
            format!("checkpoint '{id}': {reason}"),
        )
    };
    if !valid_id(&id) {
        return Ok(refuse("not a checkpoint id (letters, digits, '-' and '_' only)".into()));
    }
    let dir = checkpoint_dir(&board);
    let Ok(restored) = std::fs::read_to_string(dir.join(format!("{id}.kicad_pcb"))) else {
        return Ok(refuse("no such checkpoint for this board".into()));
    };
    let meta: Value = std::fs::read_to_string(dir.join(format!("{id}.json")))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    // The checkpoint must be the one recorded, and a board KiCad can read.
    if meta["sha256"].as_str() != Some(sha256(&restored).as_str()) {
        return Ok(refuse("its content does not match the recorded sha256; it was changed or truncated".into()));
    }
    if !konnect_sexp::parse_sexp(&restored).map(|t| t.head() == Some("kicad_pcb")).unwrap_or(false) {
        return Ok(refuse("it does not parse as a KiCad board".into()));
    }
    let file = match board.canonicalize() {
        Ok(file) => file,
        Err(e) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::FileNotFound { path: board.display().to_string() },
                format!("Board file {} cannot be resolved: {e}", board.display()),
            ))
        }
    };
    let mut sidecars: Vec<(PathBuf, String)> = Vec::new();
    for suffix in SIDECARS {
        let Some(recorded) = meta["sidecars"][suffix].as_str() else { continue };
        let text = std::fs::read_to_string(dir.join(format!("{id}.{suffix}")))
            .with_context(|| format!("read the checkpoint's {suffix}"))?;
        if sha256(&text) != recorded {
            return Ok(refuse(format!("its {suffix} does not match the recorded sha256")));
        }
        sidecars.push((sidecar_path(&file, suffix), text));
    }
    // KiCad holds the board: write the board file and have KiCad reload it
    // (Pass 28, F2: restore without restart; review H1, M1, M2).
    {
        let restored = restored.clone();
        let requested = board.clone();
        let live = crate::tools::held_board::with_held_board_ipc_classified(ctx, &file, move |client, held| {
            restore_into_open_board(client, held, &requested, &restored)
        })
        .await?;
        match live {
            Ok(crate::tools::BoardBinding::Bound(outcome)) => {
                // A pin-swap checkpoint carries the schematic: put it back
                // with the ordinary writer, so schematic and board agree
                // again (Pass 29). KiCad's schematic lock refuses it, and
                // the result then lists it in not_restored.
                let mut schematics = Vec::new();
                if matches!(outcome.outcome, LiveOutcome::Restored) {
                    for (path, text) in sidecars.iter().filter(|(p, _)| p.extension().is_some_and(|e| e == "kicad_sch")) {
                        if let Ok(now) = konnect_sexp::writer::read_consistent(path) {
                            if &now != text && konnect_sexp::writer::write_atomic_if_unchanged(path, &now, text).is_ok() {
                                schematics.push(path.display().to_string());
                            }
                        }
                    }
                }
                return Ok(live_restore_result(&file, &id, &sidecars, &schematics, outcome));
            }
            // Review M2: KiCad runs without a PCB editor (the project manager
            // alone answers AS_UNHANDLED) or cannot name its documents: no
            // editor holds the board, so the file restore below applies, as
            // checkpoint_board reads the saved file then. Its own guards
            // (the board's and the project's KiCad locks) still decide.
            Ok(crate::tools::BoardBinding::Unserved { .. }) => {}
            Err(konnect_ipc::IpcFailure::Unreachable(_)) => {}
            Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => {}
            Err(konnect_ipc::IpcFailure::Target { error, .. }) => return Ok(crate::tools::ipc_target_error_result(&error)),
            Err(konnect_ipc::IpcFailure::Rejected(message)) => return Ok(CallToolResult::error(format!("Nothing was restored: {message}"))),
            Err(konnect_ipc::IpcFailure::Recovered(message)) => return Ok(crate::tools::ipc_recovered_result(&message)),
            Err(konnect_ipc::IpcFailure::Uncertain(message)) => return Ok(crate::tools::ipc_uncertain_result(&message)),
        }
    }
    if let Some(refusal) = crate::tools::pcb_board::refuse_if_board_open_in_kicad(ctx, &file, "checkpoint restore").await? {
        return Ok(refusal);
    }
    if let Some(refusal) = crate::tools::pcb_board::refuse_if_project_locked_by_kicad(&sidecar_path(&file, "kicad_pro"), "checkpoint restore") {
        return Ok(refusal);
    }
    let current = konnect_sexp::writer::read_consistent(&file)?;
    let safety = write_checkpoint(&board, &current, "pre-restore", "saved file")?;
    // Files already equal to the checkpoint are left alone: the journal
    // refuses a no-op transition, and there is nothing to write.
    let mut transitions = Vec::new();
    let mut restored_files = Vec::new();
    if current != restored {
        transitions.push(konnect_sexp::transaction::FileTransition::replace(&file, current, restored));
        restored_files.push(file.display().to_string());
    }
    for (path, text) in sidecars {
        match std::fs::read_to_string(&path) {
            Ok(now) if now == text => continue,
            Ok(now) => transitions.push(konnect_sexp::transaction::FileTransition::replace(&path, now, text)),
            Err(_) => transitions.push(konnect_sexp::transaction::FileTransition::create(&path, text)),
        }
        restored_files.push(path.display().to_string());
    }
    if transitions.is_empty() {
        return Ok(CallToolResult::json(&json!({
            "restored": id,
            "files": [],
            "previous_state_checkpoint": safety,
            "note": "the board and its project files already match this checkpoint",
        })));
    }
    let journal_dir = file.parent().unwrap_or(Path::new("."));
    match konnect_sexp::transaction::try_commit_file_transaction(journal_dir, transitions) {
        Ok(_) => Ok(CallToolResult::json(&json!({
            "restored": id,
            "files": restored_files,
            "previous_state_checkpoint": safety,
            "note": if meta.get("sidecars").is_some() { "board, schematic, project, rules and intent restored together (those the checkpoint holds)" } else { "an older checkpoint: only the board was saved, so only the board was restored" },
        }))),
        Err(failure) if failure.journal.is_none() => Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict { paths: restored_files },
            format!("Nothing was written: {}", failure.error),
        )),
        Err(failure) => Err(anyhow::anyhow!(
            "restore failed after its journal reached disk ({}); recovery will complete or roll it back: {:?}",
            failure.error,
            failure.journal
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review A-3: a checkpoint of a board named through a symlink holds the
    /// project files beside the real board, not beside the link.
    #[test]
    fn a_checkpoint_through_a_symlink_holds_the_real_projects_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("real")).unwrap();
        std::fs::create_dir_all(dir.path().join("link")).unwrap();
        let real = dir.path().join("real/b.kicad_pcb");
        let link = dir.path().join("link/ln.kicad_pcb");
        std::fs::write(&real, "(kicad_pcb)").unwrap();
        std::fs::write(dir.path().join("real/b.kicad_dru"), "(version 1) (rule \"real\")").unwrap();
        std::fs::write(dir.path().join("link/ln.kicad_dru"), "(version 1) (rule \"link side\")").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let id = write_checkpoint(&link, "(kicad_pcb)", "a3", "saved").unwrap();
        let stored = std::fs::read_to_string(checkpoint_dir(&link).join(format!("{id}.kicad_dru"))).unwrap();
        assert!(stored.contains("real") && !stored.contains("link side"), "{stored}");
    }

    /// Review A-5: on a KiCad <= 9 board (numeric nets) an arc's routing is
    /// under its net's name, not under "".
    #[test]
    fn a_numeric_net_arc_is_routing_of_its_named_net() {
        let board = |arc: &str| konnect_sexp::parse_sexp(&format!("(kicad_pcb (net 0 \"\") (net 3 \"SIG\") {arc})")).unwrap();
        let routed = routing(&board("(arc (start 0 0) (mid 1 1) (end 2 0) (width 0.2) (layer \"F.Cu\") (net 3))"));
        assert!(routed.contains_key("SIG") && !routed.contains_key(""), "{:?}", routed.keys().collect::<Vec<_>>());
    }

    #[test]
    fn diff_names_moved_parts_and_routing_changes() {
        let before = konnect_sexp::parse_sexp(
            "(kicad_pcb
              (footprint \"C\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"C1\"))
              (footprint \"R\" (layer \"F.Cu\") (at 20 10) (property \"Reference\" \"R1\"))
              (segment (start 0 0) (end 10 0) (width 0.2) (layer \"F.Cu\") (net \"A\")))",
        )
        .unwrap();
        let after = konnect_sexp::parse_sexp(
            "(kicad_pcb
              (footprint \"C\" (layer \"F.Cu\") (at 12 10 90) (property \"Reference\" \"C1\"))
              (footprint \"U\" (layer \"F.Cu\") (at 30 10) (property \"Reference\" \"U1\"))
              (segment (start 0 0) (end 10 0) (width 0.2) (layer \"F.Cu\") (net \"A\"))
              (segment (start 10 0) (end 10 5) (width 0.2) (layer \"F.Cu\") (net \"A\"))
              (via (at 10 5) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"A\")))",
        )
        .unwrap();
        let d = diff_trees(&before, &after);
        assert_eq!(d["parts"]["added"], json!(["U1"]));
        assert_eq!(d["parts"]["removed"], json!(["R1"]));
        assert_eq!(d["parts"]["moved"][0]["reference"], "C1");
        assert_eq!(d["parts"]["moved"][0]["distance_mm"], 2.0);
        assert_eq!(d["routing"][0]["net"], "A");
        assert_eq!(d["routing"][0]["segments"], json!([1, 2]));
        assert_eq!(d["routing"][0]["vias"], json!([0, 1]));
        assert_eq!(d["routing"][0]["length_mm"], json!([10.0, 15.0]));
    }

    #[test]
    fn stamps_sort_and_look_like_dates() {
        let s = chrono_like_stamp();
        assert_eq!(s.len(), 15, "{s}");
        assert!(s.starts_with("20"), "{s}");
    }

    #[tokio::test]
    async fn checkpoint_diff_and_restore_round_trip_on_a_closed_board() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        let original = "(kicad_pcb (footprint \"C\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"C1\")))\n";
        std::fs::write(&board, original).unwrap();
        let ctx = crate::tools::pcb_board::board_mock::ctx_talking_to(String::new());
        let args = json!({ "board": board, "label": "start" });
        let made = handle_checkpoint(&args, &ctx).await.unwrap();
        assert!(!made.is_error, "{made:?}");
        std::fs::write(&board, original.replace("(at 10 10)", "(at 15 10)")).unwrap();
        let diff = handle_diff(&json!({ "board": board }), &ctx).await.unwrap();
        let crate::mcp::protocol::ToolContent::Text { text } = &diff.content[0] else { panic!() };
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["summary"]["parts_moved"], 1, "{body}");
        let id = body["checkpoint"].as_str().unwrap().to_string();
        let restored = handle_restore(&json!({ "board": board, "checkpoint": id }), &ctx).await.unwrap();
        assert!(!restored.is_error, "{restored:?}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), original);
        // The pre-restore state was kept, so the restore can be undone.
        assert_eq!(list(&board).len(), 2);
    }

    #[test]
    fn diff_sees_width_layer_outline_and_duplicate_references() {
        let before = konnect_sexp::parse_sexp(
            "(kicad_pcb
              (gr_rect (start 0 0) (end 50 50) (layer \"Edge.Cuts\"))
              (footprint \"H\" (layer \"F.Cu\") (uuid \"a\") (at 5 5) (property \"Reference\" \"H1\"))
              (footprint \"H\" (layer \"F.Cu\") (uuid \"b\") (at 45 5) (property \"Reference\" \"H1\"))
              (segment (start 0 0) (end 10 0) (width 0.2) (layer \"F.Cu\") (net \"A\")))",
        )
        .unwrap();
        let after = konnect_sexp::parse_sexp(
            "(kicad_pcb
              (gr_rect (start 0 0) (end 60 50) (layer \"Edge.Cuts\"))
              (footprint \"H\" (layer \"F.Cu\") (uuid \"a\") (at 5 5) (property \"Reference\" \"H1\"))
              (footprint \"H\" (layer \"F.Cu\") (uuid \"b\") (at 55 5) (property \"Reference\" \"H1\"))
              (segment (start 0 0) (end 10 0) (width 0.4) (layer \"B.Cu\") (net \"A\")))",
        )
        .unwrap();
        let d = diff_trees(&before, &after);
        // The second H1 moved; with reference keys it collapsed into the first.
        assert_eq!(d["summary"]["parts_moved"], 1, "{d}");
        assert_eq!(d["parts"]["moved"][0]["distance_mm"], 10.0);
        // Same count and length, other width and layer.
        assert_eq!(d["routing"][0]["net"], "A", "{d}");
        assert_eq!(d["other_changes"], json!(["edge_cuts"]));
        assert_eq!(diff_trees(&before, &before)["summary"]["other_changes"], 0);
        assert_eq!(diff_trees(&before, &before)["routing"], json!([]));
    }

    #[tokio::test]
    async fn restore_refuses_tampered_or_escaping_checkpoints_and_restores_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        let dru = dir.path().join("b.kicad_dru");
        let intent = dir.path().join("b.intent.json");
        std::fs::write(&board, "(kicad_pcb (version 1))\n").unwrap();
        std::fs::write(&dru, "(version 1)\n").unwrap();
        std::fs::write(&intent, "{\"schema\": 1}\n").unwrap();
        let ctx = crate::tools::pcb_board::board_mock::ctx_talking_to(String::new());
        let made = handle_checkpoint(&json!({ "board": board, "label": "x" }), &ctx).await.unwrap();
        let crate::mcp::protocol::ToolContent::Text { text } = &made.content[0] else { panic!() };
        let id = serde_json::from_str::<Value>(text).unwrap()["checkpoint"].as_str().unwrap().to_string();
        std::fs::write(&dru, "(version 1)\n(rule \"later\" (constraint clearance (min 1mm)))\n").unwrap();
        std::fs::write(&board, "(kicad_pcb (version 2))\n").unwrap();
        // The intent sidecar must not be mistaken for a checkpoint.
        assert_eq!(list(&board).len(), 1);
        let diff = handle_diff(&json!({ "board": board }), &ctx).await.unwrap();
        assert!(!diff.is_error, "{diff:?}");

        for bad in ["../../etc/passwd", "a/b", ""] {
            let r = handle_restore(&json!({ "board": board, "checkpoint": bad }), &ctx).await.unwrap();
            assert!(r.is_error, "{bad}");
        }
        let stored = checkpoint_dir(&board).join(format!("{id}.kicad_pcb"));
        let original = std::fs::read_to_string(&stored).unwrap();
        std::fs::write(&stored, "(kicad_pcb (version 9))\n").unwrap();
        assert!(handle_restore(&json!({ "board": board, "checkpoint": id }), &ctx).await.unwrap().is_error, "hash mismatch");
        std::fs::write(&stored, original).unwrap();

        let r = handle_restore(&json!({ "board": board, "checkpoint": id }), &ctx).await.unwrap();
        assert!(!r.is_error, "{r:?}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), "(kicad_pcb (version 1))\n");
        assert_eq!(std::fs::read_to_string(&dru).unwrap(), "(version 1)\n", "rules restored with the board");
    }
}

#[cfg(test)]
mod live_restore_tests {
    //! Pass 28, F2: restore_checkpoint while KiCad holds the board writes the
    //! board file and has KiCad reload it (RevertDocument), against a mock
    //! KiCad whose RevertDocument reads the file, as KiCad 10.0.8's does.
    use super::*;
    use crate::{mcp::handler::McpHandler, test_support::MockIpcServer, tools::ServerConfig};
    use konnect_ipc::gen::kiapi;
    use prost::Message;
    use std::sync::{Arc, Mutex};

    const BEFORE: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal)) (segment (start 0 0) (end 1 0) (width 0.2) (layer \"F.Cu\") (net \"A\") (uuid \"s1\")))\n";
    const AFTER: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal)))\n";

    fn response(message: Option<prost_types::Any>) -> kiapi::common::ApiResponse {
        kiapi::common::ApiResponse {
            status: Some(kiapi::common::ApiResponseStatus { status: kiapi::common::ApiStatusCode::AsOk as i32, error_message: String::new() }),
            header: None,
            message,
        }
    }

    fn packed(message: impl Message, name: &str) -> Option<prost_types::Any> {
        Some(prost_types::Any { type_url: format!("type.googleapis.com/{name}"), value: message.encode_to_vec() })
    }

    /// How the mock KiCad answers RevertDocument.
    #[derive(Clone, Copy)]
    enum Revert {
        /// Reads the board file, as KiCad 10.0.8's handler does.
        ReadsTheFile,
        /// AS_BUSY, as KiCad answers while an interactive tool runs.
        Busy,
        /// Reloads, but its board then differs from the file.
        LoadsSomethingElse,
        /// Saves its own board over the file, then answers AS_BUSY: the
        /// write-back's revision check then fails (re-review R3).
        SavesThenBusy,
        /// Reads the file the way KiCad's loader does: a text angle the live
        /// board held as `-90` reads back `270` (Pass 31, board run #2).
        NormalisesAngles,
        /// Reads the file and lists its tracks in another order, as KiCad 10
        /// does after a reload renumbers the nets (`cmp_tracks` sorts by net
        /// code; Pass 33, board run N1).
        ReordersTracks,
        /// The first reload misreads the file, later ones read it (Pass 33:
        /// the recovery reload must leave the editor and the file agreeing).
        MisloadsOnce,
        /// Reads the file and gives a KIID to every segment without one, as
        /// KiCad's loader does (Pass 33 review L4).
        AssignsKiids,
    }

    fn status(code: kiapi::common::ApiStatusCode, error: &str) -> kiapi::common::ApiResponse {
        kiapi::common::ApiResponse {
            status: Some(kiapi::common::ApiResponseStatus { status: code as i32, error_message: error.into() }),
            header: None,
            message: None,
        }
    }

    fn mock(board: &Path, live: Arc<Mutex<String>>, commands: Arc<Mutex<Vec<String>>>) -> MockIpcServer {
        mock_with(board, live, commands, Revert::ReadsTheFile)
    }

    fn mock_with(board: &Path, live: Arc<Mutex<String>>, commands: Arc<Mutex<Vec<String>>>, revert: Revert) -> MockIpcServer {
        let path = board.to_path_buf();
        // KiCad locks the board it holds (Pass 28 review H1: the mock had no
        // lock, so the test passed while every live restore failed).
        std::fs::write(lock_of(board), "{\"hostname\":\"mock\",\"username\":\"kicad\"}").unwrap();
        MockIpcServer::spawn("live-restore", move |request| {
            let command = request.message.unwrap();
            let name = command.type_url.rsplit('/').next().unwrap().to_string();
            commands.lock().unwrap().push(name.clone());
            let document = kiapi::common::types::DocumentSpecifier {
                r#type: kiapi::common::types::DocumentType::DoctypePcb as i32,
                identifier: Some(kiapi::common::types::document_specifier::Identifier::BoardFilename(path.file_name().unwrap().to_str().unwrap().into())),
                project: Some(kiapi::common::types::ProjectSpecifier { name: "b".into(), path: path.parent().unwrap().display().to_string() }),
            };
            match name.as_str() {
                "kiapi.common.commands.GetOpenDocuments" => response(packed(kiapi::common::commands::GetOpenDocumentsResponse { documents: vec![document] }, "kiapi.common.commands.GetOpenDocumentsResponse")),
                "kiapi.common.commands.SaveDocumentToString" => response(packed(
                    kiapi::common::commands::SavedDocumentResponse { contents: live.lock().unwrap().clone(), document: Some(document) },
                    "kiapi.common.commands.SavedDocumentResponse",
                )),
                "kiapi.common.commands.RevertDocument" => match revert {
                    Revert::ReadsTheFile => {
                        *live.lock().unwrap() = std::fs::read_to_string(&path).unwrap();
                        response(None)
                    }
                    Revert::Busy => status(kiapi::common::ApiStatusCode::AsBusy, "KiCad is busy and cannot respond to API requests right now"),
                    Revert::SavesThenBusy => {
                        std::fs::write(&path, KICAD_SAVE).unwrap();
                        status(kiapi::common::ApiStatusCode::AsBusy, "KiCad is busy and cannot respond to API requests right now")
                    }
                    Revert::NormalisesAngles => {
                        *live.lock().unwrap() = std::fs::read_to_string(&path).unwrap().replace(" -90)", " 270)");
                        response(None)
                    }
                    Revert::LoadsSomethingElse => {
                        *live.lock().unwrap() = "(kicad_pcb (version 20260206) (generator \"pcbnew\"))\n".into();
                        response(None)
                    }
                    Revert::ReordersTracks => {
                        *live.lock().unwrap() = reorder_segments(&std::fs::read_to_string(&path).unwrap());
                        response(None)
                    }
                    Revert::AssignsKiids => {
                        let text = std::fs::read_to_string(&path).unwrap();
                        *live.lock().unwrap() = text.replace("(net \"A\"))", "(net \"A\") (uuid \"loader-given\"))");
                        response(None)
                    }
                    Revert::MisloadsOnce => {
                        let first = !commands.lock().unwrap().iter().filter(|c| c.ends_with("RevertDocument")).nth(1).is_some();
                        *live.lock().unwrap() = if first { "(kicad_pcb (version 20260206) (generator \"pcbnew\"))\n".into() } else { std::fs::read_to_string(&path).unwrap() };
                        response(None)
                    }
                },
                other => panic!("unexpected IPC command: {other}"),
            }
        })
    }

    /// The board text with its top-level `segment` forms in reverse order.
    fn reorder_segments(text: &str) -> String {
        let starts = konnect_sexp::writer::find_block_starts(text, "segment");
        let blocks: Vec<(usize, usize)> = starts.iter().filter_map(|s| konnect_sexp::writer::find_balanced_block(text, *s)).collect();
        let mut out = String::new();
        let mut copied = 0;
        for (a, b) in &blocks {
            out.push_str(&text[copied..*a]);
            copied = *b;
        }
        let rest = &text[copied..];
        let close = rest.rfind(')').unwrap();
        out.push_str(&rest[..close]);
        for (a, b) in blocks.iter().rev() {
            out.push(' ');
            out.push_str(&text[*a..*b]);
        }
        out.push_str(&rest[close..]);
        out
    }

    const KICAD_SAVE: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (gr_text \"saved by KiCad\"))\n";

    fn lock_of(board: &Path) -> PathBuf {
        board.with_file_name(format!("~{}.lck", board.file_name().unwrap().to_string_lossy()))
    }

    async fn handler_at(address: &str) -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: address.into(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .unwrap()
    }

    /// restore_checkpoint through the MCP handler (dispatch and schema).
    async fn restore(handler: &McpHandler, board: &Path, id: &str) -> Value {
        handler
            .handle_message(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "restore_checkpoint", "arguments": {"board": board.display().to_string(), "checkpoint": id}}}))
            .await
            .unwrap()
            .result
            .unwrap()
    }

    fn text(result: &Value) -> String {
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn a_checkpoint_is_restored_into_the_open_board_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, BEFORE).unwrap();
        let id = write_checkpoint(&board, BEFORE, "before-rip-up", "live").unwrap();
        // The round happened in KiCad and was saved: the file and KiCad hold
        // AFTER; KiCad holds the board, so its lock is there.
        std::fs::write(&board, AFTER).unwrap();
        let live = Arc::new(Mutex::new(AFTER.to_string()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let server = mock(&board, live.clone(), commands.clone());
        let lock = std::fs::read(lock_of(&board)).unwrap();
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &board, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        let body: Value = serde_json::from_str(&text(&result)).unwrap();
        assert!(body["method"].as_str().unwrap().contains("RevertDocument"), "{body}");
        assert_eq!(*live.lock().unwrap(), BEFORE, "KiCad holds the checkpoint");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BEFORE, "and so does the file");
        // H1: written past KiCad's lock, which is left exactly as it was.
        assert_eq!(std::fs::read(lock_of(&board)).unwrap(), lock, "the lock is untouched");
        assert!(body["editor_lock"].as_str().unwrap().contains("left in place"), "{body}");
        // The state it replaced is a checkpoint of KiCad's live board; the
        // saved file held the same state, so no second checkpoint.
        let safety = body["previous_state_checkpoint"].as_str().unwrap();
        assert_eq!(std::fs::read_to_string(checkpoint_dir(&board).join(format!("{safety}.kicad_pcb"))).unwrap(), AFTER);
        assert_eq!(body["saved_file_checkpoint"], Value::Null);
        assert!(commands.lock().unwrap().iter().any(|c| c.ends_with("RevertDocument")));
        // Low 9: checkpoints ignore themselves in git.
        assert!(std::fs::read_to_string(dir.path().join(".konnect/checkpoints/.gitignore")).unwrap().lines().any(|l| l == "*"));
    }

    /// Pass 31 (board run #2): a footprint at 270° whose live text reads
    /// `-90` reloads as `270`. The reload is the checkpoint, so the restore
    /// succeeds; a board that really differs still fails.
    #[tokio::test]
    async fn a_reload_that_only_normalises_angles_is_the_checkpoint() {
        const ROTATED: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal)) (footprint \"R\" (layer \"F.Cu\") (uuid \"f1\") (at 10 10 -90) (property \"Reference\" \"U1\" (at 0 -5.85 -90) (layer \"F.SilkS\") (uuid \"t1\"))) (segment (start 0 0) (end 1 0) (width 0.2) (layer \"F.Cu\") (net \"A\") (uuid \"s1\")))\n";
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, ROTATED).unwrap();
        let id = write_checkpoint(&board, ROTATED, "before-rip-up", "live").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        let live = Arc::new(Mutex::new(AFTER.to_string()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let server = mock_with(&board, live.clone(), commands.clone(), Revert::NormalisesAngles);
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &board, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        let body: Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(body["restored"], id, "{body}");
        assert!(live.lock().unwrap().contains("(at 0 -5.85 270)"), "KiCad's reload normalised the angle");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), ROTATED, "the file holds the checkpoint");
    }

    /// Pass 33 (board run N1): KiCad 10 lists tracks by net code, and a
    /// reload renumbers the nets, so the reloaded checkpoint lists the same
    /// tracks in another order. That is the checkpoint: restored, and the
    /// file holds it (12 of 15 live restores in the board run failed here).
    #[tokio::test]
    async fn a_reload_that_lists_tracks_in_another_order_is_the_checkpoint() {
        const TWO: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal)) (segment (start 0 0) (end 1 0) (width 0.2) (layer \"F.Cu\") (net \"A\") (uuid \"s1\")) (segment (start 5 0) (end 6 0) (width 0.2) (layer \"F.Cu\") (net \"B\") (uuid \"s2\")))\n";
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, TWO).unwrap();
        let id = write_checkpoint(&board, TWO, "before-autoroute", "live").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        let live = Arc::new(Mutex::new(AFTER.to_string()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let server = mock_with(&board, live.clone(), commands.clone(), Revert::ReordersTracks);
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &board, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        let body: Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(body["restored"], id, "{body}");
        let reloaded = live.lock().unwrap().clone();
        assert!(reloaded.find("\"s2\"").unwrap() < reloaded.find("\"s1\"").unwrap(), "the reload lists s2 first");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), TWO, "the file holds the checkpoint");
    }

    /// Pass 33: after a reload that really differs, KiCad's board and the
    /// board file are never left disagreeing: both go back to KiCad's board
    /// before the restore (the saved bytes stay in pre-restore-saved).
    #[tokio::test]
    async fn a_mismatched_reload_leaves_the_editor_and_the_file_on_the_same_board() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, BEFORE).unwrap();
        let id = write_checkpoint(&board, BEFORE, "before-rip-up", "live").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        let live = Arc::new(Mutex::new(AFTER.to_string()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let server = mock_with(&board, live.clone(), commands.clone(), Revert::MisloadsOnce);
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &board, &id).await;
        assert_eq!(result["isError"], true, "{result}");
        let body: Value = serde_json::from_str(&text(&result)).unwrap();
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("KiCad's loader reads it differently"), "{message}");
        let on_disk = std::fs::read_to_string(&board).unwrap();
        assert_eq!(*live.lock().unwrap(), on_disk, "KiCad's board and the file agree: {message}");
        assert_eq!(on_disk, AFTER, "both hold KiCad's board from before the restore");
        // Review L4: decision-ready: the item, one state field, no retry, the way out.
        assert!(body["difference"].as_str().unwrap().contains("segment (net A, start 0 0, F.Cu, KIID s1) is only in the checkpoint"), "{body}");
        assert!(body["board_state"]["now"].as_str().unwrap().contains("both hold KiCad's board from before the restore"), "{body}");
        assert_eq!(body["board_state"]["verified"], true);
        assert_eq!(body["retry"], false);
        assert_eq!(body["needs_action"][0]["action"], "restore_with_kicad_closed");
        assert!(message.contains("ask the user to quit KiCad") && message.contains("project manager") && !message.contains("close the board in KiCad") && !message.contains("call restore_checkpoint again once"), "{message}");
    }

    /// Review L4: an item without a KIID in the checkpoint, which KiCad's
    /// loader gives one, is the same item: restored.
    #[tokio::test]
    async fn an_item_kicads_loader_gives_a_kiid_is_the_checkpoints_item() {
        const KEYLESS: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal)) (segment (start 0 0) (end 1 0) (width 0.2) (layer \"F.Cu\") (net \"A\")))\n";
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, KEYLESS).unwrap();
        let id = write_checkpoint(&board, KEYLESS, "keyless", "live").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        let live = Arc::new(Mutex::new(AFTER.to_string()));
        let server = mock_with(&board, live.clone(), Arc::new(Mutex::new(Vec::new())), Revert::AssignsKiids);
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &board, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        assert!(live.lock().unwrap().contains("loader-given"));
        // Content still decides: a moved keyless item is a difference, named.
        let moved = same_board_difference_named(&live.lock().unwrap().replace("(end 1 0)", "(end 2 0)"), KEYLESS, ("KiCad's reload", "the checkpoint")).unwrap();
        assert!(moved.contains("segment (net A, start 0 0, F.Cu, KIID loader-given) is only in KiCad's reload"), "{moved}");
    }

    /// Review H2: the same board with its items in another order is the
    /// same board; a moved or missing item is not.
    #[test]
    fn item_order_does_not_matter_but_items_do() {
        let a = "(kicad_pcb (version 1) (layers (0 \"F.Cu\" signal)) (segment (start 0 0) (end 1 0) (uuid \"s1\")) (segment (start 2 0) (end 3 0) (uuid \"s2\")) (footprint \"R\" (at 1 2 -90) (uuid \"f1\")))";
        let b = "(kicad_pcb (version 1) (layers (0 \"F.Cu\" signal)) (footprint \"R\" (at 1 2 270) (uuid \"f1\")) (segment (start 2 0) (end 3 0) (uuid \"s2\")) (segment (start 0 0) (end 1 0) (uuid \"s1\")))";
        assert_eq!(same_board_difference(a, b), None);
        assert!(board_text_difference(a, b).is_some(), "the ordered comparison sees the order");
        assert!(same_board_difference(a, &b.replace("(start 2 0)", "(start 2.1 0)")).is_some());
        assert!(same_board_difference(a, &b.replace(" (segment (start 0 0) (end 1 0) (uuid \"s1\"))", "")).unwrap().contains("s1"));
        assert!(same_board_difference(a, &b.replace("(layers (0 \"F.Cu\" signal))", "(layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))")).is_some());
    }

    #[test]
    fn angles_compare_modulo_a_turn_and_nothing_else_does() {
        let a = "(kicad_pcb (footprint \"R\" (at 1 2 -90) (fp_text user \"x\" (at 0 0 -180)) (pad \"1\" smd rect (at 0 0 90) (angle -45))))";
        let b = "(kicad_pcb (footprint \"R\" (at 1 2 270) (fp_text user \"x\" (at 0 0 180)) (pad \"1\" smd rect (at 0 0 450) (angle 315))))";
        assert_eq!(board_text_difference(a, b), None);
        // A coordinate is not an angle, and the third value of a two-value `at` is absent.
        assert!(board_text_difference("(kicad_pcb (at -90 0))", "(kicad_pcb (at 270 0))").is_some());
        assert!(board_text_difference("(kicad_pcb (at 0 0 90))", "(kicad_pcb (at 0 0 91))").unwrap().contains("at"));
        assert!(board_text_difference("(kicad_pcb (net \"A\"))", "(kicad_pcb (net \"B\"))").unwrap().contains("net"));
        assert!(board_text_difference("(kicad_pcb (a) (b))", "(kicad_pcb (a))").is_some());
    }

    #[tokio::test]
    async fn the_lock_still_refuses_when_no_kicad_proves_it_holds_the_board() {
        // H1: the exception needs the IPC proof. KiCad unreachable with the
        // board's lock present (another machine, a crash): refused, untouched.
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, BEFORE).unwrap();
        let id = write_checkpoint(&board, BEFORE, "x", "saved file").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        std::fs::write(lock_of(&board), "").unwrap();
        let handler = handler_at("ipc:///nonexistent/konnect-test.sock").await;
        let result = restore(&handler, &board, &id).await;
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), AFTER);
        assert!(lock_of(&board).exists());
    }

    #[tokio::test]
    async fn a_reload_kicad_refuses_puts_the_previous_board_file_back() {
        // M1: KiCad busy (an interactive route) answers RevertDocument with
        // AS_BUSY after the file was written. The saved board must not stay
        // silently replaced: the previous bytes go back, both states are
        // checkpoints, and the response says what disk and editor hold.
        for revert in [Revert::Busy, Revert::LoadsSomethingElse] {
            let dir = tempfile::tempdir().unwrap();
            let board = dir.path().join("b.kicad_pcb");
            std::fs::write(&board, BEFORE).unwrap();
            let id = write_checkpoint(&board, BEFORE, "before-rip-up", "live").unwrap();
            // Saved file: SAVED; KiCad: AFTER, unsaved.
            const SAVED: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal)) (gr_line (start 0 0) (end 1 1) (layer \"F.Cu\")))\n";
            std::fs::write(&board, SAVED).unwrap();
            let live = Arc::new(Mutex::new(AFTER.to_string()));
            let server = mock_with(&board, live.clone(), Arc::new(Mutex::new(Vec::new())), revert);
            let handler = handler_at(server.address()).await;
            let result = restore(&handler, &board, &id).await;
            assert_eq!(result["isError"], true, "{result}");
            let message = text(&result);
            assert!(lock_of(&board).exists());
            match revert {
                // KiCad did not reload: the saved board is put back.
                Revert::Busy => {
                    assert_eq!(std::fs::read_to_string(&board).unwrap(), SAVED, "the saved board is put back");
                    assert!(message.contains("was not restored") && message.contains("The board file was put back to what it held before"), "{message}");
                }
                // Pass 33: KiCad reloaded: the editor and the file end on the
                // same board, KiCad's from before the restore.
                _ => {
                    assert_eq!(std::fs::read_to_string(&board).unwrap(), AFTER, "the file holds KiCad's earlier board");
                    assert!(message.contains("was not restored") && message.contains("both hold KiCad's board from before the restore"), "{message}");
                    continue;
                }
            }
            let ids: Vec<String> = list(&board).into_iter().map(|(i, _)| i).collect();
            let live_cp = ids.iter().find(|i| i.ends_with("pre-restore")).unwrap();
            let saved_cp = ids.iter().find(|i| i.ends_with("pre-restore-saved")).unwrap();
            assert!(message.contains(live_cp.as_str()) && message.contains(saved_cp.as_str()), "both checkpoints named: {message}");
            assert_eq!(std::fs::read_to_string(checkpoint_dir(&board).join(format!("{saved_cp}.kicad_pcb"))).unwrap(), SAVED);
            match revert {
                Revert::Busy => {
                    assert_eq!(*live.lock().unwrap(), AFTER, "KiCad's board is unchanged");
                    assert!(message.contains("AS_BUSY") || message.contains("busy"), "{message}");
                    assert!(message.contains("unsaved work in it is still there") && message.contains("call restore_checkpoint again"), "{message}");
                }
                _ => assert!(message.contains("does not match the checkpoint") && message.to_lowercase().contains("check the board before saving"), "{message}"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_board_named_through_a_symlink_is_restored_into_the_real_file() {
        // Re-review R1: the binding proves the *resolved* path; the write went
        // to the path as given, so the rename replaced the link with a regular
        // file, the real board stayed unwritten, and KiCad reloaded its old
        // saved state. Now the resolved file is read, written and reloaded.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("real")).unwrap();
        std::fs::create_dir_all(dir.path().join("link")).unwrap();
        let real = dir.path().join("real/b.kicad_pcb");
        let link = dir.path().join("link/ln.kicad_pcb");
        std::fs::write(&real, BEFORE).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let id = write_checkpoint(&link, BEFORE, "before-rip-up", "live").unwrap();
        std::fs::write(&real, AFTER).unwrap();
        let live = Arc::new(Mutex::new(AFTER.to_string()));
        let server = mock(&real, live.clone(), Arc::new(Mutex::new(Vec::new())));
        let lock = std::fs::read(lock_of(&real)).unwrap();
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &link, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is still a link");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), BEFORE, "the real board was written");
        assert_eq!(*live.lock().unwrap(), BEFORE, "KiCad reloaded the checkpoint");
        assert_eq!(std::fs::read(lock_of(&real)).unwrap(), lock);
        let body: Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(body["files"], json!([real.canonicalize().unwrap().display().to_string()]), "the file named is the one written");
        // The state it replaced is kept where the link's checkpoints are.
        let safety = body["previous_state_checkpoint"].as_str().unwrap();
        assert!(checkpoint_dir(&link).join(format!("{safety}.kicad_pcb")).is_file());

        // The file path (no KiCad) through the same link: also the real file.
        drop(server);
        std::fs::remove_file(lock_of(&real)).unwrap();
        std::fs::write(&real, AFTER).unwrap();
        let offline = handler_at("ipc:///nonexistent/konnect-test.sock").await;
        let result = restore(&offline, &link, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), BEFORE);
    }

    #[tokio::test]
    async fn a_failed_write_back_reports_what_the_file_really_holds() {
        // Re-review R3: KiCad saved over the file between the restore's write
        // and the write-back, so the revision-checked write-back refuses. The
        // message must not claim the file holds the checkpoint.
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, BEFORE).unwrap();
        let id = write_checkpoint(&board, BEFORE, "before-rip-up", "live").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        let live = Arc::new(Mutex::new(AFTER.to_string()));
        let server = mock_with(&board, live, Arc::new(Mutex::new(Vec::new())), Revert::SavesThenBusy);
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &board, &id).await;
        assert_eq!(result["isError"], true, "{result}");
        let message = text(&result);
        assert!(!message.contains("now holds the checkpoint"), "{message}");
        let short = &sha256(KICAD_SAVE)[..12];
        assert!(message.contains("holds neither its previous bytes nor the checkpoint") && message.contains(short), "{message}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), KICAD_SAVE, "KiCad's save is left as it is");
        assert!(message.contains("mutation_outcome_uncertain") || result.to_string().contains("mutation_outcome_uncertain"), "{result}");
    }

    #[tokio::test]
    async fn kicad_without_a_pcb_editor_falls_back_to_the_file_restore() {
        // M2: the project manager alone answers GetOpenDocuments with
        // AS_UNHANDLED. No editor holds the board: restore from the file, as
        // checkpoint_board reads the saved file then (was an error in Pass 28).
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, BEFORE).unwrap();
        let id = write_checkpoint(&board, BEFORE, "x", "saved file").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        let server = MockIpcServer::spawn("no-pcb-editor", |_| {
            status(kiapi::common::ApiStatusCode::AsUnhandled, "no handler available for request of type kiapi.common.commands.GetOpenDocuments")
        });
        let handler = handler_at(server.address()).await;
        let made = handler
            .handle_message(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "checkpoint_board", "arguments": {"board": board.display().to_string(), "label": "now"}}}))
            .await
            .unwrap()
            .result
            .unwrap();
        assert_ne!(made["isError"], true, "checkpoint_board reads the saved file: {made}");
        let result = restore(&handler, &board, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BEFORE);
    }

    /// Final check N3: the way out the mismatch names is the real gate. With
    /// only the board closed, KiCad's project manager still answers (no PCB
    /// editor) and holds the project lock, and the file restore is refused;
    /// with KiCad quit (no IPC, no lock) it restores.
    #[tokio::test]
    async fn the_offline_restore_needs_kicad_quit_not_only_the_board_closed() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, BEFORE).unwrap();
        std::fs::write(dir.path().join("b.kicad_pro"), "{}").unwrap();
        let id = write_checkpoint(&board, BEFORE, "x", "saved file").unwrap();
        std::fs::write(&board, AFTER).unwrap();
        let lock = dir.path().join("~b.kicad_pro.lck");
        std::fs::write(&lock, "{}").unwrap();
        let server = MockIpcServer::spawn("project-manager-n3", |_| {
            status(kiapi::common::ApiStatusCode::AsUnhandled, "no handler available for request of type kiapi.common.commands.GetOpenDocuments")
        });
        let handler = handler_at(server.address()).await;
        let result = restore(&handler, &board, &id).await;
        assert_eq!(result["isError"], true, "{result}");
        assert!(text(&result).contains("kicad_project_lock_present"), "{result}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), AFTER);
        // KiCad quit: no endpoint, no lock.
        drop(server);
        std::fs::remove_file(&lock).unwrap();
        let handler = handler_at("ipc:///nonexistent/konnect-n3.sock").await;
        let result = restore(&handler, &board, &id).await;
        assert_ne!(result["isError"], true, "{result}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BEFORE);
    }

    #[test]
    fn restore_checkpoint_is_not_a_closed_board_tool() {
        // L1: `konnect install` builds the Claude Code hooks from this; the
        // pre-pcb-closed hook would have the user close the board it reloads.
        let tool = tools().into_iter().find(|t| t.name == "restore_checkpoint").unwrap();
        assert_eq!(tool.board_access, BoardAccess::LivePreferredWithFallback);
    }
}
