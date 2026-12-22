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
#[cfg(test)]
mod review_e_tests;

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
            |args, ctx| async move { crate::tools::routability::with_floor_report(handle_suggest(args, ctx).await, args) }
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
            |args, ctx| async move { crate::tools::routability::with_floor_report(handle_apply(args, ctx).await, args) }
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

/// One line per disabled group (re-review R-M1: an older or stale group is
/// ignored by the swap tools, and says why).
pub(crate) fn group_warnings(domains: &[Domain]) -> Vec<String> {
    domains.iter().filter_map(|d| d.error.as_ref().map(|e| format!("swap group '{}' is disabled and ignored: {e}", d.group.id))).collect()
}

/// The groups resolved and the pin names, for one board and schematic.
pub(crate) struct Prepared {
    pub domains: Vec<Domain>,
    pub names: BTreeMap<PadKey, String>,
}

pub(crate) fn prepare(intent: &DesignIntent, model: &BoardModel, project_dir: &Path, sch_text: Option<&str>) -> Prepared {
    let base = pin_names(model, sch_text, &[]);
    let sch_pins: Option<BTreeSet<PadKey>> = sch_text.and_then(|t| konnect_sexp::parse_sexp(t).ok()).map(|t| schematic::pin_sites(&t).into_keys().collect());
    let input = groups::ResolveInput { project_dir, names: &base, sch_pins: sch_pins.as_ref() };
    let mut domains = groups::resolve(intent, model, &input);
    // Re-review R-M1: a repeated id disables the later group (an older or
    // hand-edited file); every disabled group is named in the warnings.
    let mut seen = BTreeSet::new();
    for d in &mut domains {
        if !seen.insert(d.group.id.clone()) && d.error.is_none() {
            d.error = Some("the id is used twice; this group is ignored".into());
        }
    }
    let names = pin_names(model, sch_text, &domains);
    Prepared { domains, names }
}

// ─── The engine ─────────────────────────────────────────────────────────────

/// Track and via indices a candidate rips up.
pub(crate) type Rips = (BTreeSet<usize>, BTreeSet<usize>);

pub(crate) struct Verified {
    pub candidate: Candidate,
    pub metrics: Metrics,
    pub rips: Rips,
    /// Why it is not advice (`None`: recommended): too small a gain
    /// ([`not_recommended`]) or a tabu reversal ([`reversal`]).
    pub why_not: Option<String>,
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
    /// Pass 32 (#8): the applied swaps, for the tabu rule.
    pub history: &'a crate::tools::route_log::SwapHistory,
}

pub(crate) struct Suggestion {
    pub baseline: Metrics,
    pub ranked: Vec<Verified>,
    pub domains: Vec<Domain>,
    pub considered: usize,
    pub verified: usize,
    /// Candidates dropped because they repeat half or more of a tried swap.
    pub overlap_dropped: usize,
}

/// Generate, verify and rank. `model` is changed only for the duration of
/// each verification.
pub(crate) fn suggest(model: &mut BoardModel, rules: &NetRules, mut domains: Vec<Domain>, o: &SuggestOptions) -> Result<Suggestion, String> {
    if let Some(ids) = o.only {
        domains.retain(|d| ids.contains(&d.group.id));
    }
    let pads: BTreeSet<PadKey> = domains.iter().flat_map(|d| d.current.keys().map(|p| d.key(p)).collect::<Vec<_>>()).collect();
    let placeholder = o.placeholder;
    let (shortlist, overlap_dropped): (Vec<(Candidate, Rips)>, usize) = {
        let proxy = optimise::Proxy::new(model, &pads, o.allow_rip_up);
        let (all, dropped) = optimise::candidates(model, &domains, &proxy, o.tried);
        (all.into_iter().filter_map(|c| proxy.rips(&c.changes).map(|r| (c, r))).take(o.budget).collect(), dropped)
    };
    let (cands, rips): (Vec<Candidate>, Vec<Rips>) = shortlist.into_iter().unzip();
    let baseline = optimise::metrics_of(model, rules)?;
    let considered = cands.len();
    let mut ranked = Vec::new();
    for (candidate, rips) in cands.into_iter().zip(rips) {
        let metrics = optimise::verify(model, rules, &candidate.changes, &rips, placeholder)?;
        if metrics.better_than(&baseline) {
            // User decision D4 (2026-11-26, review M3): a reversal that frees
            // a blocked airwire is advice at once (aspiration: better than
            // anything the tabu protects); otherwise it waits for a failed
            // import.
            let why_not = not_recommended(&metrics, &baseline).or_else(|| if frees_blocked(&metrics, &baseline) { None } else { reversal(&candidate.changes, o.history) });
            ranked.push(Verified { candidate, metrics, rips, why_not });
        }
    }
    // Recommended first (review M3), then by the verified key; ties broken
    // by the swap key, so equal candidates come out the same every run
    // (Pass 32 #8).
    ranked.sort_by(|a, b| {
        let key = |v: &Verified| (v.why_not.is_some(), v.metrics.key(&baseline), v.rips.0.len() + v.rips.1.len(), v.candidate.changes.len(), optimise::swap_key(&v.candidate.changes));
        key(a).cmp(&key(b))
    });
    Ok(Suggestion { baseline, verified: considered, ranked, domains, considered, overlap_dropped })
}

/// Review M3 (user decision): a swap is recommended only when it frees a
/// blocked airwire (fewer blocked + reopened, or a net no longer blocked),
/// or cuts crossings without adding vias (or vias without adding
/// crossings). Anything else is listed as marginal, never as advice:
/// `Some(why not)`.
///
/// Pass 32 (#8, hysteresis): a cut counts only when it clears a margin,
/// at least max(2, 10 % of the baseline) crossings or 2 vias
/// ([`MIN_CROSSINGS_CUT`], [`MIN_VIAS_CUT`]). The board run's advice moved
/// /NRF_IRQ back and forth on cuts of one or two crossings, which the
/// estimate does not resolve (`arxiv-2611-02304-global-routing-rrr-history`:
/// without memory or margin, rip-up-style advice need not converge).
/// The swap frees a blocked airwire: a net no longer blocked, or fewer
/// blocked (reopened nets counted as blocked).
pub(crate) fn frees_blocked(m: &Metrics, base: &Metrics) -> bool {
    !base.blocked_nets.difference(&m.blocked_nets).collect::<Vec<_>>().is_empty() || m.blocked + m.reopened(base).len() < base.blocked
}

pub(crate) fn not_recommended(m: &Metrics, base: &Metrics) -> Option<String> {
    let frees = frees_blocked(m, base);
    // User decision D4 (2026-11-26): max(2, min(⌈10 %⌉, 5)) crossings.
    let margin = MIN_CROSSINGS_CUT.max(((base.crossings as f64 * 0.1).ceil() as usize).min(MAX_CROSSINGS_MARGIN));
    let crossings_down = m.crossings + margin <= base.crossings && m.vias <= base.vias;
    let vias_down = m.vias + MIN_VIAS_CUT <= base.vias && m.crossings <= base.crossings;
    if frees || crossings_down || vias_down {
        return None;
    }
    Some(if (m.crossings < base.crossings && m.vias <= base.vias) || (m.vias < base.vias && m.crossings <= base.crossings) {
        format!("not recommended: it frees no blocked airwire, and its cut ({} crossings, {} vias) is under the margin (at least {margin} crossings or {MIN_VIAS_CUT} vias): the estimate does not resolve a gain that small", base.crossings as i64 - m.crossings as i64, base.vias as i64 - m.vias as i64)
    } else if m.crossings < base.crossings || m.vias < base.vias {
        "not recommended: it trades crossings against vias and frees no blocked airwire".into()
    } else {
        "not recommended: it frees no blocked airwire and cuts neither crossings nor vias (a shorter airwire length only)".into()
    })
}

/// The hysteresis margins (D4): crossings cut by at least
/// max(2, min(⌈10 %⌉, 5)), or vias by at least 2.
pub(crate) const MIN_CROSSINGS_CUT: usize = 2;
/// The 10 % term is capped (user decision D4), so a large board's real
/// gains are not hidden.
pub(crate) const MAX_CROSSINGS_MARGIN: usize = 5;
pub(crate) const MIN_VIAS_CUT: usize = 2;

/// Pass 32 (#8): the stage the advice is valid for. The advice is derived
/// from this board state only: before the fan-out its plane vias are not
/// there to fence lanes, before routing no copper is, so earlier advice is
/// superseded by a later stage's (the board run's NRF_IRQ advice changed
/// between the pre-route check, the import and the rebuild for this reason).
pub(crate) fn stage(model: &BoardModel, baseline: &Metrics, sha: &str, imported: bool) -> Value {
    let open_plane = model.plane.unconnected_left_to_planes().len();
    // Review L1: autorouted copper, by the route log (the board is an
    // import's result or a later state of it), or an open net that already
    // has copper; not by the lock state (lock_routing locks autorouted
    // copper too). Hand routes close their nets.
    let open_with_copper = model.tracks.iter().any(|t| t.seg.net.as_ref().is_some_and(|n| baseline.open_nets.contains(n)));
    let autorouted = imported || open_with_copper;
    let (name, provisional, note) = if open_plane > 0 {
        ("pre_fanout", true, format!("{open_plane} plane pad(s) have no via yet: the fan-out's vias will change the lanes, so this advice is provisional; apply swaps after fanout_to_plane and the hand routes, just before the autoroute"))
    } else if baseline.open_nets.is_empty() {
        ("routed", false, "every net is routed: a swap only reopens routed nets".to_string())
    } else if !autorouted {
        ("pre_autoroute", false, "fanned out, no autorouted copper yet (only closed, hand-routed nets): the stage just before the autoroute, where a swap is cheapest and its advice holds until the board changes".to_string())
    } else {
        ("partly_routed", false, format!("{} net(s) open with routed copper on the board: a swap here may rip routed copper (rips_up)", baseline.open_nets.len()))
    };
    json!({"stage": name, "provisional": provisional, "valid_for": format!("this board state only (plan_revision {}…)", &sha[..12.min(sha.len())]), "note": note})
}

/// Pass 32 (#8, tabu): a candidate that puts a net back on a pad an applied
/// swap moved it off is a reversal, and not advice unless the aspiration
/// criterion holds: an import after that swap left the net open (the
/// current assignment was routed and failed). `Some(why not)`.
pub(crate) fn reversal(changes: &Changes, history: &crate::tools::route_log::SwapHistory) -> Option<String> {
    let back: Vec<String> = changes
        .iter()
        .filter_map(|(k, n)| {
            let n = n.as_ref()?;
            history.left.get(n).filter(|pads| pads.contains(&pad_name(k))).map(|_| (n, k))
        })
        .filter(|(n, _)| !history.failed.contains(*n))
        .map(|(n, k)| format!("{n} back to {}", pad_name(k)))
        .collect();
    (!back.is_empty()).then(|| {
        format!(
            "not recommended: it moves {} — a pad an applied swap moved it off (route log). Tabu unless it frees a blocked airwire, or until an import with the current assignment leaves the net open (aspiration; wikipedia-tabu-search), so the advice does not oscillate",
            back.join(", ")
        )
    })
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
    // Review M4: say which electrical limits were not checked for the MCU
    // groups this swap touches.
    let touched: BTreeSet<&String> = group_of.values().collect();
    for d in domains.iter().filter(|d| touched.contains(&d.group.id) && matches!(d.group.kind.as_str(), "gpio" | "peripheral")) {
        // Review fixes 3 (E-M2): the analog, EXTI and supply-domain limits too.
        for key in ["io_structure", "pin_speed", "analog", "exti", "supply_domain"] {
            if let Some(t) = d.limits[key].as_str().filter(|t| t.starts_with("NOT")) {
                notes.push(format!("{} ({}): {t}", d.group.part, d.group.id));
            }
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

/// What a rip-up takes: nets, track and via counts, and (review D2 caveat)
/// the other pads whose copper goes with it: the walk follows a net's
/// connected copper up to other pads, so on a bused net those branches are
/// ripped too.
fn rip_json(model: &BoardModel, rips: &Rips, changed: &BTreeSet<PadKey>) -> Value {
    let nets: BTreeSet<String> = rips.0.iter().filter_map(|&t| model.tracks[t].seg.net.clone()).chain(rips.1.iter().filter_map(|&v| model.vias[v].net.clone())).collect();
    let uuids: BTreeSet<&String> = rips.0.iter().filter_map(|&t| model.tracks[t].uuid.as_ref()).collect();
    let mut also: BTreeSet<String> = BTreeSet::new();
    for p in &model.pads {
        let key = (p.reference.clone(), p.number.clone());
        if changed.contains(&key) || p.net.as_ref().is_none_or(|n| !nets.contains(n)) {
            continue;
        }
        let touches_track = rips.0.iter().any(|&t| {
            let tr = &model.tracks[t];
            tr.seg.net == p.net
                && (!p.smd || p.layer == tr.seg.layer)
                && [tr.seg.a, tr.seg.b].iter().any(|&e| crate::tools::fanout::point_in_polygon(e, &p.outline) || crate::tools::fanout::polygon_distance(&[e, e, e], &p.outline) <= tr.width / 2.0 + 1e-3)
        });
        let touches_via = rips.1.iter().any(|&v| model.vias[v].net == p.net && crate::tools::fanout::point_in_polygon(model.vias[v].at, &p.outline));
        if touches_track || touches_via {
            also.insert(pad_name(&key));
        }
    }
    let mut out = json!({"nets": nets, "tracks": uuids.len(), "vias": rips.1.len()});
    if !also.is_empty() {
        out["also_disconnects"] = json!(also);
        out["note"] = json!("the copper walked from the swapped pads reaches these other pads of the same nets; it goes too, so they are routed again");
    }
    out
}

pub(crate) struct Rendered {
    pub best: Option<Value>,
    pub others: Vec<Value>,
    /// Better on the metrics but not recommended (review M3).
    pub marginal: Vec<Value>,
    pub decision: String,
}

/// The response pieces for a suggestion (also used by `check_routability`).
pub(crate) fn render(s: &Suggestion, model: &BoardModel, board: &Path, schematic: Option<&Path>, sha: &str, names: &BTreeMap<PadKey, String>, shown: usize) -> Rendered {
    let before: BTreeMap<PadKey, Option<String>> = model.pads.iter().map(|p| ((p.reference.clone(), p.number.clone()), p.net.clone().filter(|n| !is_free(Some(n))))).collect();
    let entry = |rank: usize, v: &Verified, full: bool| -> Value {
        let c = &v.candidate;
        let frees: Vec<&String> = s.baseline.blocked_nets.difference(&v.metrics.blocked_nets).collect();
        let changed: BTreeSet<PadKey> = c.changes.keys().cloned().collect();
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
        let why_not = v.why_not.clone();
        let mut e = json!({
            "rank": rank,
            "kind": c.kind,
            "recommended": why_not.is_none(),
            "groups": c.group_of.values().collect::<BTreeSet<_>>(),
            "moves": moves_json(&c.changes, &before),
            "metrics": v.metrics.deltas(&s.baseline),
            "frees": frees,
            "rips_up": if needs_rip { rip_json(model, &v.rips, &changed) } else { Value::Null },
            "firmware": firmware_notes(&c.changes, &c.group_of, &s.domains, &before, names),
            "apply_args": apply,
        });
        if let Some(w) = why_not {
            e["not_recommended"] = json!(w);
            // Marginal candidates carry no apply_args: they are not advice.
            if let Value::Object(m) = &mut e {
                m.remove("apply_args");
            }
        }
        if !full {
            if let Value::Object(m) = &mut e {
                m.remove("moves");
                m.remove("firmware");
            }
        }
        e
    };
    let (good, marginal): (Vec<&Verified>, Vec<&Verified>) = s.ranked.iter().partition(|v| v.why_not.is_none());
    let full_alternatives = shown > 3;
    let best = good.first().map(|v| entry(1, v, true));
    let others = good.iter().enumerate().skip(1).take(shown.saturating_sub(1)).map(|(i, v)| entry(i + 1, v, full_alternatives)).collect();
    let marginal_json = marginal.iter().enumerate().take(if full_alternatives { usize::MAX } else { 2 }).map(|(i, v)| entry(good.len() + i + 1, v, true)).collect();
    let decision = match good.first() {
        Some(v) => {
            let m = &v.metrics;
            let b = &s.baseline;
            let changed: BTreeSet<PadKey> = v.candidate.changes.keys().cloned().collect();
            let rip = if v.rips.0.is_empty() && v.rips.1.is_empty() {
                String::new()
            } else {
                let r = rip_json(model, &v.rips, &changed);
                format!(
                    " It rips up the copper on the swapped pads ({}){}; route those nets again in the next grouped pass.",
                    r["nets"],
                    r["also_disconnects"].as_array().map(|a| format!(", which also disconnects {}", a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))).unwrap_or_default()
                )
            };
            format!(
                "Apply best (apply_pin_swaps with best.apply_args): verified by the pre-check's own analysis on the optimiser's model (spanning-tree airwires), airwires blocked on every layer {} -> {}, crossings {} -> {}, vias estimate {} -> {}, open nets {} -> {}{}.{rip} Then call check_routability (apply_pin_swaps returns it) and route the open nets as it says.",
                b.blocked, m.blocked, b.crossings, m.crossings, b.vias, m.vias, b.open_nets.len(), m.open_nets.len(),
                if m.reopened(b).is_empty() { String::new() } else { format!(" ({} reopened: routed before, to route again)", m.reopened(b).len()) }
            )
        }
        None if !marginal.is_empty() => format!(
            "No swap is worth applying: {} candidate(s) measure better, but none frees a blocked airwire or clears the margin (at least max(2, min(10 %, 5)) fewer crossings or 2 fewer vias, the other not worse), or each reverses an applied swap without freeing a blocked airwire (listed in marginal with why). Route the blocked airwires by hand (route_path) or move a part.",
            marginal.len()
        ),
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
    Rendered { best, others, marginal: marginal_json, decision }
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
    // Review Low 4: an unknown group id is an error, not an empty search.
    if let Some(ids) = &only {
        let unknown: Vec<&String> = ids.iter().filter(|id| !intent.swap_groups.iter().any(|g| &&g.id == id)).collect();
        if !unknown.is_empty() {
            return Ok(refuse("groups", format!("the intent has no swap group {}; it has {}", unknown.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", "), intent.swap_groups.iter().map(|g| format!("'{}'", g.id)).collect::<Vec<_>>().join(", "))));
        }
    }
    let sha = crate::tools::route_log::sha256_hex(&content);
    let log = crate::tools::route_log::read(&board);
    // Review H1, re-review R-H1: no swap is proposed while the schematic
    // and the board disagree; the response says what to do about each pad.
    {
        let sync = crate::tools::schematic_sync::check(ctx, &content, &schematic_path(args, &board)).await;
        if sync.in_sync == Some(false) {
            let actions = crate::tools::schematic_sync::plan_resync(&board, &sync, &log, &sha);
            let mut j = sync.json();
            j["actions"] = json!(actions);
            return Ok(CallToolResult::json(&json!({
                "decision": format!("No swap while the schematic and the board disagree on {} pad(s): {}", sync.mismatched.len(), crate::tools::schematic_sync::headline(&actions).unwrap_or_default()),
                "best": null,
                "schematic_sync": j,
            })));
        }
    }
    // Pass 34 (N3): canonical order (geometry, not item order or KIIDs).
    let tree = crate::tools::canonical::parse_board(&content)?;
    let mut model = BoardModel::read_with_intent(&tree, &intent);
    let rules = NetRules::for_board(&board).unwrap_or_else(|| NetRules::from_project(None));
    let sch_path = schematic_path(args, &board);
    let sch_text = std::fs::read_to_string(&sch_path).ok();
    let tried = crate::tools::route_log::tried_swaps(&log, &sha);
    let history = crate::tools::route_log::swap_history(&log);
    let project_dir = board.parent().unwrap_or(Path::new(".")).to_path_buf();
    let Prepared { domains, names } = prepare(&intent, &model, &project_dir, sch_text.as_deref());
    let placeholder = placeholder_for(&names);
    let started = std::time::Instant::now();
    let s = match suggest(&mut model, &rules, domains, &SuggestOptions { tried: &tried, allow_rip_up, budget, only: only.as_deref(), placeholder: &placeholder, history: &history }) {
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
        "marginal": r.marginal,
        "baseline": s.baseline.json(),
        "stage": stage(&model, &s.baseline, &sha, crate::tools::route_log::after_import(&log, &sha)),
        "plan_revision": sha,
        "board_source": source,
        "groups": s.domains.iter().map(Domain::json_summary).collect::<Vec<_>>(),
        "swap_group_warnings": group_warnings(&s.domains),
        "refused": if verbose { json!(refused) } else { json!(refused.into_iter().take(8).collect::<Vec<_>>()) },
        "refused_count": refused_count,
        "tried_swaps": tried,
        "search": {
            "candidates_verified": s.verified,
            "improving": s.ranked.len(),
            "dropped_as_repeats_of_tried": s.overlap_dropped,
            "tried_rule": "a candidate that carries half or more of the moves (pad = net) of a swap undone from this board state is not proposed",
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
                // Review M4, E-M1, E-M2: the electrical limits (5 V
                // tolerance, speed, analog function), another group's
                // function on the same part, EXTI lines.
                d.check_config(&after).map_err(|why| format!("group '{id}': {why}"))?;
            }
            _ => {
                // Round-1 review Low 3: checked directly, not by membership
                // in the capped sample of alternatives.
                d.check_config(&after).map_err(|why| format!("group '{id}': {why}"))?;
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

/// Review M1: every pin whose net in the edited schematic's netlist is not
/// what the plan says: a changed pin with another net, or any other pin
/// whose net changed (a merge or a split), as `REF.PAD: before -> after`.
pub(crate) fn unplanned_netlist_changes(n0: &BTreeMap<PadKey, String>, n1: &BTreeMap<PadKey, String>, changes: &Changes) -> Vec<String> {
    let mut wrong = Vec::new();
    for key in n0.keys().chain(n1.keys()).collect::<BTreeSet<_>>() {
        let (was, now) = (n0.get(key), n1.get(key));
        let ok = match (changes.get(key), now) {
            (Some(Some(want)), Some(g)) => g == want,
            (Some(None), Some(g)) => g.starts_with("unconnected-"),
            (None, _) => was == now,
            (_, None) => false,
        };
        if !ok {
            wrong.push(format!("{}: {} -> {}", pad_name(key), was.map_or("none", String::as_str), now.map_or("none", String::as_str)));
        }
    }
    wrong
}

struct LiveOutcome {
    checkpoint: Option<String>,
    /// `None`: KiCad could not be read after the commit (review Low 9).
    committed: Option<bool>,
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
    // Pass 34 (N3): canonical order (geometry, not item order or KIIDs).
    let tree = crate::tools::canonical::parse_board(&content)?;
    let mut model = BoardModel::read_with_intent(&tree, &intent);
    let project_dir = board.parent().unwrap_or(Path::new(".")).to_path_buf();
    let sch_early = std::fs::read_to_string(schematic_path(args, &board)).ok();
    let Prepared { domains, names } = prepare(&intent, &model, &project_dir, sch_early.as_deref());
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
    // Review M1 and H1: KiCad's netlist of the schematic as it is, the
    // reference every pin is checked against after the edit; it must match
    // the board before anything is written. A kicad-cli that exists but
    // fails refuses; only a missing kicad-cli falls back, and says so.
    let (cli, cli_exists) = crate::tools::schematic_sync::kicad_cli(ctx);
    let netlist_before = if cli_exists {
        match crate::tools::schematic_sync::netlist(&cli, &sch_path).await {
            Ok(n) => Some(n),
            Err(e) => return Ok(failed(format!("{e}; the schematic cannot be checked, so nothing changed"))),
        }
    } else {
        None
    };
    if let Some(n0) = &netlist_before {
        let pads = board::pad_nets(&content)?;
        let mismatched = crate::tools::schematic_sync::compare(&pads, n0);
        if !mismatched.is_empty() {
            let report = crate::tools::schematic_sync::Report { in_sync: Some(false), mismatched, note: None };
            let actions = crate::tools::schematic_sync::plan_resync(&board, &report, &crate::tools::route_log::read(&board), &sha);
            let mut sync = report.json();
            sync["actions"] = json!(actions);
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::InvalidArgument { field: "board".into(), reason: "the schematic and the board disagree".into() },
                serde_json::to_string(&json!({"refused": format!("the schematic and the board disagree on {} pad(s); nothing changed. {}", report.mismatched.len(), crate::tools::schematic_sync::headline(&actions).unwrap_or_default()), "schematic_sync": sync}))?,
            ));
        }
    }
    let plan = match schematic::plan(&sch_text, &changes, &before) {
        Ok(p) => p,
        Err(e) => return Ok(failed(format!("schematic: {e}; nothing changed"))),
    };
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
    // Every checkpoint carries the schematic beside the board (review H1).
    let with_schematic = sch_path == crate::tools::board_history::checkpoint_schematic_path(&board);
    // Review Low 9: no checkpoint, no apply.
    let checkpoint = match crate::tools::board_history::write_checkpoint(&board, &content, "before-pin-swap", source) {
        Ok(id) => Some(id),
        Err(e) => return Ok(failed(format!("the checkpoint before the swap could not be written ({e:#}); nothing changed"))),
    };
    // 1. The schematic.
    if let Err(e) = konnect_sexp::writer::write_atomic_if_unchanged(&sch_path, &sch_text, &plan.new_content) {
        // Review E-L1: nothing changed, so the checkpoint goes too (as on
        // every later refusal, review Low 10).
        if let Some(id) = &checkpoint {
            crate::tools::board_history::discard_checkpoint(&board, id);
        }
        return Ok(failed(format!("the schematic could not be written ({e}); nothing changed")));
    }
    let restore_sch = || konnect_sexp::writer::write_atomic_if_unchanged(&sch_path, &plan.new_content, &sch_text).map_err(|e| e.to_string());
    // A refusal after the checkpoint: nothing changed once the schematic is
    // back, so the checkpoint goes too (review Low 10).
    let give_up = |why: String| -> CallToolResult {
        let restored = restore_sch();
        if restored.is_ok() {
            if let Some(id) = &checkpoint {
                crate::tools::board_history::discard_checkpoint(&board, id);
            }
        }
        failed(format!("{why}; schematic restored: {restored:?}; the board was not touched"))
    };
    let keys: Vec<PadKey> = changes.keys().cloned().collect();
    let readback = schematic::read_back(&plan.new_content, &keys);
    let expected: BTreeMap<PadKey, Option<String>> = changes.clone();
    if readback.as_ref().ok() != Some(&expected) {
        return Ok(give_up(format!("the schematic read-back does not match the plan ({readback:?})")));
    }
    // 2. KiCad's netlist of the edited schematic: every pin keeps its net
    // except the changed ones (no merge, no split anywhere on the sheet),
    // and it names the board nets.
    let mut edit = board::BoardEdit { pads: BTreeMap::new(), rip: rip_ids.clone() };
    let netlist_check = match &netlist_before {
        Some(n0) => {
            let n1 = match crate::tools::schematic_sync::netlist(&cli, &sch_path).await {
                Ok(n) => n,
                Err(e) => return Ok(give_up(format!("{e} for the edited schematic"))),
            };
            let mut wrong = unplanned_netlist_changes(n0, &n1, &changes);
            if !wrong.is_empty() {
                let n = wrong.len();
                wrong.truncate(10);
                return Ok(give_up(format!(
                    "KiCad's netlist of the edited schematic changes {n} pin(s) the plan does not (a label or junction on a new stub merges nets, or a net split): {}",
                    wrong.join("; ")
                )));
            }
            for k in changes.keys() {
                if let Some(g) = n1.get(k) {
                    edit.pads.insert(k.clone(), g.clone());
                }
            }
            "KiCad's netlist export of the edited schematic: every changed pin has its planned net, and every other pin kept its net (no merge, no split)"
        }
        None => {
            for (k, n) in &changes {
                edit.pads.insert(k.clone(), n.clone().unwrap_or_else(|| placeholder(k)));
            }
            "NOT CHECKED BY KICAD: kicad-cli was not found, so only Konnect's own read-back of the changed pins' labels was done (a merge elsewhere on the sheet would not be seen); free pins take KiCad's unconnected-(REF-PIN-PadN) name"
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
            return Ok(LiveOutcome { checkpoint: checkpoint_for_ipc, committed: Some(false), after_sha: None, error: Some("the live board changed since the plan; nothing written to it".into()) });
        }
        let checkpoint = checkpoint_for_ipc;
        match board::apply_live(client, document.clone(), &edit_for_ipc) {
            Ok(()) => {
                let after = client.save_document_to_string_in(document).ok().map(|t| crate::tools::route_log::sha256_hex(&t));
                Ok(LiveOutcome { checkpoint, committed: Some(true), after_sha: after, error: None })
            }
            Err(e) => {
                // A failure before the commit changed nothing; after it (the
                // read-back), the board holds the swap.
                let now = client.save_document_to_string_in(document).ok().map(|t| crate::tools::route_log::sha256_hex(&t));
                let committed = now.as_deref().map(|s| s != planned_sha);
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
                    Err(e) => return LiveOutcome { checkpoint: checkpoint.clone(), committed: Some(false), after_sha: None, error: Some(format!("read the board: {e}")) },
                };
                if crate::tools::route_log::sha256_hex(&text) != sha {
                    return LiveOutcome { checkpoint: checkpoint.clone(), committed: Some(false), after_sha: None, error: Some("the board file changed since the plan".into()) };
                }
                let checkpoint = checkpoint.clone();
                let new = match board::edit_text(&text, &edit) {
                    Ok(n) => n,
                    Err(e) => return LiveOutcome { checkpoint, committed: Some(false), after_sha: None, error: Some(format!("{e:#}")) },
                };
                if let Err(e) = konnect_sexp::writer::write_atomic_if_unchanged(&board, &text, &new) {
                    return LiveOutcome { checkpoint, committed: Some(false), after_sha: None, error: Some(format!("write the board: {e}")) };
                }
                let back = konnect_sexp::writer::read_consistent(&board).map_err(|e| anyhow::anyhow!("{e}")).and_then(|t| board::check_text(&t, &edit).map(|_| t));
                match back {
                    Ok(t) => LiveOutcome { checkpoint, committed: Some(true), after_sha: Some(crate::tools::route_log::sha256_hex(&t)), error: None },
                    Err(e) => {
                        // Put the old bytes back.
                        let undo = konnect_sexp::writer::write_atomic_if_unchanged(&board, &new, &text);
                        LiveOutcome { checkpoint, committed: Some(undo.is_err()), after_sha: None, error: Some(format!("{e:#}; old board restored: {}", undo.is_ok())) }
                    }
                }
            })();
            let _ = reason;
            ("file: the saved board was edited (KiCad does not hold it)", o)
        }
        crate::tools::pcb_board::BoardWrite::Refused(result) => {
            let text = result.content.iter().find_map(|c| match c {
                crate::mcp::protocol::ToolContent::Text { text } => Some(text.clone()),
                _ => None,
            }).unwrap_or_default();
            // Final check N6: a typed refusal (editor_not_ready with its
            // retry hint, a lock, needs_action) keeps its kind; the
            // schematic goes back and the message says so.
            if let Ok(mut body) = serde_json::from_str::<serde_json::Value>(&text) {
                if body.get("error").is_some() && body["message"].is_string() {
                    let undone = give_up(String::new());
                    let undone_text = undone.content.iter().find_map(|c| match c {
                        crate::mcp::protocol::ToolContent::Text { text } => serde_json::from_str::<serde_json::Value>(text).ok().and_then(|b| b["message"].as_str().map(str::to_string)),
                        _ => None,
                    }).unwrap_or_default();
                    body["message"] = json!(format!("apply_pin_swaps: the board write was refused: {}{undone_text}", body["message"].as_str().unwrap_or("")));
                    return Ok(CallToolResult { content: vec![crate::mcp::protocol::ToolContent::Text { text: body.to_string() }], is_error: true });
                }
            }
            return Ok(give_up(format!("the board write was refused ({text})")));
        }
    };
    if let Some(error) = outcome.error {
        if outcome.committed == Some(false) {
            return Ok(give_up(format!("the board side failed: {error}")));
        }
        let sch_restored = restore_sch();
        let state = if outcome.committed == Some(true) { "the board held part of the swap" } else { "the board's state after the commit is unknown (KiCad could not be read)" };
        // Review F-COMMIT1 / round 2a L1: the typed outcome, so the
        // not-ready normaliser never calls this "nothing was done".
        let mut commit = if outcome.committed == Some(true) { konnect_ipc::CommitOutcome::Committed } else { konnect_ipc::CommitOutcome::Unknown };
        let board_restored = match &outcome.checkpoint {
            Some(id) => {
                let r = crate::tools::board_history::restore_for_recovery(ctx, &board, id).await;
                if r.restored {
                    commit = konnect_ipc::CommitOutcome::NotCommitted;
                    format!("{state}; restore_checkpoint '{id}' (board and schematic): {}", r.summary)
                } else {
                    format!("{state}; restoring checkpoint '{id}' failed ({}): call restore_checkpoint '{id}' once KiCad answers, before anything else", r.summary)
                }
            }
            None => format!("{state} and no checkpoint was taken: check it with check_routability"),
        };
        return Ok(crate::tools::commit_outcome::with_outcome(failed(format!("the board side failed: {error}. Schematic restored: {sch_restored:?}; {board_restored}")), commit));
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
        left: {
            // Pass 32 (#8): the pads each net was moved off.
            let mut left: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (k, new) in &changes {
                if let Some(old) = before.get(k).cloned().flatten().filter(|old| Some(old) != new.as_ref()) {
                    left.entry(old).or_default().push(pad_name(k));
                }
            }
            left
        },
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
        (Some(id), true) => format!("restore_checkpoint '{id}' puts the board and the schematic back together. Ctrl-Z in KiCad undoes the board only and leaves the schematic swapped (check_routability then reports the mismatch and the step that resyncs)"),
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
            // Review Low 10: the next swap's apply_args stay in the
            // pre-check itself; here only whether one exists.
            "needs_action": c["needs_action"].as_array().map(|a| a.iter().map(|x| {
                let mut x = x.clone();
                if let Some(p) = x.get("pin_swap").cloned() {
                    x["pin_swap"] = json!({"available": p["available"], "recommended": p["recommended"], "decision": p["decision"].as_str().or(p["why"].as_str())});
                }
                x
            }).collect::<Vec<_>>()),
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
