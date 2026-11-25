//! Pin-assignment (pin-swap) optimiser, Tier 3 Pass 29.
//!
//! `suggest_pin_swaps` (read-only) ranks reassignments of the nets on the
//! intent's swap groups by the pre-check's own metrics, recomputed by the
//! same code before and after each candidate (`optimise`). `apply_pin_swaps`
//! changes the schematic labels and the board's pad nets in one step, with a
//! checkpoint, read-back, the route log and the pre-check in the same
//! response. Design and sources: `reviews/pass29-design.md`.

pub(crate) mod board;
pub(crate) mod groups;
pub(crate) mod optimise;
pub(crate) mod schematic;
pub(crate) mod st_pin_data;
#[cfg(test)]
mod tests;

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::design_intent::DesignIntent;
use crate::tools::routability::{BoardModel, NetRules};
use crate::tools::{get_path, ToolContext, ToolDef};
use groups::Domain;
use optimise::{Candidate, Changes, Metrics};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// `(reference, pad number)`.
pub(crate) type PadKey = (String, String);

/// Verified candidates per call (each is one pre-check analysis).
const DEFAULT_VERIFIED: usize = 6;
/// Inside `check_routability`, where it must stay quick.
pub(crate) const PRECHECK_VERIFIED: usize = 3;

/// A pad is free when it has no net or KiCad's no-connect net.
pub(crate) fn is_free(net: Option<&String>) -> bool {
    net.is_none_or(|n| n.is_empty() || n.starts_with("unconnected-"))
}

fn pad_name(k: &PadKey) -> String {
    format!("{}.{}", k.0, k.1)
}

fn parse_pad(s: &str) -> Option<PadKey> {
    let (r, p) = s.rsplit_once('.')?;
    (!r.is_empty() && !p.is_empty()).then(|| (r.to_string(), p.to_string()))
}

fn refuse(field: &str, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: field.into(), reason: reason.clone() }, format!("{field}: {reason}"))
}

fn failed(reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: reason.clone() }, reason)
}

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "suggest_pin_swaps",
            "Pin-assignment optimiser, read-only: which nets to move between interchangeable pins \
             (the design intent's swap_groups: GPIO, connector pins the user marked free, \
             peripheral remaps from ST's open pin data, ESD channels) so the board routes better. \
             Candidates come from a cheap proxy (airwire length + crossings + airwires blocked by \
             copper; Hungarian assignment then pairwise swaps); the ranking comes from \
             check_routability's own metrics recomputed by the same code on the board with each \
             candidate applied (spanning-tree airwires): blocked_everywhere, crossings, vias \
             estimate, escape, airwire length, before -> after. decision first; best.apply_args \
             goes verbatim to apply_pin_swaps. Each candidate lists its moves, the nets it frees, \
             the copper it must rip up and firmware notes (old pin -> new pin, AF number, \
             instance). Plane, power, diff-pair, clock, USB, debug, boot, reset and crystal nets \
             never move. Swaps tried and undone from this board state (route log) are not \
             proposed again. When nothing helps it says so.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "schematic": { "type": "string", "description": "Root .kicad_sch for pin names (default: beside the board)" },
                    "groups": { "type": "array", "items": { "type": "string" }, "description": "Only these swap_groups ids (default: all)" },
                    "allow_rip_up": { "type": "boolean", "default": true, "description": "Consider pads with copper attached (the swap then rips that copper up; apply_args say so). false: only pads without copper" },
                    "max_verified": { "type": "integer", "minimum": 1, "maximum": 12, "default": 6, "description": "Candidates re-checked with the pre-check's analysis (about 0.2-1 s each)" },
                    "verbosity": { "type": "string", "enum": ["summary", "full"], "default": "summary", "description": "full: every refused pad and every verified candidate" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_suggest(args, ctx).await }
        ),
        tool!(
            "apply_pin_swaps",
            "Apply a pin swap to the schematic and the board in one step (dry run by default). \
             Pass suggest_pin_swaps' best.apply_args verbatim. assignments: [{pad: 'U1.30', net: \
             '/NRF_RX' or null (free), group}]; each change is checked against the intent's \
             swap_groups again. Schematic: labels are renamed, or moved to the free pin with a \
             2.54 mm stub (the vacated pin gets a no-connect); only a label on the pin or at the \
             end of an unbranched wire is handled, anything else is refused before writing. \
             Board: one KiCad commit 'Swap pins' when KiCad holds the board (one Ctrl-Z), else a \
             revision-checked file write. Copper attached to a swapped pad is refused unless \
             attached_copper is 'rip_up' (locked copper always refuses). A checkpoint is taken \
             first (restore_checkpoint goes back); the schematic is checked by KiCad's netlist \
             export and the board by read-back; if either side fails, both are restored. The \
             swap is logged in the route log, and the response ends with check_routability's \
             verdict on the result.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "schematic": { "type": "string", "description": "Root .kicad_sch (default: beside the board)" },
                    "assignments": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "pad": { "type": "string", "description": "REF.PAD, e.g. U1.30" },
                                "net": { "type": ["string", "null"], "description": "The net the pad takes; null: the pad becomes free (no-connect)" },
                                "group": { "type": "string", "description": "The swap_groups id that allows the change" }
                            },
                            "required": ["pad", "net", "group"]
                        }
                    },
                    "attached_copper": { "type": "string", "enum": ["refuse", "rip_up"], "default": "refuse", "description": "Copper connected to a swapped pad (walked through tracks and vias, stopped at other pads): refuse, or delete it (never locked copper)" },
                    "expected_plan_revision": { "type": "string", "description": "suggest_pin_swaps' plan_revision: refused if the board changed since" },
                    "dry_run": { "type": "boolean", "default": true },
                    "verbosity": { "type": "string", "enum": ["summary", "full"], "default": "summary" }
                },
                "required": ["board", "assignments"]
            }),
            |args, ctx| async move { handle_apply(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LivePreferredWithFallback),
    ]
}

// ─── Shared reading ─────────────────────────────────────────────────────────

/// The board text: KiCad's live board when it holds it, else the saved file.
async fn board_text(ctx: &ToolContext, board: &Path) -> anyhow::Result<Result<(String, &'static str), CallToolResult>> {
    let live = crate::tools::with_board_ipc_classified(ctx, board, |client, document| client.save_document_to_string_in(document)).await?;
    let saved = || -> anyhow::Result<Result<(String, &'static str), CallToolResult>> {
        match konnect_sexp::writer::read_consistent(board) {
            Ok(c) => Ok(Ok((c, "saved_file"))),
            Err(_) if !board.exists() => Ok(Err(CallToolResult::error_kind(ToolErrorKind::FileNotFound { path: board.display().to_string() }, format!("Board file not found: {}", board.display())))),
            Err(e) => Err(e.into()),
        }
    };
    Ok(match live {
        Ok(content) => Ok((content, "ipc")),
        Err(konnect_ipc::IpcFailure::Unreachable(_)) => return saved(),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => return saved(),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) => Err(crate::tools::ipc_target_error_result(&error)),
        Err(konnect_ipc::IpcFailure::Rejected(m)) => Err(CallToolResult::error(m)),
        Err(konnect_ipc::IpcFailure::Recovered(m)) => Err(crate::tools::ipc_recovered_result(&m)),
        Err(konnect_ipc::IpcFailure::Uncertain(m)) => Err(crate::tools::ipc_uncertain_result(&m)),
    })
}

fn schematic_path(args: &Value, board: &Path) -> PathBuf {
    args["schematic"].as_str().map(PathBuf::from).unwrap_or_else(|| board.with_extension("kicad_sch"))
}

/// Pin names per pad: the schematic's symbol pins, else the board's
/// `unconnected-(REF-NAME-PadN)` nets, else ST's pin data.
pub(crate) fn pin_names(model: &BoardModel, schematic: Option<&str>, domains: &[Domain]) -> BTreeMap<PadKey, String> {
    let mut out = BTreeMap::new();
    for d in domains {
        if let Some(st) = &d.st {
            for p in &st.pins {
                out.insert((d.group.part.clone(), p.position.clone()), p.port_pin.clone());
            }
        }
    }
    for p in &model.pads {
        if let Some(inner) = p.net.as_deref().and_then(|n| n.strip_prefix("unconnected-(")).and_then(|n| n.strip_suffix(')')) {
            let prefix = format!("{}-", p.reference);
            let suffix = format!("-Pad{}", p.number);
            if let Some(name) = inner.strip_prefix(&prefix).and_then(|n| n.strip_suffix(&suffix)) {
                out.insert((p.reference.clone(), p.number.clone()), name.to_string());
            }
        }
    }
    if let Some(tree) = schematic.and_then(|t| konnect_sexp::parse_sexp(t).ok()) {
        for (k, site) in schematic::pin_sites(&tree) {
            if !site.name.is_empty() && site.name != "~" {
                out.insert(k, site.name);
            }
        }
    }
    out
}

// ─── The engine ─────────────────────────────────────────────────────────────

/// Track and via indices a candidate rips up.
pub(crate) type Rips = (BTreeSet<usize>, BTreeSet<usize>);

pub(crate) struct Verified {
    pub candidate: Candidate,
    pub metrics: Metrics,
    pub rips: Rips,
}

/// How `suggest` searches.
pub(crate) struct SuggestOptions<'a> {
    pub tried: &'a BTreeSet<String>,
    pub allow_rip_up: bool,
    /// Candidates re-checked with the pre-check's analysis.
    pub budget: usize,
    /// Only these group ids.
    pub only: Option<&'a [String]>,
    /// The net a freed pad gets in the model (KiCad's `unconnected-(…)`).
    pub placeholder: &'a dyn Fn(&PadKey) -> String,
}

pub(crate) struct Suggestion {
    pub baseline: Metrics,
    pub ranked: Vec<Verified>,
    pub domains: Vec<Domain>,
    pub considered: usize,
    pub verified: usize,
}

/// Generate, verify and rank. `model` is changed only for the duration of
/// each verification.
pub(crate) fn suggest(model: &mut BoardModel, rules: &NetRules, intent: &DesignIntent, project_dir: &Path, o: &SuggestOptions) -> Result<Suggestion, String> {
    let mut domains = groups::resolve(intent, model, project_dir);
    if let Some(ids) = o.only {
        domains.retain(|d| ids.contains(&d.group.id));
    }
    let pads: BTreeSet<PadKey> = domains.iter().flat_map(|d| d.current.keys().map(|p| d.key(p)).collect::<Vec<_>>()).collect();
    let placeholder = o.placeholder;
    let shortlist: Vec<(Candidate, Rips)> = {
        let proxy = optimise::Proxy::new(model, &pads, o.allow_rip_up);
        let all = optimise::candidates(model, &domains, &proxy, o.tried);
        all.into_iter().filter_map(|c| proxy.rips(&c.changes).map(|r| (c, r))).take(o.budget).collect()
    };
    let (cands, rips): (Vec<Candidate>, Vec<Rips>) = shortlist.into_iter().unzip();
    let baseline = optimise::metrics_of(model, rules)?;
    let considered = cands.len();
    let mut ranked = Vec::new();
    for (candidate, rips) in cands.into_iter().zip(rips) {
        let metrics = optimise::verify(model, rules, &candidate.changes, &rips, placeholder)?;
        if metrics.better_than(&baseline) {
            ranked.push(Verified { candidate, metrics, rips });
        }
    }
    ranked.sort_by(|a, b| {
        let key = |v: &Verified| (v.metrics.key(&baseline), v.rips.0.len() + v.rips.1.len(), v.candidate.changes.len());
        key(a).cmp(&key(b))
    });
    Ok(Suggestion { baseline, verified: considered, ranked, domains, considered })
}

/// Firmware notes for a set of changes: for each moved net, its old and new
/// pin (name, the signal and AF number on a peripheral group, an instance
/// change), or "no firmware change" for connector and ESD groups.
fn firmware_notes(changes: &Changes, group_of: &BTreeMap<PadKey, String>, domains: &[Domain], board_before: &BTreeMap<PadKey, Option<String>>, names: &BTreeMap<PadKey, String>) -> Vec<String> {
    let mut notes = Vec::new();
    let mut by_net: BTreeMap<String, (Option<PadKey>, Option<PadKey>, String)> = BTreeMap::new();
    for (k, new) in changes {
        let g = group_of.get(k).cloned().unwrap_or_default();
        if let Some(old) = board_before.get(k).cloned().flatten() {
            by_net.entry(old).or_insert((None, None, g.clone())).0 = Some(k.clone());
        }
        if let Some(n) = new {
            by_net.entry(n.clone()).or_insert((None, None, g.clone())).1 = Some(k.clone());
        }
    }
    let named = |k: &PadKey| -> String {
        match names.get(k) {
            Some(n) => format!("{} pin {} ({n})", k.0, k.1),
            None => format!("{} pin {}", k.0, k.1),
        }
    };
    // Connector and ESD moves need no firmware change: one line per part.
    let mut no_firmware: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (net, (from, to, gid)) in by_net {
        let (Some(from), Some(to)) = (from, to) else { continue };
        let Some(d) = domains.iter().find(|d| d.group.id == gid) else { continue };
        match d.group.kind.as_str() {
            "connector" | "esd_channels" => no_firmware.entry((d.group.kind.clone(), from.0.clone())).or_default().push(format!("{net} {}->{}", from.1, to.1)),
            "peripheral" => {
                let signal = d.signals.get(&net).cloned().unwrap_or_default();
                let function = signal.split_once('_').map(|(_, f)| f.to_string()).unwrap_or_default();
                let at = |k: &PadKey| -> (String, Option<u8>) {
                    let pin = d.st.as_ref().and_then(|st| st.by_position(&k.1));
                    let instance = pin.and_then(|p| p.signals.iter().find(|s| s.ends_with(&format!("_{function}")) && (d.group.instances.is_empty() || d.group.instances.iter().any(|i| s.starts_with(&format!("{i}_"))) || **s == signal)).cloned()).unwrap_or_else(|| signal.clone());
                    let af = pin.and_then(|p| p.af.get(&instance).copied());
                    (instance, af)
                };
                let (s0, a0) = at(&from);
                let (s1, a1) = at(&to);
                let af = |a: Option<u8>| a.map(|n| format!(" AF{n}")).unwrap_or_default();
                let mut text = format!("{net}: {} as {s0}{} -> {} as {s1}{}", named(&from), af(a0), named(&to), af(a1));
                let inst = |s: &str| s.split_once('_').map(|(i, _)| i.to_string()).unwrap_or_default();
                if inst(&s0) != inst(&s1) {
                    text.push_str(&format!("; peripheral instance {} -> {} (change the driver's instance, clocks and DMA/IRQ)", inst(&s0), inst(&s1)));
                }
                notes.push(text);
            }
            _ => notes.push(format!("{net}: {} -> {} (firmware: use the new pin)", named(&from), named(&to))),
        }
    }
    for ((kind, part), moves) in no_firmware {
        let what = if kind == "connector" { "pinout changes (update the pinout or harness drawing)" } else { "ESD channels change" };
        notes.push(format!("{part} {what}, no firmware change: {}", moves.join(", ")));
    }
    notes
}

/// One line per changed pad, `REF.PAD: old -> new` ("free" for no net): the
/// list stays short on a 30-pad reassignment (the objects are in apply_args).
fn moves_json(changes: &Changes, board_before: &BTreeMap<PadKey, Option<String>>) -> Vec<Value> {
    let name = |n: Option<&String>| n.cloned().unwrap_or_else(|| "free".into());
    changes.iter().map(|(k, new)| json!(format!("{}: {} -> {}", pad_name(k), name(board_before.get(k).and_then(Option::as_ref)), name(new.as_ref())))).collect()
}

fn rip_json(model: &BoardModel, rips: &Rips) -> Value {
    let nets: BTreeSet<String> = rips.0.iter().filter_map(|&t| model.tracks[t].seg.net.clone()).chain(rips.1.iter().filter_map(|&v| model.vias[v].net.clone())).collect();
    let uuids: BTreeSet<&String> = rips.0.iter().filter_map(|&t| model.tracks[t].uuid.as_ref()).collect();
    json!({"nets": nets, "tracks": uuids.len(), "vias": rips.1.len()})
}

pub(crate) struct Rendered {
    pub best: Option<Value>,
    pub others: Vec<Value>,
    pub decision: String,
}

/// The response pieces for a suggestion (also used by `check_routability`).
pub(crate) fn render(s: &Suggestion, model: &BoardModel, board: &Path, schematic: Option<&Path>, sha: &str, names: &BTreeMap<PadKey, String>, shown: usize) -> Rendered {
    let before: BTreeMap<PadKey, Option<String>> = model.pads.iter().map(|p| ((p.reference.clone(), p.number.clone()), p.net.clone().filter(|n| !is_free(Some(n))))).collect();
    let entry = |rank: usize, v: &Verified| -> Value {
        let c = &v.candidate;
        let frees: Vec<&String> = s.baseline.blocked_nets.difference(&v.metrics.blocked_nets).collect();
        let rip = rip_json(model, &v.rips);
        let needs_rip = !v.rips.0.is_empty() || !v.rips.1.is_empty();
        let mut apply = json!({
            "board": board,
            "assignments": c.changes.iter().map(|(k, n)| json!({"pad": pad_name(k), "net": n, "group": c.group_of.get(k)})).collect::<Vec<_>>(),
            "attached_copper": if needs_rip { "rip_up" } else { "refuse" },
            "expected_plan_revision": sha,
            "dry_run": false,
        });
        if let Some(sch) = schematic {
            apply["schematic"] = json!(sch);
        }
        json!({
            "rank": rank,
            "kind": c.kind,
            "groups": c.group_of.values().collect::<BTreeSet<_>>(),
            "moves": moves_json(&c.changes, &before),
            "metrics": v.metrics.deltas(&s.baseline),
            "frees": frees,
            "rips_up": if needs_rip { rip } else { Value::Null },
            "firmware": firmware_notes(&c.changes, &c.group_of, &s.domains, &before, names),
            "apply_args": apply,
        })
    };
    let best = s.ranked.first().map(|v| entry(1, v));
    // Alternatives stay short unless asked for in full: their moves are in
    // their apply_args, and the firmware notes come with the one applied.
    let others = s
        .ranked
        .iter()
        .enumerate()
        .skip(1)
        .take(shown.saturating_sub(1))
        .map(|(i, v)| {
            let mut e = entry(i + 1, v);
            if shown <= 3 {
                if let Value::Object(m) = &mut e {
                    m.remove("moves");
                    m.remove("firmware");
                }
            }
            e
        })
        .collect();
    let decision = match s.ranked.first() {
        Some(v) => {
            let m = &v.metrics;
            let b = &s.baseline;
            let rip = if v.rips.0.is_empty() && v.rips.1.is_empty() { String::new() } else { format!(" It rips up the copper on the swapped pads ({}); route those nets again in the next grouped pass.", rip_json(model, &v.rips)["nets"]) };
            format!(
                "Apply best (apply_pin_swaps with best.apply_args): verified by the pre-check's own analysis, airwires blocked on every layer {} -> {}, crossings {} -> {}, vias estimate {} -> {}, open nets {} -> {}{}.{rip} Then call check_routability (apply_pin_swaps returns it) and route the open nets as it says.",
                b.blocked, m.blocked, b.crossings, m.crossings, b.vias, m.vias, b.open_nets.len(), m.open_nets.len(),
                if m.reopened(b).is_empty() { String::new() } else { format!(" ({} reopened: routed before, to route again)", m.reopened(b).len()) }
            )
        }
        None if s.baseline.open_nets.is_empty() => "No swap needed: every net is routed, so a swap would only reopen routed nets.".to_string(),
        None => {
            let movable: BTreeSet<&String> = s.domains.iter().flat_map(|d| d.movable.iter()).collect();
            let fixed: Vec<&String> = s.baseline.open_nets.iter().filter(|n| !movable.contains(n)).take(8).collect();
            format!(
                "No swap improves the board: {} candidate(s) from the swap groups were re-checked and none is better on the pre-check's metrics (blocked {}, crossings {}, vias estimate {}).{} Move a part, or route the blocked airwires by hand (route_path).",
                s.considered,
                s.baseline.blocked,
                s.baseline.crossings,
                s.baseline.vias,
                if fixed.is_empty() { String::new() } else { format!(" Open nets with no pad in any swap group (they cannot move): {}.", fixed.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")) }
            )
        }
    };
    Rendered { best, others, decision }
}

fn placeholder_for(names: &BTreeMap<PadKey, String>) -> impl Fn(&PadKey) -> String + '_ {
    move |k: &PadKey| schematic::unconnected_name(k, names.get(k).map(String::as_str))
}

// ─── suggest_pin_swaps ──────────────────────────────────────────────────────

async fn handle_suggest(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let allow_rip_up = args["allow_rip_up"].as_bool().unwrap_or(true);
    let budget = args["max_verified"].as_u64().unwrap_or(DEFAULT_VERIFIED as u64).clamp(1, 12) as usize;
    let verbose = args["verbosity"].as_str() == Some("full");
    let only: Option<Vec<String>> = args["groups"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
    let (content, source) = match board_text(ctx, &board).await? {
        Ok(v) => v,
        Err(r) => return Ok(r),
    };
    let (intent, _) = match crate::tools::design_intent::intent_for_board(&board) {
        Ok(v) => v,
        Err(e) => return Ok(failed(format!("the design intent beside the board cannot be read: {e:#}"))),
    };
    if intent.swap_groups.is_empty() {
        return Ok(CallToolResult::json(&json!({
            "decision": "No swap groups: the design intent declares no swap_groups, so no pin may move. Declare them with set_design_intent (swap_groups: which pins are interchangeable, each with its source), then call again.",
            "best": null,
            "example": {"swap_groups": [{"id": "header", "kind": "connector", "part": "J5", "pads": ["3", "4", "5"], "source": "user: header order is free"}]},
        })));
    }
    let sha = crate::tools::route_log::sha256_hex(&content);
    let tree = konnect_sexp::parse_sexp(&content)?;
    let mut model = BoardModel::read_with_intent(&tree, &intent);
    let rules = NetRules::for_board(&board).unwrap_or_else(|| NetRules::from_project(None));
    let sch_path = schematic_path(args, &board);
    let sch_text = std::fs::read_to_string(&sch_path).ok();
    let tried = crate::tools::route_log::tried_swaps(&crate::tools::route_log::read(&board), &sha);
    let project_dir = board.parent().unwrap_or(Path::new(".")).to_path_buf();
    // Names first (they are the placeholder nets of freed pads).
    let pre_domains = groups::resolve(&intent, &model, &project_dir);
    let names = pin_names(&model, sch_text.as_deref(), &pre_domains);
    let placeholder = placeholder_for(&names);
    let started = std::time::Instant::now();
    let s = match suggest(&mut model, &rules, &intent, &project_dir, &SuggestOptions { tried: &tried, allow_rip_up, budget, only: only.as_deref(), placeholder: &placeholder }) {
        Ok(s) => s,
        Err(e) => return Ok(failed(format!("suggest_pin_swaps: {e}"))),
    };
    let shown = if verbose { usize::MAX } else { 3 };
    let r = render(&s, &model, &board, sch_text.as_ref().map(|_| sch_path.as_path()), &sha, &names, shown);
    let refused: Vec<Value> = s.domains.iter().flat_map(|d| d.refused.iter().map(move |r| { let mut r = r.clone(); r["group"] = json!(d.group.id); r })).collect();
    let refused_count = refused.len();
    Ok(CallToolResult::json(&json!({
        "decision": r.decision,
        "best": r.best,
        "alternatives": r.others,
        "baseline": s.baseline.json(),
        "plan_revision": sha,
        "board_source": source,
        "groups": s.domains.iter().map(Domain::json_summary).collect::<Vec<_>>(),
        "refused": if verbose { json!(refused) } else { json!(refused.into_iter().take(8).collect::<Vec<_>>()) },
        "refused_count": refused_count,
        "tried_swaps": tried,
        "search": {
            "candidates_verified": s.verified,
            "improving": s.ranked.len(),
            "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            "airwires": "spanning tree per net (the same construction for the baseline and every candidate); apply_pin_swaps then runs check_routability with KiCad's own ratsnest",
            "method": "proxy (Huang et al. eq. 25 + blocked-by-copper; Hungarian start, pairwise swaps) generates; routability::analyse ranks (reviews/pass29-design.md)",
        },
    })))
}

// ─── apply_pin_swaps ────────────────────────────────────────────────────────

/// The assignments as changes, checked against the intent's groups: every
/// change on a pad its group has in play, a `gpio`/`connector` group's nets
/// only permuted among its pads, a `peripheral`/`esd_channels` group in one
/// of its allowed configurations.
pub(crate) fn validate(args: &Value, domains: &[Domain]) -> Result<(Changes, BTreeMap<PadKey, String>), String> {
    let list = args["assignments"].as_array().ok_or("assignments must be an array")?;
    if list.is_empty() {
        return Err("assignments is empty".into());
    }
    let mut changes = Changes::new();
    let mut group_of = BTreeMap::new();
    for a in list {
        let key = a["pad"].as_str().and_then(parse_pad).ok_or_else(|| format!("pad {} must be REF.PAD", a["pad"]))?;
        let net = match &a["net"] {
            Value::Null => None,
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            other => return Err(format!("{}: net must be a net name or null, not {other}", pad_name(&key))),
        };
        let group = a["group"].as_str().ok_or_else(|| format!("{}: group is required", pad_name(&key)))?.to_string();
        if changes.insert(key.clone(), net).is_some() {
            return Err(format!("{} is assigned twice", pad_name(&key)));
        }
        group_of.insert(key, group);
    }
    let ids: BTreeSet<&String> = group_of.values().collect();
    for id in ids {
        let d = domains.iter().find(|d| &d.group.id == id).ok_or_else(|| format!("the intent has no swap group '{id}'"))?;
        if let Some(e) = &d.error {
            return Err(format!("swap group '{id}' cannot be used: {e}"));
        }
        let mine: Vec<(&PadKey, &Option<String>)> = changes.iter().filter(|(k, _)| group_of.get(*k) == Some(id)).collect();
        let mut after = d.current.clone();
        for (k, n) in &mine {
            if k.0 != d.group.part || !d.current.contains_key(&k.1) {
                return Err(format!("{} is not a pad in play in group '{id}' ({} pads: {}; refused: {})", pad_name(k), d.group.part, d.current.keys().cloned().collect::<Vec<_>>().join(", "), d.refused.len()));
            }
            after.insert(k.1.clone(), (*n).clone());
        }
        match d.group.kind.as_str() {
            "gpio" | "connector" => {
                let before: BTreeSet<&String> = d.current.values().flatten().collect();
                let now: Vec<&String> = after.values().flatten().collect();
                let now_set: BTreeSet<&String> = now.iter().copied().collect();
                if now.len() != now_set.len() || now_set != before {
                    return Err(format!("group '{id}': the nets must be permuted among its pads (before: {:?}; after: {:?})", before, now));
                }
            }
            _ => {
                if !d.configs.contains(&after) {
                    return Err(format!("group '{id}': this is not one of the {} configurations its {} allow", d.configs.len(), if d.group.kind == "peripheral" { "ST pin data and instances" } else { "channels" }));
                }
            }
        }
    }
    changes.retain(|k, n| {
        let current = domains.iter().find(|d| Some(&d.group.id) == group_of.get(k)).and_then(|d| d.current.get(&k.1).cloned()).flatten();
        current != *n
    });
    if changes.is_empty() {
        return Err("the assignments change nothing".into());
    }
    group_of.retain(|k, _| changes.contains_key(k));
    Ok((changes, group_of))
}

struct LiveOutcome {
    checkpoint: Option<String>,
    committed: bool,
    after_sha: Option<String>,
    error: Option<String>,
}

async fn handle_apply(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let rip_up = match args["attached_copper"].as_str().unwrap_or("refuse") {
        "refuse" => false,
        "rip_up" => true,
        _ => return Ok(refuse("attached_copper", "must be 'refuse' or 'rip_up'")),
    };
    let (content, source) = match board_text(ctx, &board).await? {
        Ok(v) => v,
        Err(r) => return Ok(r),
    };
    let sha = crate::tools::route_log::sha256_hex(&content);
    if let Some(expected) = args["expected_plan_revision"].as_str() {
        if expected != sha {
            return Ok(refuse("expected_plan_revision", "the board changed since that plan; call suggest_pin_swaps again"));
        }
    }
    let (intent, _) = match crate::tools::design_intent::intent_for_board(&board) {
        Ok(v) => v,
        Err(e) => return Ok(failed(format!("the design intent beside the board cannot be read: {e:#}"))),
    };
    let tree = konnect_sexp::parse_sexp(&content)?;
    let mut model = BoardModel::read_with_intent(&tree, &intent);
    let project_dir = board.parent().unwrap_or(Path::new(".")).to_path_buf();
    let domains = groups::resolve(&intent, &model, &project_dir);
    let (changes, group_of) = match validate(args, &domains) {
        Ok(v) => v,
        Err(e) => return Ok(refuse("assignments", e)),
    };
    let before: BTreeMap<PadKey, Option<String>> = changes.keys().map(|k| (k.clone(), model.pads.iter().find(|p| p.reference == k.0 && p.number == k.1).and_then(|p| p.net.clone()).filter(|n| !is_free(Some(n))))).collect();
    // Copper on the swapped pads.
    let mut rip_tracks = BTreeSet::new();
    let mut rip_vias = BTreeSet::new();
    let mut attached: Vec<Value> = Vec::new();
    for k in changes.keys() {
        let Some(i) = model.pads.iter().position(|p| p.reference == k.0 && p.number == k.1) else { continue };
        let c = optimise::attached_copper(&model, i);
        if c.is_empty() {
            continue;
        }
        attached.push(json!({"pad": pad_name(k), "net": model.pads[i].net, "tracks": c.tracks.len(), "vias": c.vias.len(), "locked": c.locked}));
        if c.locked {
            return Ok(refuse("attached_copper", format!("{} has locked copper attached; unlock it (or route it differently) first: nothing changed", pad_name(k))));
        }
        rip_tracks.extend(c.tracks);
        rip_vias.extend(c.vias);
    }
    if !attached.is_empty() && !rip_up {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: "attached_copper".into(), reason: "copper is attached to swapped pads".into() },
            serde_json::to_string(&json!({"refused": "copper is attached to swapped pads; nothing changed. Call again with attached_copper 'rip_up' to delete it (the nets are then routed again), or pick another swap", "attached": attached}))?,
        ));
    }
    let mut rip_ids: BTreeSet<String> = BTreeSet::new();
    for &t in &rip_tracks {
        match &model.tracks[t].uuid {
            Some(u) => {
                rip_ids.insert(u.clone());
            }
            None => return Ok(failed("a track to rip up has no KIID; nothing changed")),
        }
    }
    for &v in &rip_vias {
        match &model.vias[v].uuid {
            Some(u) => {
                rip_ids.insert(u.clone());
            }
            None => return Ok(failed("a via to rip up has no KIID; nothing changed")),
        }
    }
    // The schematic plan.
    let sch_path = schematic_path(args, &board);
    let sch_text = match konnect_sexp::writer::read_consistent(&sch_path) {
        Ok(t) => t,
        Err(e) => return Ok(failed(format!("the schematic {} cannot be read ({e}); a pin swap changes schematic and board together", sch_path.display()))),
    };
    let plan = match schematic::plan(&sch_text, &changes, &before) {
        Ok(p) => p,
        Err(e) => return Ok(failed(format!("schematic: {e}; nothing changed"))),
    };
    let names = pin_names(&model, Some(&sch_text), &domains);
    let placeholder = placeholder_for(&names);
    let rules = NetRules::for_board(&board).unwrap_or_else(|| NetRules::from_project(None));
    let predicted = match (optimise::metrics_of(&model, &rules), optimise::verify(&mut model, &rules, &changes, &(rip_tracks.clone(), rip_vias.clone()), &placeholder)) {
        (Ok(b), Ok(a)) => a.deltas(&b),
        (Err(e), _) | (_, Err(e)) => json!(format!("not computed: {e}")),
    };
    let firmware = firmware_notes(&changes, &group_of, &domains, &before, &names);
    let key = optimise::swap_key(&changes);
    let mut out = json!({
        "dry_run": dry_run,
        "diff": changes.iter().map(|(k, n)| json!({"pad": pad_name(k), "net_before": before.get(k).cloned().flatten(), "net_after": n})).collect::<Vec<_>>(),
        "schematic_edits": plan.edits,
        "rips_up": {"items": rip_ids.len(), "by_pad": attached},
        "predicted": predicted,
        "firmware": firmware,
        "plan_revision": sha,
        "board_source": source,
    });
    if dry_run {
        out["next_step"] = json!("Dry run: call again with dry_run false (and expected_plan_revision) to apply.");
        return Ok(CallToolResult::json(&out));
    }

    // 0. The checkpoint: the board as planned, with the schematic when it
    // sits beside the board, so restore_checkpoint puts both back.
    let with_schematic = sch_path == crate::tools::board_history::checkpoint_schematic_path(&board);
    let checkpoint = if with_schematic {
        crate::tools::board_history::write_checkpoint_with_schematic(&board, &content, "before-pin-swap", source)
    } else {
        crate::tools::board_history::write_checkpoint(&board, &content, "before-pin-swap", source)
    }
    .ok();
    // 1. The schematic.
    if let Err(e) = konnect_sexp::writer::write_atomic_if_unchanged(&sch_path, &sch_text, &plan.new_content) {
        return Ok(failed(format!("the schematic could not be written ({e}); nothing changed")));
    }
    let restore_sch = || konnect_sexp::writer::write_atomic_if_unchanged(&sch_path, &plan.new_content, &sch_text).map_err(|e| e.to_string());
    let keys: Vec<PadKey> = changes.keys().cloned().collect();
    let readback = schematic::read_back(&plan.new_content, &keys);
    let expected: BTreeMap<PadKey, Option<String>> = changes.clone();
    if readback.as_ref().ok() != Some(&expected) {
        let restored = restore_sch();
        return Ok(failed(format!("the schematic read-back does not match the plan ({readback:?}); schematic restored: {restored:?}; the board was not touched")));
    }
    // 2. KiCad's netlist names the board nets.
    let cli = if ctx.config.kicad_cli.is_empty() { "kicad-cli".to_string() } else { ctx.config.kicad_cli.clone() };
    let mut edit = board::BoardEdit { pads: BTreeMap::new(), rip: rip_ids.clone() };
    let netlist = match tempfile::Builder::new().suffix(".net").tempfile() {
        Ok(temp) => match crate::tools::cli::export_netlist(&cli, &sch_path, temp.path(), "kicadsexpr").await {
            Ok(()) => std::fs::read_to_string(temp.path()).ok().and_then(|t| crate::tools::pcb_sync::netlist_pad_nets(&t).ok()),
            Err(_) => None,
        },
        Err(_) => None,
    };
    let netlist_check = match &netlist {
        Some(nets) => {
            let mut wrong = Vec::new();
            for (k, n) in &changes {
                let got = nets.get(k).cloned();
                match (n, &got) {
                    (Some(want), Some(g)) if g == want => {}
                    (None, Some(g)) if g.starts_with("unconnected-") => {}
                    _ => wrong.push(format!("{}: netlist {:?}, planned {:?}", pad_name(k), got, n)),
                }
                if let Some(g) = got {
                    edit.pads.insert(k.clone(), g);
                }
            }
            if !wrong.is_empty() {
                let restored = restore_sch();
                return Ok(failed(format!("KiCad's netlist of the edited schematic does not match the plan ({}); schematic restored: {restored:?}; the board was not touched", wrong.join("; "))));
            }
            "KiCad's netlist export (kicad-cli) of the edited schematic names the planned net on every changed pin"
        }
        None => {
            for (k, n) in &changes {
                edit.pads.insert(k.clone(), n.clone().unwrap_or_else(|| placeholder(k)));
            }
            "kicad-cli was not available: the schematic was checked by Konnect's own read-back of the pin attachments, and free pins take KiCad's unconnected-(REF-PIN-PadN) name"
        }
    };
    // 3. The board.
    let board_for_ipc = board.clone();
    let edit_for_ipc = edit.clone();
    let planned_sha = sha.clone();
    let checkpoint_for_ipc = checkpoint.clone();
    let write = crate::tools::pcb_board::attempt_ipc_write(ctx, &board, "pin swap", move |client| {
        let document = client.find_open_board(&board_for_ipc)?;
        let text = client.save_document_to_string_in(document.clone())?;
        if crate::tools::route_log::sha256_hex(&text) != planned_sha {
            return Ok(LiveOutcome { checkpoint: checkpoint_for_ipc, committed: false, after_sha: None, error: Some("the live board changed since the plan; nothing written to it".into()) });
        }
        let checkpoint = checkpoint_for_ipc;
        match board::apply_live(client, document.clone(), &edit_for_ipc) {
            Ok(()) => {
                let after = client.save_document_to_string_in(document).ok().map(|t| crate::tools::route_log::sha256_hex(&t));
                Ok(LiveOutcome { checkpoint, committed: true, after_sha: after, error: None })
            }
            Err(e) => {
                // A failure before the commit changed nothing; after it (the
                // read-back), the board holds the swap.
                let now = client.save_document_to_string_in(document).ok().map(|t| crate::tools::route_log::sha256_hex(&t));
                let committed = now.as_deref().is_some_and(|s| s != planned_sha);
                Ok(LiveOutcome { checkpoint, committed, after_sha: now, error: Some(format!("{e:#}")) })
            }
        }
    })
    .await?;
    let (method, outcome) = match write {
        crate::tools::pcb_board::BoardWrite::Ipc(o) => ("ipc: one KiCad commit 'Swap pins' (one Ctrl-Z undoes the board side)", o),
        crate::tools::pcb_board::BoardWrite::File(reason) => {
            let o = (|| -> LiveOutcome {
                let text = match konnect_sexp::writer::read_consistent(&board) {
                    Ok(t) => t,
                    Err(e) => return LiveOutcome { checkpoint: None, committed: false, after_sha: None, error: Some(format!("read the board: {e}")) },
                };
                if crate::tools::route_log::sha256_hex(&text) != sha {
                    return LiveOutcome { checkpoint: None, committed: false, after_sha: None, error: Some("the board file changed since the plan".into()) };
                }
                let checkpoint = checkpoint.clone();
                let new = match board::edit_text(&text, &edit) {
                    Ok(n) => n,
                    Err(e) => return LiveOutcome { checkpoint, committed: false, after_sha: None, error: Some(format!("{e:#}")) },
                };
                if let Err(e) = konnect_sexp::writer::write_atomic_if_unchanged(&board, &text, &new) {
                    return LiveOutcome { checkpoint, committed: false, after_sha: None, error: Some(format!("write the board: {e}")) };
                }
                let back = konnect_sexp::writer::read_consistent(&board).map_err(|e| anyhow::anyhow!("{e}")).and_then(|t| board::check_text(&t, &edit).map(|_| t));
                match back {
                    Ok(t) => LiveOutcome { checkpoint, committed: true, after_sha: Some(crate::tools::route_log::sha256_hex(&t)), error: None },
                    Err(e) => {
                        // Put the old bytes back.
                        let undo = konnect_sexp::writer::write_atomic_if_unchanged(&board, &new, &text);
                        LiveOutcome { checkpoint, committed: undo.is_err(), after_sha: None, error: Some(format!("{e:#}; old board restored: {}", undo.is_ok())) }
                    }
                }
            })();
            let _ = reason;
            ("file: the saved board was edited (KiCad does not hold it)", o)
        }
        crate::tools::pcb_board::BoardWrite::Refused(result) => {
            let restored = restore_sch();
            let text = result.content.iter().find_map(|c| match c {
                crate::mcp::protocol::ToolContent::Text { text } => Some(text.clone()),
                _ => None,
            }).unwrap_or_default();
            return Ok(failed(format!("the board was not changed ({text}); schematic restored: {restored:?}")));
        }
    };
    if let Some(error) = outcome.error {
        let sch_restored = restore_sch();
        let board_restored = if outcome.committed {
            match &outcome.checkpoint {
                Some(id) => {
                    let r = crate::tools::board_history::restore_for_recovery(ctx, &board, id).await;
                    format!("the board held part of the swap; restore_checkpoint '{id}': {r}")
                }
                None => "the board holds the swap and no checkpoint was taken: press Ctrl-Z in KiCad".to_string(),
            }
        } else {
            "the board was not changed".to_string()
        };
        return Ok(failed(format!("the board side failed: {error}. Schematic restored: {sch_restored:?}; {board_restored}")));
    }
    // 4. Route log, then the pre-check.
    let moved: BTreeSet<String> = changes.values().flatten().cloned().chain(before.values().flatten().cloned()).collect();
    let live = method.starts_with("ipc");
    let log_note = crate::tools::route_log::append(&board, crate::tools::route_log::Event {
        kind: "pin_swap".into(),
        board_sha256: outcome.after_sha.clone(),
        before_sha256: Some(sha.clone()),
        swaps: vec![key.clone()],
        nets: moved.into_iter().collect(),
        undo_entries: Some(if live { 1 } else { 0 }),
        undo_last_entry: live.then(|| "Swap pins".to_string()),
        checkpoint: outcome.checkpoint.clone(),
        ..Default::default()
    })
    .err()
    .map(|e| format!("the route log could not be written ({e:#})"));
    let check = crate::tools::routability::handle_check_routability(&json!({"board": board}), ctx).await;
    let check_json = match check {
        Ok(r) if !r.is_error => r.content.iter().find_map(|c| match c {
            crate::mcp::protocol::ToolContent::Text { text } => serde_json::from_str::<Value>(text).ok(),
            _ => None,
        }),
        _ => None,
    };
    out["applied"] = json!(true);
    out["method"] = json!(method);
    out["verified"] = json!({
        "schematic": netlist_check,
        "board": "read back: every changed pad carries its new net and every ripped item is gone",
        "board_nets": edit.pads.iter().map(|(k, n)| json!({"pad": pad_name(k), "net": n})).collect::<Vec<_>>(),
    });
    out["checkpoint_before"] = json!(outcome.checkpoint);
    out["undo"] = json!(match (&outcome.checkpoint, with_schematic) {
        (Some(id), true) => format!("restore_checkpoint '{id}' puts the board and the schematic back together (Ctrl-Z in KiCad would undo the board only and leave the schematic swapped)"),
        (Some(id), false) => format!("restore_checkpoint '{id}' puts the board back; the schematic {} is not beside the board, so undo its edit with apply_pin_swaps and the old nets", sch_path.display()),
        (None, _) => "no checkpoint could be written: undo with apply_pin_swaps and the old nets".to_string(),
    });
    out["swap_key"] = json!(key);
    if let Some(n) = log_note {
        out["route_log_note"] = json!(n);
    }
    out["check_routability"] = match check_json {
        Some(c) => json!({
            "verdict": c["verdict"],
            "recommendation": c["recommendation"],
            "needs_action": c["needs_action"],
            "open_nets": c["rip_up_state"]["open_nets"],
            "blocked_nets": c["rip_up_state"]["blocked_nets"],
            "crossings": c["crossings"]["crossings"],
            "blocked_everywhere": c["crossings"]["crossing_existing_copper_on_every_layer"],
            "airwires_source": c["airwires"]["source"],
        }),
        None => json!("check_routability failed after the swap; call it directly"),
    };
    out["next_step"] = json!("Route the open nets as check_routability says (the swapped nets first, in one grouped pass). If the result is worse, restore_checkpoint with checkpoint_before and do not apply this swap again from that state (the route log remembers it).");
    Ok(CallToolResult::json(&out))
}
