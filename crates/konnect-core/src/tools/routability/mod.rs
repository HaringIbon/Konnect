//! `check_routability` (Pass 23): a pre-check (it never changes the board;
//! it writes only its route log, `tools::route_log`) that says, before a
//! ten-minute autoroute, whether a placement is `doomed`, `tight` or `fine`,
//! with the numbers, places and nets behind each reason.
//!
//! The metrics, each in its own module so later tools can call them:
//! 1. [`crossings`]: airwire crossings, a DSatur layer estimate and a via
//!    estimate. Can only make a board `tight`.
//! 2. [`escape`]: pin-escape capacity per IC side (Wang's channel capacity,
//!    UG1099's row rule). `doomed` when the escape needs more signal layers
//!    than the board has.
//! 3. [`capacity`]: section-crossing cuts across the whole board (a
//!    necessary condition, so a failing full-board cut is a proof of doom),
//!    cuts through the channels between parts, and a RUDY congestion grid.
//! 4. [`capacity::density`]: Holden's wiring demand over substrate capacity.
//!
//! Airwires come from KiCad itself when possible: an offline `kicad-cli pcb
//! drc` (zones refilled) reports every missing connection with both items,
//! which already accounts for partial routing and pours. Without kicad-cli
//! the fallback is KiCad's own construction: a minimum spanning tree per net
//! over its copper, with existing copper joined at zero weight
//! (`kicad-10-0-8-ratsnest-data`, `RN_NET::kruskalMST`).

pub(crate) mod capacity;
pub(crate) mod crossings;
pub(crate) mod escape;
pub(crate) mod geom;
pub(crate) mod ladder;
pub(crate) mod lone;
#[cfg(test)]
mod tests;

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::fanout::{copper_pads, BoardOutline, CopperPad};
use crate::tools::{get_path, with_board_ipc_classified, ToolContext, ToolDef};
use capacity::{Board, Obstacle, PartBox, Rules};
use crossings::{Airwire, AirwireEnd, EndLayers, TrackSeg};
use escape::{round3, Package, PackagePad};
use geom::{Pt, Raster, Shape};
use konnect_sexp::parser::SexpNode;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Layout efficiency used when the caller gives none. Holden
/// (`holden-tt26-density-equation`) defines the factor but its table of
/// typical values is an image not in the doc DB. `holden-tt42-density-equations`
/// recommends a regression on your own boards to normalise the wiring-demand
/// model; the same idea is applied here to E, which has no other source. Calibrated (Pass 23, FORK_CHANGES.md):
/// routed signal length over raw capacity (free area / pitch) on the
/// benchmark boards was 0.126 for the densest completed one (`stm32_demo`),
/// 0.109 / 0.072 for the nearly complete module and Ethernet boards and
/// 0.026 / 0.008 for the easy PoC boards; E is the densest completed board,
/// rounded up. U > 1 therefore means "denser than any board routed so far".
pub(crate) const DEFAULT_LAYOUT_EFFICIENCY: f64 = 0.13;
const CUT_STEP_MM: f64 = 0.5;
const CHANNEL_MAX_GAP_MM: f64 = 3.0;
const MIN_ESCAPE_PADS: usize = 8;
/// Pass 35: whole-board resamples (`order_seed` 1, 2, …) offered from one
/// start state before `tiebreak_exhausted`.
///
/// Measured (`reviews/pass35-report.md`, live runs 2026-12-03 from the
/// before-autoroute checkpoints, Freerouting 2.3.0, `max_passes` 40, import
/// `per_net`, open nets judged by KiCad's DRC): on the Ethernet board the
/// canonical job left /PROBE_RST and /PROBE_SWDIO open; seeds 1–10
/// completed every net in 4 of 10 (seeds 2, 4, 5, 7) and closed both probe
/// nets in 6 of 10. On the module the canonical job completed; seeds 1–10
/// completed in 7 of 10 (one other net open in the rest).
///
/// Rule: independent samples with per-sample success p all fail with
/// probability (1-p)^K (the fixed-cutoff restart argument of Luby,
/// Sinclair and Zuckerman 1993, as cited by
/// `arxiv-1212-4287-las-vegas-parallel-speedup` and
/// `arxiv-2304-11017-universal-restarts`). With the harder board's
/// p = 0.4, K = ceil(ln 0.05 / ln 0.6) = 6 gives a 95 % chance that one
/// sample completes (0.6^6 = 4.7 %). A judgement on two boards and ten
/// samples each (an open question in the report): 4/10 is a wide estimate.
pub(crate) const RESAMPLE_CAP: usize = 6;

// ─── Thresholds ─────────────────────────────────────────────────────────────

/// Every threshold the verdict uses, with where it comes from.
pub(crate) struct Threshold {
    pub id: &'static str,
    pub rule: &'static str,
    pub level: &'static str,
    pub value: f64,
    pub kind: &'static str,
    pub source: &'static str,
}

pub(crate) const THRESHOLDS: &[Threshold] = &[
    Threshold { id: "escape.layers", rule: "a true lower bound on the escape's signal layers, at the fab minimum, exceeds the board's: the interior signals cannot all cross the pad ring (Wang's C per gap, corner gaps included, on the pads' layer; every other layer taken as free)", level: "doomed", value: 0.0, kind: "sourced", source: "a geometric necessary condition; per-gap capacity from wang-iccad06-escape-layer-minimization" },
    Threshold { id: "escape.row_rule", rule: "the escape estimate (UG1099's outermost-row rule for grids, channel assignment for perimeter parts) needs more signal layers than the board has, at the fab minimum", level: "tight", value: 0.0, kind: "judgement", source: "xilinx-ug1099-bga-design-rules (Eq. 2-1 is 'a quick way to estimate the number of routing layers'; the row rule assumes every ring needs its own channels, so one deep pad decides it); Tier 2 review H4: not a proof" },
    Threshold { id: "cut.lower_bound", rule: "nets that must cross a full-board cut need more lanes than it has even with fab-minimum traces", level: "doomed", value: 1.0, kind: "sourced", source: "a geometric necessary condition (every route between the two sides crosses the line, so the line's free lanes at the fab minimum bound the crossings); the section-crossing approach is named in holden-tt42-density-equations" },
    Threshold { id: "cut.neck_down", rule: "nets that must cross a full-board cut fit its lanes only with traces necked to the fab minimum", level: "tight", value: 1.0, kind: "judgement", source: "Konnect judgement (Tier 2 review M1): the class width is a choice, the fab minimum is the limit" },
    Threshold { id: "density.beyond_calibration", rule: "U = Wd / Wc above 1: denser than the densest board routed so far (E is a one-board fit, so this is not a proof)", level: "tight", value: 1.0, kind: "judgement", source: "Konnect judgement; the Wd > Wc condition is holden-tt26-density-equation's, E is calibrated (FORK_CHANGES Pass 23)" },
    Threshold { id: "density.u_tight", rule: "U above 1/1.2 (less than about 20 % spare)", level: "tight", value: 0.833, kind: "judgement", source: "Konnect judgement after holden-tt26-density-equation, which says both 'about 20 % is a good target, especially if autorouting' (U <= 0.83) and 'Try achieving a layout performance of from 1.05 to 1.15' (U about 0.87-0.95); the stricter reading is used" },
    Threshold { id: "crossings.layers", rule: "DSatur colours of the crossing graph exceed the signal layers by more than this", level: "tight", value: 1.0, kind: "judgement", source: "Konnect judgement, calibrated: the PoC mcu_board needs 3 colours on 2 layers and Freerouting completes it" },
    Threshold { id: "crossings.k_over_e", rule: "crossings per airwire", level: "tight", value: 0.3, kind: "judgement", source: "Konnect judgement" },
    Threshold { id: "crossings.vias", rule: "via estimate per airwire", level: "tight", value: 1.0, kind: "judgement", source: "Konnect judgement (2 vias per hop)" },
    Threshold { id: "crossings.blocked_everywhere", rule: "open airwires whose straight line crosses other nets' existing copper on every routing layer", level: "tight", value: 0.0, kind: "judgement", source: "Konnect judgement (Tier 2 review H3: on the module board the two such airwires, /NRF_TX and /SWDIO, failed three grouped Freerouting retries); not calibrated: the 16 calibration runs were on ripped boards" },
    Threshold { id: "planes.split_or_unfilled", rule: "a solid plane in pieces that no drop or track joins, or with no fill in the file: the export leaves its net to the plane, so no autoroute joins the pieces", level: "tight", value: 0.0, kind: "judgement", source: "Konnect judgement (Pass 26 review H-A): a fact about the board, not an estimate" },
    Threshold { id: "planes.unexplained_airwires", rule: "KiCad airwires on nets left to their planes that no open plane pad explains (a via in a void, plane pieces)", level: "tight", value: 0.0, kind: "judgement", source: "Konnect judgement (Pass 26 review H-A): KiCad's DRC ratsnest is the reference" },
    Threshold { id: "planes.rule_failing_pads", rule: "plane pads joined to their plane against the own-via rule (a daisy chain, a long stub, a forbidden shared via)", level: "tight", value: 0.0, kind: "judgement", source: "the user's own-via rule; xilinx-ug483-7series-pcb p.30; Pass 27 (re-review N5)" },
    Threshold { id: "planes.unconnected_pads", rule: "pads of nets left to their planes with no way down: the export does not route them, so no autoroute connects them", level: "tight", value: 0.0, kind: "judgement", source: "Konnect judgement (Tier 2 review H1/H2); the own-via rule: xilinx-ug483-7series-pcb p.30, learnemc-decoupling-widely-spaced-planes" },
    Threshold { id: "escape.ambiguous_layers", rule: "the escape fits only if inner layers typed signal but poured over half the board are routed on", level: "tight", value: 0.0, kind: "judgement", source: "Konnect judgement: doom proofs read such a layer as routable, advisory metrics as a plane" },
    Threshold { id: "escape.neck_down", rule: "the escape fits the board's signal layers only with traces necked to the fab minimum in the breakout", level: "tight", value: 0.0, kind: "judgement", source: "Konnect judgement; neck-down in the breakout is allowed by xilinx-ug1099-bga-design-rules" },
    Threshold { id: "escape.channel", rule: "interior nets over a side's channel capacity", level: "tight", value: 0.8, kind: "judgement", source: "Konnect judgement" },
    Threshold { id: "escape.fanout_pitch", rule: "neighbouring pads that both need a trace closer than the fab-minimum track pitch (narrower than the class pitch is reported as needs_neck_down only: necking down in the breakout is allowed, xilinx-ug1099-bga-design-rules)", level: "tight", value: 1.0, kind: "judgement", source: "Konnect judgement, from Wang's C formula" },
    Threshold { id: "cut.utilization", rule: "airwire demand over a full-board cut's capacity", level: "tight", value: 0.8, kind: "judgement", source: "Konnect judgement" },
    Threshold { id: "congestion.overflow", rule: "share of grid cells whose RUDY demand exceeds supply", level: "tight", value: 0.05, kind: "judgement", source: "Konnect judgement; overflow as defined by circuitnet-routability-features, supply per lou-ispd2001-probabilistic-congestion-slides" },
];

fn threshold(id: &str) -> &'static Threshold {
    THRESHOLDS.iter().find(|t| t.id == id).expect("threshold id")
}

fn threshold_json(t: &Threshold) -> Value {
    json!({ "id": t.id, "rule": t.rule, "level": t.level, "value": t.value, "kind": t.kind, "source": t.source })
}

// ─── Tool ───────────────────────────────────────────────────────────────────

pub fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "check_routability",
        "Routability pre-check before autorouting (seconds instead of a 10-minute route). It \
         never changes the board; it writes only its route log, \
         <board dir>/.konnect/route-log/<board>.json (git-ignored by its own .gitignore), \
         where rip_up_nets and apply_specctra_ses record what they ripped and routed, so the \
         next pre-check knows the last rip-up round (rip_up_state.source). Verdict 'doomed' | 'tight' | 'fine' with needs_action first (plane pads to fan \
         out, nets to rip up, each with the tool), then reasons, each naming the threshold and \
         whether it is sourced or a judgement, plus the numbers, coordinates and nets behind \
         it: airwire crossings (DSatur layer and via estimate, worst net pairs, airwires \
         blocked by existing copper on every layer with the blocking nets as rip-up \
         candidates, rotation what-ifs), pin-escape capacity per IC side (Wang channel \
         capacity, UG1099 row rule as an estimate), full-board section cuts and cuts through \
         the gaps between parts, a RUDY congestion grid, Holden's wiring density U = Wd/Wc \
         and pin density. 'doomed' only on true lower bounds at the fab minimum (a full-board \
         cut, or interior pins that cannot cross the pad ring); estimates and class-width \
         limits give 'tight'. Airwires are KiCad's own (offline kicad-cli DRC, zones refilled, \
         existing copper counted); without kicad-cli a per-net minimum spanning tree. Plane \
         nets the export leaves to their planes are not demand (the rule fanout_to_plane and \
         export_specctra_dsn share); plane nets the export keeps in the job are. Rules per net: \
         net class (assignments, patterns) with .kicad_dru width minimums. 'nets' / \
         'net_classes' pre-check one routing group (same meaning as export_specctra_dsn). A \
         'tight' verdict recommends a short grouped Freerouting pass as the tiebreaker \
         (tiebreak: kind 'plain', or 'neighbours' with its rip_up first; in_progress once \
         its rip-up is done). Each rung (kind, group, rip set) runs once per basis (the \
         copper and pad places of its nets, recorded where it started and by the import \
         where it ended; zone refills do not change it): it is remembered through restores, \
         unrelated edits and the ladder's own later rungs, and released, with the reason \
         (rip_up_state.ladder), when that basis changes otherwise, and it holds only on the \
         whole-board sample it ran on (on another sample only where the rest of the job is the same). \
         When nets stay open and no grouped step is left (every applicable rung ran, an undone \
         rip-up round, or 'fine') on a board that descends from a whole-board import, the tiebreak \
         is a whole-board resample, and the recommendation leads with it (hand routing is then its \
         fallback_for) (kind 'resample': restore_args, then lock_routing, export with export_args.order_seed, \
         route, import per_net; back at the start already, in_progress with the next unused seed), each seed once per start, up to 6 per start; tiebreak_exhausted \
         (with order_seeds_tried and the samples) only after that. Every net a reroute left open gets one action (route_with_neighbours, \
         lane_fenced_by_plane_vias, route_power_by_hand with width_mm, or route_by_hand with \
         its why), for the first 6 such nets and 8 airwires per check; the rest are named in \
         lone_not_shown. The board is read in a canonical order: the advice depends on \
         geometry, not on KiCad's item order or KIIDs.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                "nets": { "type": "array", "items": { "type": "string" }, "description": "Only these nets are demand (a routing group)" },
                "net_classes": { "type": "array", "items": { "type": "string" }, "description": "Every net of these classes is demand ('Default' = nets with no other class)" },
                "signal_layers": { "type": "array", "items": { "type": "string" }, "description": "Copper layers to route on (default: signal and mixed layers of the stack-up)" },
                "cell_mm": { "type": "number", "default": 1.0, "description": "Congestion grid cell size, 0.25 to 5 mm" },
                "layout_efficiency": { "type": "number", "description": "Holden's E, 0 < E <= 1 (default 0.13, calibrated on the benchmark boards: FORK_CHANGES Pass 23)" },
                "airwires": { "type": "string", "enum": ["auto", "kicad", "mst"], "default": "auto", "description": "'kicad': KiCad's DRC ratsnest only; 'mst': per-net spanning tree only; 'auto': KiCad, else the tree" },
                "verbosity": { "type": "string", "enum": ["summary", "full"], "default": "summary", "description": "summary: at most 20 pads or airwires per needs_action entry (count gives the total), escape reports only for parts with a reason, no thresholds table; full: all of them" },
                "previous_state": previous_state_schema()
            },
            "required": ["board"]
        }),
        |args, ctx| async move { with_floor_report(handle_check_routability(args, ctx).await, args) }
    )]
}

/// `nets` / `net_classes` as `export_specctra_dsn` reads them
/// (`routing_group_argument`): an empty array or a blank name is refused,
/// names are trimmed.
fn group_names(args: &Value, key: &str) -> Result<Option<Vec<String>>, CallToolResult> {
    match &args[key] {
        Value::Null => Ok(None),
        Value::Array(items) if items.is_empty() => Err(refuse(format!("'{key}' must name at least one; omit it for the whole board"))),
        Value::Array(items) => items
            .iter()
            .map(|v| match v.as_str().map(str::trim) {
                Some(name) if !name.is_empty() => Ok(name.to_string()),
                _ => Err(refuse(format!("'{key}': every entry must be a non-empty name"))),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(refuse(format!("'{key}' must be an array of names"))),
    }
}

fn refuse(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(message.into())
}

fn string_list(args: &Value, key: &str) -> Result<Option<Vec<String>>, CallToolResult> {
    match &args[key] {
        Value::Null => Ok(None),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or_else(|| refuse(format!("'{key}' must be an array of strings"))))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(refuse(format!("'{key}' must be an array of strings"))),
    }
}

pub(crate) async fn handle_check_routability(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let nets = match group_names(args, "nets") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let classes = match group_names(args, "net_classes") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let signal_layers = match string_list(args, "signal_layers") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let cell_mm = args["cell_mm"].as_f64().unwrap_or(1.0);
    if !(0.25..=5.0).contains(&cell_mm) {
        return Ok(refuse("'cell_mm' must be between 0.25 and 5"));
    }
    let efficiency = match args["layout_efficiency"].as_f64() {
        None if args["layout_efficiency"].is_null() => None,
        Some(e) if e > 0.0 && e <= 1.0 => Some(e),
        _ => return Ok(refuse("'layout_efficiency' must be a number with 0 < E <= 1")),
    };
    let verbose = match args["verbosity"].as_str().unwrap_or("summary") {
        "summary" => false,
        "full" => true,
        _ => return Ok(refuse("'verbosity' must be 'summary' or 'full'")),
    };
    let override_state = match &args["previous_state"] {
        Value::Null => None,
        Value::Object(_) => {
            let mut state = args["previous_state"].clone();
            state["source"] = json!("previous_state");
            Some(state)
        }
        _ => return Ok(refuse("'previous_state' must be the rip_up_state object a previous check_routability call returned")),
    };
    let source_mode = args["airwires"].as_str().unwrap_or("auto");
    if !matches!(source_mode, "auto" | "kicad" | "mst") {
        return Ok(refuse("'airwires' must be 'auto', 'kicad' or 'mst'"));
    }

    // Live board when KiCad has it open, else the saved file (as score_placement).
    let live = with_board_ipc_classified(ctx, &board_path, move |client, document| client.save_document_to_string_in(document)).await?;
    let (content, board_source) = match live {
        Ok(content) => (content, "ipc"),
        Err(konnect_ipc::IpcFailure::Unreachable(_)) => match read_saved(&board_path)? {
            Ok(c) => (c, "saved_file"),
            Err(r) => return Ok(r),
        },
        Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => match read_saved(&board_path)? {
            Ok(c) => (c, "saved_file"),
            Err(r) => return Ok(r),
        },
        Err(konnect_ipc::IpcFailure::Target { error, .. }) => return Ok(crate::tools::ipc_target_error_result(&error)),
        Err(konnect_ipc::IpcFailure::Rejected(message)) => return Ok(CallToolResult::error(message)),
        Err(konnect_ipc::IpcFailure::Recovered(message)) => return Ok(crate::tools::ipc_recovered_result(&message)),
        Err(konnect_ipc::IpcFailure::Uncertain(message)) => return Ok(crate::tools::ipc_uncertain_result(&message)),
    };
    // Pass 34 (N3): read in canonical order, so the advice depends on the
    // geometry only, not on KiCad's item order or KIIDs.
    let tree = crate::tools::canonical::parse_board(&content)?;
    if let Err(refusal) = crate::tools::refuse_unreadable_board(&tree) {
        return Ok(refusal);
    }
    // The rip-up memory (Pass 27 review P2): from the board's route log of
    // what rip_up_nets and apply_specctra_ses did, unless overridden.
    let board_sha = crate::tools::route_log::sha256_hex(&content);
    // Group and whole-board pre-checks are compared like with like.
    let scope = match (&nets, &classes) {
        (None, None) => "board".to_string(),
        (n, c) => {
            let sorted = |v: &Option<Vec<String>>| -> String {
                let mut v = v.clone().unwrap_or_default();
                v.sort();
                v.join(",")
            };
            format!("group:nets={};classes={}", sorted(n), sorted(c))
        }
    };
    // Pass 37: from a route-lock replay in effect, only the events since it
    // count, and its nets are routed and protected.
    let (route_events, mut replayed) = crate::tools::route_log::since_replay(crate::tools::route_log::read(&board_path), &board_sha);
    if !crate::tools::route_log::exists(&board_path) {
        if let Some(prev) = &override_state {
            replayed.extend(prev["replayed"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)));
        }
    }
    let previous = override_state.or_else(|| crate::tools::route_log::state_since_last_precheck(&route_events, &board_sha, &scope));
    let project = std::fs::read_to_string(board_path.with_extension("kicad_pro"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let _ = &project;
    let rules = NetRules::for_board(&board_path).unwrap_or_else(|| NetRules::from_project(None));
    // The intent beside the board decides plane exceptions and limits, as in
    // fanout_to_plane and check_design_intent.
    let (intent, intent_note) = match crate::tools::design_intent::intent_for_board(&board_path) {
        Ok((intent, _)) => (intent, None),
        Err(error) => (Default::default(), Some(format!("the design intent beside the board cannot be read ({error:#}); plane exceptions are not applied"))),
    };
    let mut model = BoardModel::read_with_intent(&tree, &intent);

    let group = if nets.is_some() || classes.is_some() {
        match Group::resolve(nets.unwrap_or_default(), classes.unwrap_or_default(), &model, &rules) {
            Ok(g) => Some(g),
            Err(message) => return Ok(refuse(message)),
        }
    } else {
        None
    };

    // Airwires: KiCad's own ratsnest, else the spanning tree.
    let mut fallback_reason = None;
    let mut airwires = None;
    if source_mode != "mst" {
        let cli = if ctx.config.kicad_cli.is_empty() { "kicad-cli".to_string() } else { ctx.config.kicad_cli.clone() };
        match crate::tools::pcb_routing::drc_with_project_rules(&cli, &board_path, &content, true).await {
            Ok((report, _)) => match report.unconnected_items {
                Some(items) => airwires = Some(airwires_from_drc(&items, &model)),
                None => fallback_reason = Some("kicad-cli reported no unconnected_items category".to_string()),
            },
            Err(error) => fallback_reason = Some(format!("offline kicad-cli DRC failed: {error:#}")),
        }
        if airwires.is_none() && source_mode == "kicad" {
            return Ok(refuse(format!(
                "airwires: 'kicad' needs KiCad's DRC ratsnest: {}",
                fallback_reason.unwrap_or_default()
            )));
        }
    }
    let (mut airwires, airwire_source) = match airwires {
        Some(a) => (a, "kicad_drc"),
        None => (mst_airwires(&model), "mst"),
    };
    // Pass 34 (N3): KiCad reports them in its item order; the analysis caps
    // and examples take the first N, so put them in one order first.
    canonical_airwires(&mut airwires);
    // Final check N4: without a route log, the caller's previous_state.
    let mut ladder_memory = ladder::memory(
        &route_events,
        &model,
        &board_sha,
        previous.as_ref().filter(|p| p["source"] == "previous_state"),
        &airwires.iter().map(|w| w.net.clone()).collect(),
    );
    // Pass 35: the whole-board samples this board descends from (needs the
    // route log: the start state and its checkpoint are logged there).
    ladder_memory.resample = ladder::board_resample(&route_events, &board_sha, &board_path);
    let options = Options {
        signal_layers,
        cell_mm,
        efficiency: efficiency.unwrap_or(DEFAULT_LAYOUT_EFFICIENCY),
        efficiency_given: efficiency.is_some(),
        kicad_airwires: airwire_source == "kicad_drc",
        verbose,
        previous,
        power_nets: intent.nets.iter().filter(|(_, n)| n.role == "power").map(|(k, _)| k.clone()).collect(),
        // Review M3b: locks lock_routing put on import-created copper, by
        // the imports still in effect (not undone by a restore).
        lock_routing_nets: ladder::lock_routing_nets(&route_events, &board_path, &board_sha),
        replayed: replayed.clone(),
        ladder: ladder_memory,
    };
    let mut report = match analyse(&model, &rules, &airwires, group.as_ref(), &options) {
        Ok(r) => r,
        Err(message) => return Ok(refuse(message)),
    };
    report["board_source"] = json!(board_source);
    // Pass 29 re-review (user decision): the schematic is compared with the
    // board on every call, for information; it never blocks the analysis
    // above. Pads an undone pin swap explains get a restore of just their
    // labels (resync_schematic); every other mismatch is reported with both
    // nets and the AI asks the user which side is right.
    let log = crate::tools::route_log::read(&board_path);
    let mut out_of_sync = false;
    let schematic = crate::tools::schematic_sync::schematic_of(&board_path);
    if schematic.is_file() {
        let sync = crate::tools::schematic_sync::check(ctx, &content, &schematic).await;
        let mut sync_json = sync.json();
        if sync.in_sync.is_none() {
            sync_json["note"] = json!(format!("the schematic sync check was skipped: {}", sync.note.clone().unwrap_or_default()));
        }
        if sync.in_sync == Some(false) {
            out_of_sync = true;
            let actions = crate::tools::schematic_sync::plan_resync(&board_path, &sync, &log, &board_sha);
            if let Some(list) = report["needs_action"].as_array_mut() {
                for (i, a) in actions.iter().enumerate() {
                    list.insert(i, a.clone());
                }
            }
            if let Some(head) = crate::tools::schematic_sync::headline(&actions) {
                let rec = report["recommendation"].as_str().unwrap_or("").to_string();
                report["recommendation"] = json!(format!("{head} {rec}"));
            }
        }
        report["schematic_sync"] = sync_json;
    }
    // Pass 29: when the advice is to stop ripping up or route by hand, the
    // pin-swap optimiser is the alternative: name its best verified swap.
    if !out_of_sync {
        pin_swap_alternative(&mut report, &mut model, &rules, &intent, &board_path, &board_sha);
    }
    report["rip_up_state"]["scope"] = json!(scope);
    report["rip_up_state"]["log"] = json!(crate::tools::route_log::log_path(&board_path));
    // Record this pre-check: the next one compares against it.
    let state = &report["rip_up_state"];
    let strings = |v: &Value| -> Vec<String> { v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default() };
    let event = crate::tools::route_log::Event {
        kind: "precheck".into(),
        board_sha256: Some(board_sha.clone()),
        scope: Some(scope.clone()),
        open_nets: strings(&state["open_nets"]),
        blocked_nets: strings(&state["blocked_nets"]),
        proposed: strings(&state["proposed"]),
        earlier: strings(&state["ripped"]),
        tried: strings(&state["tried"]),
        // Review M3: what that memory depends on, for the next pre-check.
        tried_basis: {
            let set = |key: &str| -> BTreeSet<String> { strings(&state[key]).into_iter().collect() };
            let tried = set("tried");
            if tried.is_empty() { BTreeMap::new() } else { tried_basis(&model, &tried, &set("open_nets"), &set("blocked_nets")) }
        },
        round: state["round"].as_u64().unwrap_or(1),
        rungs_offered: serde_json::from_value(state["rungs_offered"].clone()).unwrap_or_default(),
        rung_bases: serde_json::from_value(state["rung_bases"].clone()).unwrap_or_default(),
        rung_kept_bases: serde_json::from_value(state["rung_kept_bases"].clone()).unwrap_or_default(),
        rip_copper: serde_json::from_value(state["rip_copper"].clone()).unwrap_or_default(),
        ..Default::default()
    };
    let mut log_notes: Vec<String> = Vec::new();
    if let Err(error) = crate::tools::route_log::append(&board_path, event) {
        log_notes.push(format!("the route log could not be written ({error:#}); pass previous_state next time"));
    }
    // Review D3: skipped events and a set-aside log are said, never silent.
    log_notes.extend(crate::tools::route_log::health(&board_path));
    if !log_notes.is_empty() {
        report["rip_up_state"]["log_note"] = json!(log_notes.join(". "));
    }
    if let Value::Object(m) = &mut report["rip_up_state"] {
        m.remove("rungs_offered");
        m.remove("rung_bases");
        m.remove("rung_kept_bases");
        m.remove("rip_copper");
    }
    if let Some(note) = intent_note {
        report["intent_note"] = json!(note);
    }
    report["airwires"]["source"] = json!(airwire_source);
    if let Some(reason) = fallback_reason.filter(|_| airwire_source == "mst") {
        report["airwires"]["fallback_reason"] = json!(reason);
    }
    Ok(CallToolResult::json(&report))
}

/// The actions after which no automated routing step is left: there the
/// pin-swap optimiser is the alternative (Fable re-review: "the missing
/// alternative for N1").
const SWAP_ALTERNATIVE_FOR: [&str; 3] = ["stop_rip_up", "route_by_hand", "blocked_by_protected_or_recent_nets"];

/// Fill `pin_swap` on those actions (Pass 29): the optimiser's best swap,
/// verified with this pre-check's own analysis (spanning-tree airwires for
/// the baseline and the candidate alike), or why there is none.
fn pin_swap_alternative(report: &mut Value, model: &mut BoardModel, rules: &NetRules, intent: &crate::tools::design_intent::DesignIntent, board: &std::path::Path, sha: &str) {
    let Some(actions) = report["needs_action"].as_array() else { return };
    let targets: Vec<usize> = actions.iter().enumerate().filter(|(_, a)| a["action"].as_str().is_some_and(|n| SWAP_ALTERNATIVE_FOR.contains(&n))).map(|(i, _)| i).collect();
    if targets.is_empty() {
        return;
    }
    let advice: Value = if intent.swap_groups.is_empty() {
        json!({"available": false, "why": "the design intent declares no swap_groups; declare the interchangeable pins (set_design_intent swap_groups, each with its source) and suggest_pin_swaps can rank swaps"})
    } else {
        let project_dir = board.parent().unwrap_or(std::path::Path::new(".")).to_path_buf();
        let log = crate::tools::route_log::read(board);
        let tried = crate::tools::route_log::tried_swaps(&log, sha);
        let history = crate::tools::route_log::swap_history(&log);
        let sch = board.with_extension("kicad_sch");
        let sch_text = std::fs::read_to_string(&sch).ok();
        let crate::tools::pin_swap::Prepared { domains, names } = crate::tools::pin_swap::prepare(intent, model, &project_dir, sch_text.as_deref());
        let placeholder = |k: &crate::tools::pin_swap::PadKey| crate::tools::pin_swap::schematic::unconnected_name(k, names.get(k).map(String::as_str));
        let options = crate::tools::pin_swap::SuggestOptions { tried: &tried, allow_rip_up: true, budget: crate::tools::pin_swap::PRECHECK_VERIFIED, only: None, placeholder: &placeholder, history: &history };
        match crate::tools::pin_swap::suggest(model, rules, domains, &options) {
            Ok(s) => {
                let r = crate::tools::pin_swap::render(&s, model, board, sch_text.as_ref().map(|_| sch.as_path()), sha, &names, 1);
                let stage = crate::tools::pin_swap::stage(model, &s.baseline, sha, crate::tools::route_log::after_import(&log, sha));
                match r.best {
                    // Only a recommended swap is named (review M3), with
                    // deltas only: this response's own counts are KiCad's
                    // (review Low 8: one vias estimate per response).
                    Some(best) => json!({
                        "available": true,
                        "recommended": true,
                        "tool": "apply_pin_swaps",
                        "decision": format!(
                            "Apply it with apply_pin_swaps and apply_args: verified with this pre-check's analysis on the optimiser's model, blocked airwires {:+}, crossings {:+}, vias estimate {:+}{}.",
                            best["metrics"]["blocked_everywhere"][2].as_f64().unwrap_or(0.0),
                            best["metrics"]["crossings"][2].as_f64().unwrap_or(0.0),
                            best["metrics"]["vias_estimate"][2].as_f64().unwrap_or(0.0),
                            if best["frees"].as_array().is_some_and(|a| !a.is_empty()) { format!(", frees {}", best["frees"]) } else { String::new() }
                        ),
                        "deltas": {
                            "blocked_everywhere": best["metrics"]["blocked_everywhere"][2],
                            "crossings": best["metrics"]["crossings"][2],
                            "vias_estimate": best["metrics"]["vias_estimate"][2],
                            "airwire_length_mm": best["metrics"]["airwire_length_mm"][2],
                            "reopened_nets": best["metrics"]["reopened_nets"],
                        },
                        "frees": best["frees"],
                        "rips_up": best["rips_up"],
                        "firmware": best["firmware"],
                        "apply_args": best["apply_args"],
                        "stage": stage,
                        "tried_swaps": tried,
                        "swap_group_warnings": crate::tools::pin_swap::group_warnings(&s.domains),
                    }),
                    None => json!({
                        "available": false,
                        "why": if r.marginal.is_empty() {
                            "no swap from the swap groups is better on this pre-check's metrics: move a part, or route the blocked airwires by hand (suggest_pin_swaps gives the detail)"
                        } else {
                            "no swap is worth applying: the ones that measure better free no blocked airwire, cut crossings or vias by less than the margin, or reverse an applied swap (suggest_pin_swaps lists them as marginal, each with why)"
                        },
                        "stage": stage,
                        "tried_swaps": tried,
                        "swap_group_warnings": crate::tools::pin_swap::group_warnings(&s.domains),
                    }),
                }
            }
            Err(e) => json!({"available": false, "why": format!("the optimiser failed: {e}")}),
        }
    };
    let found = advice["available"] == true;
    for i in targets {
        report["needs_action"][i]["pin_swap"] = advice.clone();
    }
    if found {
        if let Some(text) = report["recommendation"].as_str() {
            report["recommendation"] = json!(format!("{text} Alternative to routing by hand: a pin swap the optimiser verified with this pre-check's metrics (needs_action[…].pin_swap; apply it with apply_pin_swaps and its apply_args)."));
        }
    }
}

/// The `previous_state` input: the `rip_up_state` fields (closed, so every
/// field is declared; Pass 27 review P1).
fn previous_state_schema() -> Value {
    let mut schema = json!({
                    "type": "object",
                    "description": "Optional override of the rip-up memory: the rip_up_state object a previous call returned. Normally omitted: the pre-check reads what rip_up_nets and apply_specctra_ses actually did from the board's route log (.konnect/route-log/<board stem>.json beside the board) and reports it in rip_up_state.source",
                    "properties": {
                        "source": { "type": "string" },
                        "round": { "type": "integer", "minimum": 0 },
                        "open_nets": { "type": "array", "items": { "type": "string" } },
                        "blocked_nets": { "type": "array", "items": { "type": "string" } },
                        "ripped": { "type": "array", "items": { "type": "string" } },
                        "then_route_group": { "type": "array", "items": { "type": "string" } },
                        "proposed": { "type": "array", "items": { "type": "string" } },
                        "rerouted": { "type": "boolean", "description": "Set true when you ran the advice (rip-up and/or reroute) since the call that returned this state; the reply says false. Missing is false: an unchanged echo means nothing ran" },
                        "rerouted_before_this_round": { "type": "boolean" },
                        "board_unchanged_since_last_precheck": { "type": "boolean" },
                        "log_note": { "type": "string" },
                        "stale_note": { "type": "string" },
                        "rewind_note": { "type": "string" },
                        "tried_note": { "type": "string" },
                        "tried": { "type": "array", "items": { "type": "string" } },
                        "tried_swaps": { "type": "array", "items": { "type": "string" } },
                        "ripped_since": { "type": "array", "items": { "type": "string" } },
                        "ladder": { "type": "object", "description": "Read only when the board has no route log (it cannot be written): tried (with bases) is kept, and offered counts as run only with rerouted: true (set it when you ran that tiebreak; an unchanged echo means nothing ran) and when its nets are still open. offered_not_run and released are reported, not read.", "properties": {
                            "tried": { "type": "array", "items": { "type": "object", "properties": { "kind": { "type": "string" }, "nets": { "type": "array", "items": { "type": "string" } }, "rip": { "type": "array", "items": { "type": "string" } }, "order_seed": { "type": "integer", "minimum": 0, "description": "Pass 35: the job's order_seed (0: the canonical job)." }, "bases": { "type": "array", "items": { "type": "string" } } } } },
                            "offered": { "type": "array", "items": { "type": "object", "properties": { "kind": { "type": "string" }, "nets": { "type": "array", "items": { "type": "string" } }, "rip": { "type": "array", "items": { "type": "string" } }, "order_seed": { "type": "integer", "minimum": 0, "description": "Pass 35: the job's order_seed (0: the canonical job)." }, "basis": { "type": "string" } } } },
                            "offered_not_run": { "type": "array", "items": { "type": "object", "properties": { "kind": { "type": "string" }, "nets": { "type": "array", "items": { "type": "string" } }, "rip": { "type": "array", "items": { "type": "string" } }, "order_seed": { "type": "integer", "minimum": 0, "description": "Pass 35: the job's order_seed (0: the canonical job)." }, "in_progress": { "type": "boolean" } } } },
                            "released": { "type": "array", "items": { "type": "string" } }
                        } },
                        "scope": { "type": "string" },
                        "log": { "type": "string" },
                        "calls_since": { "type": "array", "items": { "type": "object", "properties": { "call": { "type": "string" }, "undo_entries": { "type": ["integer", "null"] }, "last_entry": { "type": ["string", "null"] }, "checkpoint": { "type": ["string", "null"] } } } }
                    }
                });
    // Pass 37 (kept outside the macro: its recursion limit).
    schema["properties"]["replayed"] = json!({ "type": "array", "items": { "type": "string" }, "description": "Pass 37: nets a route-lock replay wrote (read only when the board has no route log): routed and protected, never ripped" });
    schema
}

fn read_saved(board: &std::path::Path) -> anyhow::Result<Result<String, CallToolResult>> {
    match konnect_sexp::writer::read_consistent(board) {
        Ok(content) => Ok(Ok(content)),
        Err(error) if !board.exists() => {
            let _ = error;
            Ok(Err(CallToolResult::error_kind(
                crate::mcp::error::ToolErrorKind::FileNotFound { path: board.display().to_string() },
                format!("Board file not found: {}", board.display()),
            )))
        }
        Err(error) => Err(error.into()),
    }
}

// ─── Board model ────────────────────────────────────────────────────────────

/// The one per-net rule resolver (Pass 26, Tier 2 review M3), shared by
/// `check_routability`, `fanout_to_plane`, `route_path` and the Specctra
/// export: the net's class (`netclass_assignments` first, then
/// `netclass_patterns`, else `Default`, as KiCad applies them), its width
/// raised to any `.kicad_dru` `track_width` minimum that names the net
/// (`A.NetName == '…'`, the form `apply_design_intent` writes; layer-limited
/// rules count too, the wider wins), and the project's minimums. The DRC
/// gates run KiCad's DRC with the same `.kicad_dru`, so a width taken from
/// here passes them.
#[derive(Debug, Clone)]
pub(crate) struct NetRules {
    classes: BTreeMap<String, (f64, f64)>,
    /// Class via diameter and drill, when the project gives them.
    vias: BTreeMap<String, (f64, f64)>,
    /// `.kicad_dru` track-width minimums per net: (mm, rule name).
    dru_width: BTreeMap<String, (f64, String)>,
    /// The same per net class (`A.NetClass == '…'`).
    dru_class_width: BTreeMap<String, (f64, String)>,
    /// `.kicad_dru` clearance minimums per net (`A.NetName` or `B.NetName`)
    /// and per class (Pass 26 review, Low 8).
    dru_clearance: BTreeMap<String, f64>,
    dru_class_clearance: BTreeMap<String, f64>,
    /// Review H-L2: the largest board-wide copper spacing floor a track
    /// meets (a `physical_clearance` or `clearance` minimum of a rule that
    /// names no net or class and may apply to a track), with its rule name.
    /// The fab rules put their spacing floors here (`fab: jlcpcb track to
    /// pad` 0.2 mm); KiCad holds every track to them beside the class
    /// clearance, so planning at a smaller class clearance is refused.
    dru_floor: Option<(f64, String)>,
    /// Review R3-M2: spacing rules that name no net but were not read as a
    /// floor (a class, region, layer, zone, graphic, pair or other condition
    /// the reader does not take as every track pair): (rule, mm, why).
    floor_not_applied: Vec<(String, f64, String)>,
    /// Review R3-M2: the caller declined the floor (design intent
    /// `clearance_floor: "class"`): planning at class clearance, the DRC and
    /// fab gates are the backstop.
    floor_declined: bool,
    /// `netclass_assignments`: an explicit net → class map, which KiCad
    /// applies before the patterns.
    assignments: BTreeMap<String, String>,
    patterns: Vec<(String, String)>,
    pub fab_w: f64,
    pub fab_s: f64,
    pub edge_clearance: f64,
}

impl NetRules {
    pub(crate) fn from_project(project: Option<&Value>) -> Self {
        let null = Value::Null;
        let settings = project.map(|p| &p["net_settings"]).unwrap_or(&null);
        let mut classes = BTreeMap::new();
        let mut vias = BTreeMap::new();
        let default = settings["classes"]
            .as_array()
            .and_then(|cs| cs.iter().find(|c| c["name"] == "Default"))
            .map(|c| (c["track_width"].as_f64().unwrap_or(0.2), c["clearance"].as_f64().unwrap_or(0.2)))
            .unwrap_or((0.2, 0.2));
        for class in settings["classes"].as_array().into_iter().flatten() {
            if let Some(name) = class["name"].as_str() {
                classes.insert(
                    name.to_string(),
                    (class["track_width"].as_f64().unwrap_or(default.0), class["clearance"].as_f64().unwrap_or(default.1)),
                );
                if let (Some(d), Some(h)) = (class["via_diameter"].as_f64(), class["via_drill"].as_f64()) {
                    vias.insert(name.to_string(), (d, h));
                }
            }
        }
        classes.entry("Default".to_string()).or_insert(default);
        let patterns = settings["netclass_patterns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p["pattern"].as_str()?.to_string(), p["netclass"].as_str()?.to_string())))
            .collect();
        let assignments = settings["netclass_assignments"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(net, class)| {
                let class = class.as_str().or_else(|| class.as_array().and_then(|a| a.first()).and_then(Value::as_str))?;
                Some((net.clone(), class.to_string()))
            })
            .collect();
        let design = project.map(|p| &p["board"]["design_settings"]["rules"]).unwrap_or(&null);
        Self {
            fab_w: design["min_track_width"].as_f64().unwrap_or(default.0).min(default.0),
            fab_s: design["min_clearance"].as_f64().unwrap_or(default.1).min(default.1),
            edge_clearance: design["min_copper_edge_clearance"].as_f64().unwrap_or(0.0),
            classes,
            vias,
            dru_width: BTreeMap::new(),
            dru_class_width: BTreeMap::new(),
            dru_clearance: BTreeMap::new(),
            dru_class_clearance: BTreeMap::new(),
            dru_floor: None,
            floor_not_applied: Vec::new(),
            floor_declined: false,
            assignments,
            patterns,
        }
    }

    /// The project beside `board` and its `.kicad_dru`. Without a readable
    /// project, KiCad's own default class (0.2 mm track and clearance, 0.6/0.3
    /// via: docs/KICAD_NETCLASS_DEFAULTS.md), with the `.kicad_dru` still
    /// applied: the pre-check, the fan-out and the export read the same
    /// rules either way (review Low 8).
    pub(crate) fn for_board(board: &std::path::Path) -> Option<Self> {
        let project = std::fs::read_to_string(board.with_extension("kicad_pro")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let mut rules = Self::from_project(project.as_ref());
        rules.vias.entry("Default".to_string()).or_insert((0.6, 0.3));
        let mut rules = match std::fs::read_to_string(board.with_extension("kicad_dru")) {
            Ok(dru) => rules.with_dru(&dru),
            Err(_) => rules,
        };
        // Review R3-M2: the caller's recorded choice (set_design_intent
        // clearance_floor). An unreadable intent keeps the floor (the tools
        // that need the intent refuse on their own).
        if crate::tools::design_intent::intent_for_board(board).is_ok_and(|(intent, _)| intent.clearance_floor.as_deref() == Some("class")) {
            rules.floor_declined = true;
        }
        Some(rules)
    }

    /// Review R3-M2: plan at class clearance (the caller declined the floor).
    #[cfg(test)]
    pub(crate) fn declining_floor(mut self) -> Self {
        self.floor_declined = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn dru_width_for_tests(&self, net: &str) -> Option<f64> {
        self.dru_width.get(net).map(|(w, _)| *w)
    }

    /// Add the `.kicad_dru` track-width minimums that name nets.
    pub(crate) fn with_dru(mut self, dru: &str) -> Self {
        // Review 2c-L3: the one `.kicad_dru` reader (comment lines dropped,
        // every unit KiCad takes).
        let Some(tree) = crate::tools::kicad_dru::parse(dru) else { return self };
        let mm = crate::tools::kicad_dru::length_mm;
        let names = crate::tools::kicad_dru::condition_names;
        for rule in tree.find_all("rule") {
            let name = rule.get(1).and_then(SexpNode::as_str).unwrap_or("").to_string();
            let min_of = |kind: &str| {
                rule.find_all("constraint")
                    .into_iter()
                    .filter(|c| c.get(1).and_then(SexpNode::as_str) == Some(kind))
                    .filter_map(|c| c.find("min").and_then(|m| m.get(1)).and_then(SexpNode::as_str).and_then(mm))
                    .fold(None, |a: Option<f64>, w| Some(a.map_or(w, |a| a.max(w))))
            };
            let condition = rule.find("condition").and_then(|c| c.get(1)).and_then(SexpNode::as_str);
            // Review H-L2 / R3-M2: a board-wide spacing floor. Only a rule
            // that holds every track pair it names on every copper layer: no
            // layer clause, and no condition or one of item types alone
            // (track, pad, via; a track in the pair) and `A.Net != B.Net`.
            // Any other spacing rule that names no net or class is listed as
            // not applied, with why (planning then does not follow it; the
            // DRC gates do).
            let spacing = ["physical_clearance", "clearance"].iter().filter_map(|k| min_of(k)).fold(None, |a: Option<f64>, v| Some(a.map_or(v, |a| a.max(v))));
            let names_nets = condition.is_some_and(|c| !names(c, "NetName", &["A", "B"]).is_empty() || !names(c, "NetClass", &["A", "B"]).is_empty());
            if let (Some(v), false) = (spacing, names_nets) {
                let why = if rule.find("layer").is_some() { Some("it is limited to a layer".to_string()) } else { condition.and_then(|c| floor_condition_refusal(c)) };
                match why {
                    None => {
                        if self.dru_floor.as_ref().is_none_or(|(f, _)| v > *f) {
                            self.dru_floor = Some((v, name.clone()));
                        }
                    }
                    Some(why) => self.floor_not_applied.push((name.clone(), v, why)),
                }
            }
            let Some(condition) = condition else { continue };
            if condition.contains("!=") {
                continue;
            }
            // A track width is the track's own (A); a clearance names either item.
            if let Some(width) = min_of("track_width") {
                for net in names(condition, "NetName", &["A"]) {
                    let e = self.dru_width.entry(net).or_insert((0.0, String::new()));
                    if width > e.0 {
                        *e = (width, name.clone());
                    }
                }
                for class in names(condition, "NetClass", &["A"]) {
                    let e = self.dru_class_width.entry(class).or_insert((0.0, String::new()));
                    if width > e.0 {
                        *e = (width, name.clone());
                    }
                }
            }
            if let Some(clearance) = min_of("clearance") {
                for net in names(condition, "NetName", &["A", "B"]) {
                    let e = self.dru_clearance.entry(net).or_insert(0.0);
                    *e = e.max(clearance);
                }
                for class in names(condition, "NetClass", &["A", "B"]) {
                    let e = self.dru_class_clearance.entry(class).or_insert(0.0);
                    *e = e.max(clearance);
                }
            }
        }
        self
    }

    /// Track width and clearance of the net's class alone (no `.kicad_dru`).
    pub(crate) fn class_rule(&self, net: &str) -> (f64, f64) {
        self.classes[&self.class_of(net)]
    }

    /// The `.kicad_dru` width minimum that names the net, when wider than its
    /// class: (mm, rule name).
    pub(crate) fn dru_width(&self, net: &str) -> Option<(f64, &str)> {
        let by_net = self.dru_width.get(net);
        let by_class = self.dru_class_width.get(&self.class_of(net));
        let best = match (by_net, by_class) {
            (Some(a), Some(b)) => Some(if a.0 >= b.0 { a } else { b }),
            (a, b) => a.or(b),
        };
        best.filter(|(w, _)| *w > self.class_rule(net).0 + 1e-9).map(|(w, n)| (*w, n.as_str()))
    }

    /// The net's class via diameter and drill, else `Default`'s.
    pub(crate) fn via(&self, net: &str) -> Option<(f64, f64)> {
        self.vias.get(&self.class_of(net)).or_else(|| self.vias.get("Default")).copied()
    }

    pub(crate) fn class_of(&self, net: &str) -> String {
        self.assignments
            .get(net)
            .cloned()
            .or_else(|| self.patterns.iter().find(|(pattern, _)| crate::tools::pcb_routing::glob_matches(pattern, net)).map(|(_, class)| class.clone()))
            .filter(|class| self.classes.contains_key(class))
            .unwrap_or_else(|| "Default".to_string())
    }

    /// Track width and clearance of a net: its class, the width raised to
    /// any `.kicad_dru` minimum that names the net.
    pub(crate) fn rule(&self, net: &str) -> (f64, f64) {
        let (w, s) = self.class_rule(net);
        let floor = self.dru_floor.as_ref().filter(|_| !self.floor_declined).map(|(f, _)| f);
        let s = [self.dru_clearance.get(net), self.dru_class_clearance.get(&self.class_of(net)), floor].into_iter().flatten().fold(s, |a, &b| a.max(b));
        (self.dru_width(net).map_or(w, |(d, _)| d.max(w)), s)
    }

    /// The board-wide copper spacing floor of the `.kicad_dru` that tracks
    /// are planned at (review H-L2): (mm, rule name).
    pub(crate) fn clearance_floor(&self) -> Option<(f64, &str)> {
        self.dru_floor.as_ref().filter(|_| !self.floor_declined).map(|(f, n)| (*f, n.as_str()))
    }

    /// Review R3-M2: what the planning floor is and why, for the reply of
    /// every tool that plans with these rules.
    pub(crate) fn floor_report(&self) -> Value {
        json!({
            "applied": self.clearance_floor().map(|(mm, rule)| json!({"mm": mm, "rule": rule})),
            "declined": self.floor_declined,
            "found": self.dru_floor.as_ref().map(|(mm, rule)| json!({"mm": mm, "rule": rule})),
            "not_applied": self.floor_not_applied.iter().map(|(rule, mm, why)| json!({"rule": rule, "mm": mm, "why": why})).collect::<Vec<_>>(),
            "note": if self.floor_declined {
                "planning at class clearance (design intent clearance_floor: \"class\"); KiCad's DRC and the fab gate are the backstop for the .kicad_dru spacing rules"
            } else {
                "planning clearance is the larger of the class clearance and the .kicad_dru's board-wide spacing floor (rules on item types only, every layer); set_design_intent clearance_floor: \"class\" plans at class clearance instead. Rules in not_applied are checked by KiCad's DRC, not planned"
            },
        })
    }

    pub(crate) fn default_rule(&self) -> (f64, f64) {
        self.classes["Default"]
    }

    pub(crate) fn has_class(&self, class: &str) -> bool {
        self.classes.contains_key(class)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TrackItem {
    pub seg: TrackSeg,
    pub width: f64,
    pub uuid: Option<String>,
    /// `(locked yes)` (or KiCad ≤ 9's bare `locked`): rip_up_nets keeps it.
    pub locked: bool,
}

/// Whether a board item is locked: `(locked yes)` or a bare `locked` atom.
/// Review D13: the one reading for the strict and native Specctra paths too.
pub(crate) fn is_locked(node: &SexpNode) -> bool {
    node.find("locked").is_some_and(|l| l.get(1).and_then(SexpNode::as_str) != Some("no"))
        || node.children().unwrap_or_default().iter().any(|c| c.as_str() == Some("locked"))
}

#[derive(Debug, Clone)]
pub(crate) struct ViaItem {
    pub at: Pt,
    pub size: f64,
    pub net: Option<String>,
    pub uuid: Option<String>,
    /// `(locked yes)`: rip_up_nets and apply_pin_swaps keep it.
    pub locked: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ZoneItem {
    pub net: Option<String>,
    pub layers: Vec<String>,
    pub outline: Vec<Pt>,
    /// Filled copper per layer.
    pub fills: Vec<(String, Vec<Pt>)>,
    pub uuid: Option<String>,
}

pub(crate) struct BoardModel {
    /// Copper layers `(name, kind)` in stack order.
    pub copper: Vec<(String, String)>,
    pub pads: Vec<CopperPad>,
    pub tracks: Vec<TrackItem>,
    pub vias: Vec<ViaItem>,
    pub zones: Vec<ZoneItem>,
    pub outline: BoardOutline,
    pub parts: Vec<konnect_sexp::board::FootprintCourtyard>,
    pub nets: BTreeSet<String>,
    /// Plane nets and their pads, by the one rule the Tier 2 tools share
    /// (`plane_status`, Pass 26 review H1).
    pub plane: crate::tools::plane_status::PlaneStatus,
}

fn pts(node: &SexpNode) -> Vec<Pt> {
    node.find("polygon")
        .and_then(|p| p.find("pts"))
        .or_else(|| node.find("pts"))
        .map(|pts| pts.find_all("xy").iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect())
        .unwrap_or_default()
}

fn net_of(node: &SexpNode) -> Option<String> {
    node.find("net").and_then(konnect_sexp::net::net_name).filter(|n| !n.is_empty()).map(str::to_string)
}

impl BoardModel {
    /// The model with an empty design intent (tests).
    #[cfg(test)]
    pub(crate) fn read(tree: &SexpNode) -> Self {
        Self::read_with_intent(tree, &crate::tools::design_intent::DesignIntent::default())
    }

    /// The model, with plane nets and pad states judged with the intent
    /// beside the board (its exceptions and limits), as `check_design_intent`
    /// and `fanout_to_plane` judge them.
    pub(crate) fn read_with_intent(tree: &SexpNode, intent: &crate::tools::design_intent::DesignIntent) -> Self {
        let copper: Vec<(String, String)> = konnect_sexp::layers::copper(&konnect_sexp::layers::layers(tree))
            .into_iter()
            .map(|l| (l.name.clone(), l.kind.clone()))
            .collect();
        let locked_ids: BTreeSet<String> =
            tree.find_all("segment").into_iter().filter(|n| is_locked(n)).filter_map(|n| n.find_str("uuid").map(str::to_string)).collect();
        let locked_vias: BTreeSet<String> =
            tree.find_all("via").into_iter().filter(|n| is_locked(n)).filter_map(|n| n.find_str("uuid").map(str::to_string)).collect();
        let mut tracks: Vec<TrackItem> = konnect_sexp::board::tracks(tree)
            .items
            .into_iter()
            .map(|t| TrackItem {
                locked: t.uuid.as_ref().is_some_and(|u| locked_ids.contains(u)),
                seg: TrackSeg { a: (t.x1, t.y1), b: (t.x2, t.y2), layer: t.layer, net: t.net },
                width: t.width,
                uuid: t.uuid,
            })
            .collect();
        for arc in tree.find_all("arc") {
            let point = |tag: &str| arc.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
            let (Some(s), Some(m), Some(e)) = (point("start"), point("mid"), point("end")) else { continue };
            let width = arc.find_f64("width").unwrap_or(0.2);
            let layer = arc.find_str("layer").unwrap_or("").to_string();
            let net = net_of(arc);
            let uuid = arc.find_str("uuid").map(str::to_string);
            let locked = is_locked(arc);
            for w in crate::tools::fanout::sample_arc(s, m, e, 8).windows(2) {
                tracks.push(TrackItem { seg: TrackSeg { a: w[0], b: w[1], layer: layer.clone(), net: net.clone() }, width, uuid: uuid.clone(), locked });
            }
        }
        let vias = konnect_sexp::board::vias(tree)
            .items
            .into_iter()
            .map(|v| ViaItem { at: (v.x, v.y), size: v.size, net: v.net, locked: v.uuid.as_ref().is_some_and(|u| locked_vias.contains(u)), uuid: v.uuid })
            .collect();
        let mut zone_nodes: Vec<&SexpNode> = tree.find_all("zone");
        for footprint in konnect_sexp::board::footprints(tree) {
            zone_nodes.extend(footprint.find_all("zone"));
        }
        let mut zones = Vec::new();
        for zone in zone_nodes {
            if zone.find("keepout").is_some() {
                continue;
            }
            let mut layers = Vec::new();
            for tag in ["layers", "layer"] {
                if let Some(node) = zone.find(tag) {
                    layers.extend(node.children().unwrap_or_default().iter().skip(1).filter_map(SexpNode::as_str).map(str::to_string));
                }
            }
            // KiCad's wildcards: `F&B.Cu` (both outer layers), `*.Cu` (all copper).
            let layers: Vec<String> = layers
                .into_iter()
                .flat_map(|l| match l.as_str() {
                    "F&B.Cu" => vec!["F.Cu".to_string(), "B.Cu".to_string()],
                    "*.Cu" => copper.iter().map(|(n, _)| n.clone()).collect(),
                    _ => vec![l],
                })
                .collect();
            let fills = zone
                .find_all("filled_polygon")
                .into_iter()
                .filter_map(|f| Some((f.find_str("layer")?.to_string(), pts(f))))
                .filter(|(_, p)| p.len() >= 3)
                .collect();
            zones.push(ZoneItem { net: net_of(zone), layers, outline: pts(zone), fills, uuid: zone.find_str("uuid").map(str::to_string) });
        }
        let pads = copper_pads(tree);
        let mut nets: BTreeSet<String> = pads.iter().filter_map(|p| p.net.clone()).collect();
        nets.extend(konnect_sexp::board::PcbConnectivityIndex::build(tree).nets().into_iter().map(str::to_string));
        Self {
            copper,
            pads,
            tracks,
            vias,
            zones,
            outline: BoardOutline::read(tree),
            parts: konnect_sexp::board::footprint_courtyards(tree).items,
            nets,
            plane: crate::tools::plane_status::PlaneStatus::read(tree, intent),
        }
    }
}

/// Plane nets and plane layers, from the shared `plane_status` rule.
pub(crate) struct Planes {
    /// Plane nets the routing export leaves to their planes, and why. Their
    /// airwires are fan-out work (a via per pad), not routing demand.
    pub nets: BTreeMap<String, String>,
    /// Plane nets the export keeps in the routing job (a mixed-layer pour, a
    /// partial pour, no inner plane): their airwires are routing demand.
    pub kept: BTreeMap<String, String>,
    /// Inner copper layers typed `power` that carry a solid plane: never
    /// routed on unless the caller names them, and then their pour is blocked.
    pub layers: BTreeSet<String>,
    /// Inner layers typed `signal` (KiCad's default) that carry a solid
    /// plane (a pour over at least a quarter of the board). The export types
    /// them `power`, so the router does not use them; the file cannot tell a
    /// plane from a routing layer with a flood, so doom proofs take the
    /// favourable reading (routable, pour unblocked) and advisory metrics the
    /// unfavourable one (a plane).
    pub ambiguous: BTreeSet<String>,
}

pub(crate) fn planes(model: &BoardModel) -> Planes {
    use crate::tools::plane_status::Disposition;
    let p = &model.plane.nets;
    let mut nets = BTreeMap::new();
    let mut kept = BTreeMap::new();
    for net in p.nets.values() {
        if net.disposition == Disposition::LeftToPlane {
            let layers = net.solid_layers.join(", ");
            let reason = if net.solid_layers.iter().all(|l| p.layer_kinds.get(l).is_some_and(|k| k == "power")) {
                format!("plane on {layers}")
            } else {
                format!("pour on {layers}: an inner layer typed signal that carries the net's plane (ambiguous: a plane for the advisory metrics and the export, routable for the doom proofs)")
            };
            nets.insert(net.net.clone(), reason);
        } else {
            kept.insert(net.net.clone(), net.disposition_reason.clone());
        }
    }
    for net in p.partial.values() {
        kept.insert(net.net.clone(), net.disposition_reason.clone());
    }
    let ambiguous = p.signal_typed_solid_layers();
    let layers = p.solid_layers.iter().filter(|l| !ambiguous.contains(*l)).cloned().collect();
    Planes { nets, kept, layers, ambiguous }
}

// ─── Airwires ───────────────────────────────────────────────────────────────

fn bracketed_net(description: &str) -> Option<String> {
    let start = description.find('[')?;
    let end = description[start..].find(']')? + start;
    Some(description[start + 1..end].to_string())
}

fn pad_end(pad: &CopperPad) -> AirwireEnd {
    AirwireEnd {
        at: pad.center,
        layers: if pad.smd { EndLayers::One(pad.layer.to_string()) } else { EndLayers::All },
        pad: Some((pad.reference.clone(), pad.number.clone())),
    }
}

/// Candidate anchor points of one DRC item, by UUID, else its reported position.
fn item_anchors(item: &crate::tools::cli::ReportItem, model: &BoardModel) -> Vec<AirwireEnd> {
    if let Some(uuid) = &item.uuid {
        if let Some(pad) = model.pads.iter().find(|p| p.uuid.as_deref() == Some(uuid)) {
            return vec![pad_end(pad)];
        }
        if let Some(via) = model.vias.iter().find(|v| v.uuid.as_deref() == Some(uuid)) {
            return vec![AirwireEnd { at: via.at, layers: EndLayers::All, pad: None }];
        }
        let segments: Vec<&TrackItem> = model.tracks.iter().filter(|t| t.uuid.as_deref() == Some(uuid)).collect();
        if !segments.is_empty() {
            return segments
                .iter()
                .flat_map(|t| [t.seg.a, t.seg.b].map(|at| AirwireEnd { at, layers: EndLayers::One(t.seg.layer.clone()), pad: None }))
                .collect();
        }
        if let Some(zone) = model.zones.iter().find(|z| z.uuid.as_deref() == Some(uuid)) {
            let layer = zone.layers.first().cloned().unwrap_or_default();
            let mut anchors: Vec<AirwireEnd> = zone
                .fills
                .iter()
                .flat_map(|(l, poly)| poly.iter().map(move |&at| AirwireEnd { at, layers: EndLayers::One(l.clone()), pad: None }))
                .collect();
            if anchors.is_empty() {
                anchors = zone.outline.iter().map(|&at| AirwireEnd { at, layers: EndLayers::One(layer.clone()), pad: None }).collect();
            }
            if !anchors.is_empty() {
                return anchors;
            }
        }
    }
    let Some(pos) = &item.pos else { return Vec::new() };
    let layers = if item.description.contains(" - ") {
        EndLayers::All
    } else {
        item.description
            .rsplit(" on ")
            .next()
            .and_then(|tail| tail.split([',', ' ']).next())
            .filter(|l| l.ends_with(".Cu"))
            .map(|l| EndLayers::One(l.to_string()))
            .unwrap_or(EndLayers::All)
    };
    vec![AirwireEnd { at: (pos.x, pos.y), layers, pad: None }]
}

/// KiCad's ratsnest as an offline DRC reports it: one airwire per
/// `unconnected_items` entry, between the closest anchors of its two items.
pub(crate) fn airwires_from_drc(items: &[crate::tools::cli::DrcViolation], model: &BoardModel) -> Vec<Airwire> {
    let mut out = Vec::new();
    for violation in items {
        if violation.items.len() < 2 {
            continue;
        }
        let Some(net) = violation.items.iter().find_map(|i| bracketed_net(&i.description)) else { continue };
        let a = item_anchors(&violation.items[0], model);
        let b = item_anchors(&violation.items[1], model);
        let best = a
            .iter()
            .flat_map(|x| b.iter().map(move |y| (x, y)))
            .min_by(|p, q| {
                let d = |(x, y): &(&AirwireEnd, &AirwireEnd)| (x.at.0 - y.at.0).hypot(x.at.1 - y.at.1);
                d(p).total_cmp(&d(q))
            });
        if let Some((x, y)) = best {
            out.push(Airwire { net, a: x.clone(), b: y.clone() });
        }
    }
    out
}

/// Pass 34 (N3): airwires in one order that depends on geometry and names
/// only: each airwire's ends ordered, then the list by net and ends.
pub(crate) fn canonical_airwires(airwires: &mut [Airwire]) {
    let end_key = |e: &AirwireEnd| (e.pad.clone().unwrap_or_default(), (e.at.0 * 1e4).round() as i64, (e.at.1 * 1e4).round() as i64);
    for w in airwires.iter_mut() {
        if end_key(&w.b) < end_key(&w.a) {
            std::mem::swap(&mut w.a, &mut w.b);
        }
    }
    airwires.sort_by(|x, y| (x.net.as_str(), end_key(&x.a), end_key(&x.b)).cmp(&(y.net.as_str(), end_key(&y.a), end_key(&y.b))));
}

struct DisjointSet(Vec<usize>);

impl DisjointSet {
    fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    fn find(&mut self, x: usize) -> usize {
        let mut r = x;
        while self.0[r] != r {
            r = self.0[r];
        }
        let mut y = x;
        while self.0[y] != r {
            let next = self.0[y];
            self.0[y] = r;
            y = next;
        }
        r
    }
    fn union(&mut self, a: usize, b: usize) -> bool {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra == rb {
            return false;
        }
        self.0[ra] = rb;
        true
    }
}

/// KiCad's construction without KiCad: per net, join copper that touches
/// (weight 0), then a minimum spanning tree (Kruskal) between the resulting
/// clusters over their anchors (`kicad-10-0-8-ratsnest-data`). Zones are
/// not followed: plane and pour nets are not demand anyway.
pub(crate) fn mst_airwires(model: &BoardModel) -> Vec<Airwire> {
    let mut out = Vec::new();
    let mut nets: BTreeSet<&str> = BTreeSet::new();
    nets.extend(model.pads.iter().filter_map(|p| p.net.as_deref()));
    for net in nets {
        // Items: pads, then track segments, then vias.
        let pads: Vec<&CopperPad> = model.pads.iter().filter(|p| p.net.as_deref() == Some(net)).collect();
        let tracks: Vec<&TrackItem> = model.tracks.iter().filter(|t| t.seg.net.as_deref() == Some(net)).collect();
        let vias: Vec<&ViaItem> = model.vias.iter().filter(|v| v.net.as_deref() == Some(net)).collect();
        out.extend(net_mst_airwires(net, &pads, &tracks, &vias));
    }
    out
}

/// One net's airwires by [`mst_airwires`]'s construction, from that net's
/// pads, tracks and vias (the pin-swap optimiser recomputes only the nets a
/// move touches, Pass 29).
pub(crate) fn net_mst_airwires(net: &str, pads: &[&CopperPad], tracks: &[&TrackItem], vias: &[&ViaItem]) -> Vec<Airwire> {
    let mut out = Vec::new();
    {
        let n = pads.len() + tracks.len() + vias.len();
        if pads.len() < 2 {
            return out;
        }
        let mut set = DisjointSet::new(n);
        let t0 = pads.len();
        let v0 = t0 + tracks.len();
        let pad_on = |p: &CopperPad, layer: &str| !p.smd || p.layer == layer;
        for (ti, t) in tracks.iter().enumerate() {
            for (pi, p) in pads.iter().enumerate() {
                if pad_on(p, &t.seg.layer)
                    && [t.seg.a, t.seg.b].iter().any(|&e| crate::tools::fanout::point_in_polygon(e, &p.outline) || (e.0 - p.center.0).hypot(e.1 - p.center.1) <= 1e-3)
                {
                    set.union(pi, t0 + ti);
                }
            }
            for (ui, u) in tracks.iter().enumerate().skip(ti + 1) {
                if u.seg.layer != t.seg.layer {
                    continue;
                }
                let reach = t.width.max(u.width) / 2.0 + 1e-3;
                let touches = [t.seg.a, t.seg.b].iter().any(|&e| geom::point_segment_distance(e, u.seg.a, u.seg.b) <= reach)
                    || [u.seg.a, u.seg.b].iter().any(|&e| geom::point_segment_distance(e, t.seg.a, t.seg.b) <= reach);
                if touches {
                    set.union(t0 + ti, t0 + ui);
                }
            }
            for (vi, v) in vias.iter().enumerate() {
                if geom::point_segment_distance(v.at, t.seg.a, t.seg.b) <= v.size / 2.0 {
                    set.union(t0 + ti, v0 + vi);
                }
            }
        }
        for (vi, v) in vias.iter().enumerate() {
            for (pi, p) in pads.iter().enumerate() {
                if crate::tools::fanout::point_in_polygon(v.at, &p.outline) {
                    set.union(pi, v0 + vi);
                }
            }
        }
        // Anchors with their item index.
        let mut anchors: Vec<(usize, AirwireEnd)> = pads.iter().enumerate().map(|(i, p)| (i, pad_end(p))).collect();
        for (ti, t) in tracks.iter().enumerate() {
            for at in [t.seg.a, t.seg.b] {
                anchors.push((t0 + ti, AirwireEnd { at, layers: EndLayers::One(t.seg.layer.clone()), pad: None }));
            }
        }
        for (vi, v) in vias.iter().enumerate() {
            anchors.push((v0 + vi, AirwireEnd { at: v.at, layers: EndLayers::All, pad: None }));
        }
        let mut edges: Vec<(f64, usize, usize)> = Vec::new();
        for i in 0..anchors.len() {
            for j in i + 1..anchors.len() {
                if set.find(anchors[i].0) != set.find(anchors[j].0) {
                    let (a, b) = (anchors[i].1.at, anchors[j].1.at);
                    edges.push(((a.0 - b.0).hypot(a.1 - b.1), i, j));
                }
            }
        }
        // Pass 34 (N3): equal lengths are common on a grid; break them by
        // the ends' coordinates, not by item order (`wikipedia-kruskal-algorithm`:
        // the tree is unique only for distinct weights; wikipedia-minimum-spanning-tree).
        let at = |k: usize| anchors[k].1.at;
        edges.sort_by(|a, b| {
            let (pa, qa) = (at(a.1), at(a.2));
            let (pb, qb) = (at(b.1), at(b.2));
            let lo = |p: Pt, q: Pt| if (p.0, p.1) <= (q.0, q.1) { (p, q) } else { (q, p) };
            let (ka, kb) = (lo(pa, qa), lo(pb, qb));
            a.0.total_cmp(&b.0)
                .then(ka.0 .0.total_cmp(&kb.0 .0))
                .then(ka.0 .1.total_cmp(&kb.0 .1))
                .then(ka.1 .0.total_cmp(&kb.1 .0))
                .then(ka.1 .1.total_cmp(&kb.1 .1))
        });
        for (_, i, j) in edges {
            if set.union(anchors[i].0, anchors[j].0) {
                out.push(Airwire { net: net.to_string(), a: anchors[i].1.clone(), b: anchors[j].1.clone() });
            }
        }
    }
    out
}

// ─── Group ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub(crate) struct Group {
    pub nets: BTreeSet<String>,
    pub requested_nets: Vec<String>,
    pub classes: Vec<String>,
}

impl Group {
    /// Same meaning as `export_specctra_dsn`'s group: named nets plus every
    /// net of the named classes; `Default` is the nets with no other class.
    /// Unknown nets or classes are refused.
    pub(crate) fn resolve(nets: Vec<String>, classes: Vec<String>, model: &BoardModel, rules: &NetRules) -> Result<Self, String> {
        let unknown: Vec<&String> = nets.iter().filter(|n| !model.nets.contains(*n)).collect();
        if !unknown.is_empty() {
            return Err(format!("net(s) {} are not on the board", unknown.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ")));
        }
        let unknown: Vec<&String> = classes.iter().filter(|c| !rules.has_class(c)).collect();
        if !unknown.is_empty() {
            return Err(format!("net class(es) {} are not in the project", unknown.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ")));
        }
        let mut set: BTreeSet<String> = nets.iter().cloned().collect();
        for net in &model.nets {
            if classes.contains(&rules.class_of(net)) {
                set.insert(net.clone());
            }
        }
        Ok(Self { nets: set, requested_nets: nets, classes })
    }
}

// ─── Analysis ───────────────────────────────────────────────────────────────

pub(crate) struct Options {
    pub signal_layers: Option<Vec<String>>,
    pub cell_mm: f64,
    pub efficiency: f64,
    pub efficiency_given: bool,
    /// The airwires are KiCad's (DRC, zones refilled): plane-net airwires
    /// then mean real plane opens, which are cross-checked against the open
    /// pads (Pass 26 review H-A). The spanning tree does not join plane nets
    /// through their fills, so it is not cross-checked.
    pub kicad_airwires: bool,
    /// `verbosity: "full"`: every pad in `needs_action`; else at most
    /// [`ACTION_PADS_SHOWN`] per action (review Low 3).
    pub verbose: bool,
    /// The `rip_up_state` the previous call returned (Pass 27, N1): what the
    /// last round advised and what was open, so the advice converges.
    pub previous: Option<Value>,
    /// Pass 34 (N6): nets the intent gives the role `power` (supply nets
    /// with a name `supply_like` does not catch, e.g. /VDDA_PHY).
    pub power_nets: BTreeSet<String>,
    /// Pass 34 (L-b): nets an import routed, from the route log (their
    /// locked copper came from lock_routing, not a hand route).
    pub lock_routing_nets: BTreeSet<String>,
    /// Pass 34 review M1/M2: the tiebreak ladder's memory (`ladder`).
    pub ladder: ladder::Memory,
    /// Pass 37: nets a route-lock replay in effect wrote (accepted copper):
    /// routed and protected, never ripped or put in a rip set.
    pub replayed: BTreeSet<String>,
}

/// Pads listed per `needs_action` entry unless `verbosity: "full"`.
const ACTION_PADS_SHOWN: usize = 20;
/// The lone-net advice covers at most this many nets and airwires (review
/// L4: the rest are named in `lone_not_shown`).
const LONE_NETS: usize = 6;
const LONE_AIRWIRES: usize = 8;

struct Reason {
    metric: &'static str,
    level: &'static str,
    threshold: &'static str,
    detail: String,
    measured: Value,
}

impl Reason {
    fn json(&self) -> Value {
        let t = threshold(self.threshold);
        json!({
            "metric": self.metric,
            "level": self.level,
            "detail": self.detail,
            "measured": self.measured,
            "threshold": { "id": t.id, "value": t.value, "kind": t.kind, "source": t.source },
        })
    }
}

fn layer_indices(layers: &[String], names: &[String]) -> Vec<usize> {
    names.iter().filter_map(|n| layers.iter().position(|l| l == n)).collect()
}

fn keepout_applies(spec: &str, layer: &str) -> bool {
    spec == layer || spec == "*.Cu" || (spec == "F&B.Cu" && (layer == "F.Cu" || layer == "B.Cu"))
}

/// Inverse of the footprint transform: board point into the footprint frame.
fn to_local(p: Pt, centre: Pt, rotation: f64) -> Pt {
    konnect_sexp::geometry::transform_pad(p.0 - centre.0, p.1 - centre.1, 0.0, 0.0, -rotation)
}

/// Obstacles on `layers`: pads, tracks, vias, keep-outs, pours on
/// `blocked` layers, and the board-edge clearance band.
fn obstacles_for(model: &BoardModel, layers: &[String], blocked: &BTreeSet<String>, edges: &[(Pt, Pt)], rules: &NetRules) -> (Vec<Obstacle>, Vec<Value>) {
    let all: Vec<usize> = (0..layers.len()).collect();
    let mut obstacles: Vec<Obstacle> = Vec::new();
    for pad in &model.pads {
        let on = if pad.smd { layer_indices(layers, &[pad.layer.to_string()]) } else { all.clone() };
        if !on.is_empty() {
            obstacles.push(Obstacle { shape: Shape::Poly(pad.outline.clone()), layers: on, net: pad.net.clone(), pad: true, edge: false });
        }
    }
    for t in &model.tracks {
        let on = layer_indices(layers, std::slice::from_ref(&t.seg.layer));
        if !on.is_empty() {
            obstacles.push(Obstacle { shape: Shape::Capsule { a: t.seg.a, b: t.seg.b, r: t.width / 2.0 }, layers: on, net: t.seg.net.clone(), pad: false, edge: false });
        }
    }
    for v in &model.vias {
        obstacles.push(Obstacle { shape: Shape::Circle { c: v.at, r: v.size / 2.0 }, layers: all.clone(), net: v.net.clone(), pad: false, edge: false });
    }
    for (polygon, specs) in model.outline.track_keepouts() {
        let on: Vec<usize> = (0..layers.len()).filter(|&l| specs.iter().any(|s| keepout_applies(s, &layers[l]))).collect();
        if !on.is_empty() && polygon.len() >= 3 {
            obstacles.push(Obstacle { shape: Shape::Poly(polygon.to_vec()), layers: on, net: None, pad: false, edge: false });
        }
    }
    let mut blocked_pours = Vec::new();
    for zone in &model.zones {
        for layer in zone.layers.iter().filter(|l| blocked.contains(*l)) {
            let Some(l) = layers.iter().position(|x| x == layer) else { continue };
            let fills: Vec<&Vec<Pt>> = zone.fills.iter().filter(|(fl, _)| fl == layer).map(|(_, p)| p).collect();
            let polygons: Vec<Vec<Pt>> = if fills.is_empty() { vec![zone.outline.clone()] } else { fills.into_iter().cloned().collect() };
            for polygon in polygons.into_iter().filter(|p| p.len() >= 3) {
                obstacles.push(Obstacle { shape: Shape::Poly(polygon), layers: vec![l], net: zone.net.clone(), pad: false, edge: false });
            }
            blocked_pours.push(json!({ "net": zone.net, "layer": layer }));
        }
    }
    if rules.edge_clearance > 0.0 {
        for &(a, b) in edges {
            obstacles.push(Obstacle { shape: Shape::Capsule { a, b, r: rules.edge_clearance }, layers: all.clone(), net: None, pad: false, edge: true });
        }
    }
    (obstacles, blocked_pours)
}

/// The whole pre-check on a parsed board and its airwires. Pure: the tests
/// call it with synthetic boards and airwires.
/// What a `tried` memory depends on (Pass 28 review M3): the open and
/// blocked nets, and for each open, blocked or tried net a digest of its
/// copper (tracks, arcs as segments, vias; rounded to 0.1 µm) and the place
/// and layer of each of its pads (`pad:<ref>.<number>`). Logged with the
/// pre-check; the next pre-check compares it to decide whether an edit since
/// (a hand route, a moved part) could change how the tried round turns out.
///
/// Deliberately not in it: parts and copper of other nets. They act on the
/// round only as obstacles, and through the blocked set when they do so on
/// every layer; counting them would release the memory on any edit, which
/// is the M3 failure (a mounting hole moved 0.1 mm brought the undone round
/// back). Zones are left out too: plane nets are not demand, and their fill
/// changes with every refill.
pub(crate) fn tried_basis(model: &BoardModel, tried: &BTreeSet<String>, open: &BTreeSet<String>, blocked: &BTreeSet<String>) -> BTreeMap<String, String> {
    use sha2::{Digest, Sha256};
    let nets: BTreeSet<&String> = tried.iter().chain(open).chain(blocked).collect();
    let q = |v: f64| format!("{:.4}", v);
    let mut out = BTreeMap::new();
    out.insert("open".to_string(), open.iter().cloned().collect::<Vec<_>>().join("\n"));
    out.insert("blocked".to_string(), blocked.iter().cloned().collect::<Vec<_>>().join("\n"));
    for net in &nets {
        let mut items: Vec<String> = model
            .tracks
            .iter()
            .filter(|t| t.seg.net.as_deref() == Some(net.as_str()))
            .map(|t| {
                // A segment is the same whichever end KiCad writes first.
                let (a, b) = ((q(t.seg.a.0), q(t.seg.a.1)), (q(t.seg.b.0), q(t.seg.b.1)));
                let (a, b) = if a <= b { (a, b) } else { (b, a) };
                format!("t {} {} {} {} {} {}", t.seg.layer, a.0, a.1, b.0, b.1, q(t.width))
            })
            .chain(model.vias.iter().filter(|v| v.net.as_deref() == Some(net.as_str())).map(|v| format!("v {} {} {}", q(v.at.0), q(v.at.1), q(v.size))))
            .collect();
        items.sort();
        let digest = Sha256::digest(items.join("\n").as_bytes());
        out.insert(format!("copper:{net}"), digest.iter().take(8).map(|b| format!("{b:02x}")).collect());
    }
    for pad in model.pads.iter().filter(|p| p.net.as_ref().is_some_and(|n| nets.contains(n))) {
        out.insert(format!("pad:{}.{}", pad.reference, pad.number), format!("{} {} {} {}", q(pad.center.0), q(pad.center.1), pad.layer, pad.net.as_deref().unwrap_or("")));
    }
    out
}

/// `tried` as the pre-check uses it: as given, unless the route log carried
/// it across an edit with its basis (M3); then kept only while the basis
/// holds. The note says which, naming what changed.
fn carried_tried(model: &BoardModel, prev: Option<&Value>, tried: BTreeSet<String>, open: &BTreeSet<String>, blocked: &BTreeSet<String>) -> (BTreeSet<String>, Option<String>) {
    // Only the route log's own note: an echoed previous_state's is old.
    let note = prev.filter(|p| p["source"].as_str().is_some_and(|s| s.starts_with("route_log"))).and_then(|p| p["tried_note"].as_str()).map(str::to_string);
    let Some(basis) = prev.and_then(|p| p.get("tried_basis")).and_then(Value::as_object) else {
        return (tried, note);
    };
    if tried.is_empty() {
        return (tried, note);
    }
    let by = prev.and_then(|p| p["tried_changed_by"].as_str()).unwrap_or("calls since");
    let list = tried.iter().cloned().collect::<Vec<_>>().join(", ");
    if basis.is_empty() {
        return (BTreeSet::new(), Some(format!("the nets tried from the last checked state ({list}) may be proposed again: the board changed since ({by}) and the route log has no record of what that memory depends on (logged before Pass 28 review)")));
    }
    let now = tried_basis(model, &tried, open, blocked);
    let keys: BTreeSet<&String> = basis.keys().chain(now.keys()).collect();
    let mut changes: Vec<String> = Vec::new();
    let mut parts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for key in keys {
        if basis.get(key.as_str()).and_then(Value::as_str) == now.get(key.as_str()).map(String::as_str) {
            continue;
        }
        if key == "open" {
            changes.push("the open nets changed".into());
        } else if key == "blocked" {
            changes.push("the nets blocked on every layer changed".into());
        } else if let Some(net) = key.strip_prefix("copper:") {
            changes.push(format!("the copper of {net} changed"));
        } else if let Some(pad) = key.strip_prefix("pad:") {
            let reference = pad.rsplit_once('.').map_or(pad, |(r, _)| r).to_string();
            let net = now.get(key.as_str()).map(String::as_str).or(basis.get(key.as_str()).and_then(Value::as_str)).and_then(|v| v.rsplit(' ').next()).unwrap_or("").to_string();
            parts.entry(reference).or_default().insert(net);
        }
    }
    for (reference, nets) in parts {
        changes.push(format!("{reference} moved, rotated, flipped, added or removed (pads on {})", nets.into_iter().collect::<Vec<_>>().join(", ")));
    }
    if changes.is_empty() {
        (tried, Some(format!("the board changed since the last check ({by}), but not the open or blocked nets, nor the copper or pads of the open, blocked or tried nets: the nets tried from that state ({list}) are still not proposed again")))
    } else {
        (BTreeSet::new(), Some(format!("the nets tried from the last checked state ({list}) may be proposed again: since then {} ({by}), which can change how that rip-up and reroute turns out", changes.join("; "))))
    }
}

pub(crate) fn analyse(model: &BoardModel, rules: &NetRules, all_airwires: &[Airwire], group: Option<&Group>, options: &Options) -> Result<Value, String> {
    if !model.outline.has_edges() {
        return Err("the board has no Edge.Cuts outline: capacity cannot be measured".into());
    }
    let edges = model.outline.edges().to_vec();
    // Raster resolution: about 3 million pixels per layer at most.
    let bbox = edges.iter().fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), |(a, b, c, d), &(p, q)| {
        (a.min(p.0).min(q.0), b.min(p.1).min(q.1), c.max(p.0).max(q.0), d.max(p.1).max(q.1))
    });
    let res = (((bbox.2 - bbox.0) * (bbox.3 - bbox.1) / 3.0e6).sqrt()).max(0.05);
    let mut raster = Raster::new(bbox, res, 0);
    raster.mark_board(&edges);
    let board_area = raster.total_inside_area();
    let plane_info = planes(model);
    let planes = &plane_info.nets;

    // Signal layers. Advisory metrics: signal and mixed copper minus inner
    // planes (power-typed, and signal-typed inner layers poured over half the
    // board). Doom proofs take the most favourable reading: only power-typed
    // inner layers are left out, and ambiguous pours are not blocked.
    let check_names = |names: &Vec<String>| -> Result<(), String> {
        let unknown: Vec<&String> = names.iter().filter(|n| !model.copper.iter().any(|(c, _)| c == *n)).collect();
        if !unknown.is_empty() || names.is_empty() {
            return Err(format!(
                "signal_layers must name copper layers of the board (board copper: {}); unknown: {}",
                model.copper.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>().join(", "),
                unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
        Ok(())
    };
    let default_layers = |skip_ambiguous: bool| -> Vec<String> {
        model
            .copper
            .iter()
            .filter(|(n, k)| (k == "signal" || k == "mixed") && !plane_info.layers.contains(n) && !(skip_ambiguous && plane_info.ambiguous.contains(n)))
            .map(|(n, _)| n.clone())
            .collect()
    };
    let (layers, proof_layers): (Vec<String>, Vec<String>) = match &options.signal_layers {
        Some(names) => {
            check_names(names)?;
            (names.clone(), names.clone())
        }
        None => (default_layers(true), default_layers(false)),
    };
    if proof_layers.is_empty() {
        return Err("the board has no signal or mixed copper layer to route on".into());
    }
    if layers.is_empty() {
        return Err(format!(
            "every routable layer is poured over at least half the board ({}): name the routing layers with signal_layers, or set plane layers to the power type",
            plane_info.ambiguous.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    raster.blocked = vec![vec![false; raster.nx * raster.ny]; layers.len()];
    let mixed: BTreeSet<String> = model.copper.iter().filter(|(_, k)| k == "mixed").map(|(n, _)| n.clone()).collect();
    let advisory_blocked: BTreeSet<String> = mixed.iter().chain(&plane_info.layers).chain(&plane_info.ambiguous).cloned().collect();
    let proof_blocked: BTreeSet<String> = mixed.iter().chain(&plane_info.layers).cloned().collect();
    let (obstacles, blocked_pours) = obstacles_for(model, &layers, &advisory_blocked, &edges, rules);
    for o in &obstacles {
        raster.mark_obstacle(&o.shape, &o.layers);
    }
    let proof_differs = proof_layers != layers || !plane_info.ambiguous.is_empty();
    let (proof_obstacles, _) = if proof_differs { obstacles_for(model, &proof_layers, &proof_blocked, &edges, rules) } else { (Vec::new(), Vec::new()) };
    let ambiguous_used: Vec<&String> = plane_info.ambiguous.iter().filter(|l| proof_layers.contains(l)).collect();

    // Demand: airwires of routable nets in the group.
    let mut plane_airwires = 0usize;
    let mut outside_group = 0usize;
    let mut demand: Vec<Airwire> = Vec::new();
    // A kept plane net's open pads are left out of the export's job (they
    // are fan-out work): their airwires are not demand (re-review Q1).
    let kept_open_ends: BTreeSet<(String, String)> = model
        .plane
        .pads
        .iter()
        .filter(|p| p.state == "unconnected" && model.plane.nets.is_plane(&p.net) && !model.plane.nets.not_demand(&p.net))
        .map(|p| (p.pad.clone(), p.net.clone()))
        .collect();
    // The tracks joined to those pads (a dropped group: two open pads tracked
    // together) leave the job with them; an airwire ending on their copper is
    // fan-out work too (final check, Low).
    let mut group_ends: BTreeSet<(i64, i64, String)> = BTreeSet::new();
    {
        let key = |p: Pt| ((p.0 * 1000.0).round() as i64, (p.1 * 1000.0).round() as i64);
        let open_pads: Vec<&CopperPad> = model
            .pads
            .iter()
            .filter(|p| p.net.as_ref().is_some_and(|n| kept_open_ends.contains(&(format!("{}.{}", p.reference, p.number), n.clone()))))
            .collect();
        let mut taken = vec![false; model.tracks.len()];
        let mut frontier: Vec<Pt> = Vec::new();
        for (i, t) in model.tracks.iter().enumerate() {
            let Some(net) = &t.seg.net else { continue };
            let touches = |q: Pt| open_pads.iter().any(|p| p.net.as_ref() == Some(net) && crate::tools::fanout::outlines_meet(&[q, q, q], &p.outline, t.width / 2.0 + 1e-3));
            if touches(t.seg.a) || touches(t.seg.b) {
                taken[i] = true;
                frontier.extend([t.seg.a, t.seg.b]);
            }
        }
        while let Some(q) = frontier.pop() {
            for (i, t) in model.tracks.iter().enumerate() {
                if !taken[i] && [t.seg.a, t.seg.b].iter().any(|e| (e.0 - q.0).hypot(e.1 - q.1) <= t.width / 2.0 + 1e-3) {
                    taken[i] = true;
                    frontier.extend([t.seg.a, t.seg.b]);
                }
            }
        }
        for t in model.tracks.iter().zip(&taken).filter(|(_, taken)| **taken).map(|(t, _)| t) {
            for e in [t.seg.a, t.seg.b] {
                let (x, y) = key(e);
                group_ends.insert((x, y, t.seg.net.clone().unwrap_or_default()));
            }
        }
    }
    let on_group = |e: &AirwireEnd, net: &str| {
        let (x, y) = ((e.at.0 * 1000.0).round() as i64, (e.at.1 * 1000.0).round() as i64);
        e.pad.is_none() && group_ends.contains(&(x, y, net.to_string()))
    };
    let kept_open_end = |w: &Airwire| {
        [&w.a, &w.b].iter().any(|e| e.pad.as_ref().is_some_and(|(r, n)| kept_open_ends.contains(&(format!("{r}.{n}"), w.net.clone()))) || on_group(e, &w.net))
    };
    for w in all_airwires {
        if planes.contains_key(&w.net) || kept_open_end(w) {
            plane_airwires += 1;
        } else if group.is_some_and(|g| !g.nets.contains(&w.net)) {
            outside_group += 1;
        } else {
            demand.push(w.clone());
        }
    }
    // Plane pads the export leaves open (no way down) and pads joined
    // against the own-via rule, from the same judge fanout_to_plane uses.
    let open_plane_pads = model.plane.unconnected_left_to_planes();
    let rule_failing_plane_pads = model.plane.in_state("fails_rule", None);
    let mut group_note = None;
    if let Some(g) = group.filter(|_| demand.is_empty()) {
        // As export_specctra_dsn: a group none of whose nets is routable (all
        // left to planes, or single pads) is refused, each net with its
        // reason. A group of routable nets that are already connected is
        // checked and reported "nothing left to route".
        let routable: Vec<&String> = g
            .nets
            .iter()
            .filter(|net| !planes.contains_key(*net) && model.pads.iter().filter(|p| p.net.as_deref() == Some(net.as_str())).count() >= 2)
            .collect();
        if !routable.is_empty() {
            group_note = Some(format!(
                "nothing left to route: {} already connected",
                routable.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ")
            ));
        }
        let why: Vec<String> = g
            .nets
            .iter()
            .map(|net| {
                let pads = model.pads.iter().filter(|p| p.net.as_deref() == Some(net.as_str())).count();
                let reason = match planes.get(net) {
                    Some(plane) => format!("left to its plane: {plane}"),
                    None if pads < 2 => "it has a single pad, so there is nothing to connect".to_string(),
                    None => "already connected (no airwire)".to_string(),
                };
                format!("'{net}' ({reason})")
            })
            .collect();
        if group_note.is_none() {
            return Err(format!("no net of the group needs routing: {}", why.join("; ")));
        }
    }
    let (w0, s0) = rules.default_rule();
    let pitch: Vec<f64> = demand.iter().map(|w| {
        let (tw, ts) = rules.rule(&w.net);
        tw + ts
    }).collect();
    let s_min = demand.iter().map(|w| rules.rule(&w.net).1).fold(s0, f64::min);
    let cut_rules = Rules { w: w0, s: s0, s_min, fab_w: rules.fab_w, fab_s: rules.fab_s };
    let tracks: Vec<TrackSeg> = model.tracks.iter().map(|t| t.seg.clone()).collect();
    // Each net's own vias and pours: a cut through one owes no crossing.
    let mut straddlers: Vec<(Shape, String)> = model.vias.iter().filter_map(|v| Some((Shape::Circle { c: v.at, r: v.size / 2.0 }, v.net.clone()?))).collect();
    for zone in &model.zones {
        let Some(net) = &zone.net else { continue };
        let polygons: Vec<&Vec<Pt>> = if zone.fills.is_empty() { vec![&zone.outline] } else { zone.fills.iter().map(|(_, p)| p).collect() };
        straddlers.extend(polygons.into_iter().filter(|p| p.len() >= 3).map(|p| (Shape::Poly(p.clone()), net.clone())));
    }
    let board = Board { layers: &layers, edges: &edges, obstacles: &obstacles, tracks: &tracks, raster: &raster, rules: cut_rules, straddlers: &straddlers };
    let mut reasons: Vec<Reason> = Vec::new();

    // 1. Crossings.
    let crossing_list = crossings::airwire_crossings(&demand);
    let plan = crossings::plan_layers(&demand, &crossing_list, &layers);
    let blocks = crossings::track_blocks(&demand, &tracks, &layers);
    let e = demand.len();
    let k = crossing_list.len();
    let k_over_e = if e > 0 { k as f64 / e as f64 } else { 0.0 };
    let mut pairs: BTreeMap<(String, String), (usize, Pt)> = BTreeMap::new();
    let mut by_part: BTreeMap<String, usize> = BTreeMap::new();
    for c in &crossing_list {
        let (a, b) = (&demand[c.i].net, &demand[c.j].net);
        let key = if a <= b { (a.clone(), b.clone()) } else { (b.clone(), a.clone()) };
        pairs.entry(key).or_insert((0, c.at)).0 += 1;
        // Each crossing counts once per part, even when both airwires touch it.
        let refs: BTreeSet<&String> = [&demand[c.i], &demand[c.j]]
            .into_iter()
            .flat_map(|w| [&w.a.pad, &w.b.pad])
            .flatten()
            .map(|(r, _)| r)
            .collect();
        for r in refs {
            *by_part.entry(r.clone()).or_default() += 1;
        }
    }
    let mut pair_list: Vec<_> = pairs.into_iter().collect();
    pair_list.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(&b.0)));
    let top_pairs: Vec<Value> = pair_list
        .iter()
        .take(10)
        .map(|((a, b), (n, at))| json!({ "nets": [a, b], "crossings": n, "at": [round3(at.0), round3(at.1)] }))
        .collect();
    let blocked_per_layer: BTreeMap<&String, usize> = layers.iter().enumerate().map(|(l, name)| (name, blocks.iter().filter(|b| b[l] > 0).count())).collect();
    let blocked_everywhere: Vec<Value> = demand
        .iter()
        .zip(&blocks)
        .filter(|(_, b)| b.iter().all(|&n| n > 0))
        .take(10)
        .map(|(w, _)| airwire_json(w))
        .collect();
    let blocked_everywhere_count = blocks.iter().filter(|b| b.iter().all(|&n| n > 0)).count();
    // Review H3: an open airwire blocked on every layer by other nets'
    // copper needs those nets moved; name them as rip-up candidates (plane
    // nets excluded: their copper is fan-out, kept by rip_up_nets' walk).
    let mut blockers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut blocked_nets: BTreeSet<String> = BTreeSet::new();
    for (w, b) in demand.iter().zip(&blocks) {
        if b.iter().all(|&n| n > 0) {
            blocked_nets.insert(w.net.clone());
            for net in crossings::blocking_nets(w, &tracks, &layers) {
                if !model.plane.nets.is_plane(&net) {
                    blockers.entry(net).or_default().insert(w.net.clone());
                }
            }
        }
    }
    // Ranked: signal nets before supply nets (review Low 10: ripping +5V to
    // free a signal is a last resort), then by how many open airwires each
    // blocks.
    let supply = crate::tools::pcb_routing::supply_like;
    // A net whose copper is locked is ranked last: rip_up_nets keeps
    // locked copper unless include_locked (re-review Low).
    let locked_nets: BTreeSet<&str> = model.tracks.iter().filter(|t| t.locked).filter_map(|t| t.seg.net.as_deref()).collect();
    let locked = |net: &str| locked_nets.contains(net);
    // Pass 27 (N1): the advice must converge. Protected blockers (locked
    // copper, a differential pair half, a USB net) are never proposed, only
    // listed; nets the last round had routed are not proposed again; an
    // airwire gets one rip-up round; and when the open set did not shrink
    // since the last call (`previous_state`), the pre-check says stop.
    let pair_nets: BTreeSet<String> = crate::tools::route_verdict::name_pairs(&model.nets).into_iter().flatten().collect();
    let protected = |net: &str| -> Option<&'static str> {
        if options.replayed.contains(net) {
            Some("replayed")
        } else if locked(net) {
            Some("locked")
        } else if pair_nets.contains(net) || net.to_ascii_uppercase().contains("USB") {
            Some("pair")
        } else {
            None
        }
    };
    let prev = options.previous.as_ref();
    let prev_list = |key: &str| -> BTreeSet<String> {
        prev.and_then(|p| p[key].as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
    };
    let prev_open = prev_list("open_nets");
    let mut recently_routed = prev_list("ripped");
    recently_routed.extend(prev_list("then_route_group"));
    let prev_blocked = prev_list("blocked_nets");
    let prev_round = prev.and_then(|p| p["round"].as_u64()).unwrap_or(0);
    let open_now: BTreeSet<String> = demand.iter().map(|w| w.net.clone()).collect();
    // A real reroute happened since the last round: an import (the route
    // log), or a caller's previous_state saying `rerouted: true`. A missing
    // field is "nothing ran", as the ladder reads it (RN2, review D5): the
    // reply's own rip_up_state says `rerouted: false`, so an echo of it
    // after nothing ran is no round. Two pre-checks with nothing done in
    // between never stall (review P2), on both paths.
    let rerouted = prev.is_some_and(|p| p["rerouted"].as_bool().unwrap_or(false));
    // Progress is by sets, not counts: some net closed and none opened.
    let shrunk = open_now.is_subset(&prev_open) && open_now.len() < prev_open.len();
    // Pass 28, F4: a round is a rip-up round only when something was ripped
    // since the last check (the route log knows; an echoed previous_state is
    // taken as one, since it is passed after following the advice).
    let ripped_since = prev_list("ripped_since");
    let rip_round_done = rerouted && (!ripped_since.is_empty() || prev.is_some_and(|p| p.get("ripped_since").is_none()));
    // A grouped pass (no rip-up) that left the blocked airwires open: the
    // fallback the last check named now applies, once.
    // Pass 35: a resample round (the whole-board sample the last check
    // offered) is a new sample from the start, not a round on this board:
    // neither a failed grouped pass nor a round to undo.
    let resample_round = options.ladder.resample.as_ref().is_some_and(|r| r.just_sampled);
    let grouped_failed = rerouted && !resample_round && !rip_round_done && !prev_open.is_empty() && !shrunk && !blocked_nets.is_empty();
    // Pass 28, F1: back in a board state from which a rip-up round was
    // tried and undone: those nets are not proposed again, and with the
    // airwires still blocked the advice is stop.
    //
    // Review M3: the route log carries `tried` across edits that are not a
    // new round, with its basis; it holds while the basis does.
    let (tried, tried_note) = carried_tried(model, prev, prev_list("tried"), &open_now, &blocked_nets);
    let back_at_tried_state = !tried.is_empty() && !blocked_nets.is_empty();
    let stalled = (rip_round_done && !prev_open.is_empty() && !shrunk && !blocked_nets.is_empty()) || back_at_tried_state;
    let list = |s: &BTreeSet<String>| -> String { s.iter().take(8).cloned().collect::<Vec<_>>().join(", ") };
    // Kept across an edit (M3): the board is not that state, only equal in
    // what decides the round; say so.
    let carried = prev.is_some_and(|p| p.get("tried_basis").is_some());
    let stop_reason = if back_at_tried_state && carried {
        format!("the rip-up and reroute of {} were tried and undone from a board that differs from this one only in what cannot change that round (rip_up_state.tried_note); proposing them again would repeat it", list(&tried))
    } else if back_at_tried_state {
        format!("the board is back in a state from which the rip-up and reroute of {} were tried and undone; proposing them again would repeat that round", list(&tried))
    } else if ripped_since.is_empty() {
        "the last rip-up and reroute did not shrink the open set".to_string()
    } else {
        format!("the last round (ripped {}, then rerouted) did not shrink the open set", list(&ripped_since))
    };
    // A round that made it worse: more nets open after the reroute than
    // before (re-review R3). Undo it before anything else.
    let newly_open: BTreeSet<String> = open_now.difference(&prev_open).cloned().collect();
    let worse = rerouted && !resample_round && !prev_open.is_empty() && open_now.len() > prev_open.len();
    let state_source = prev.and_then(|p| p["source"].as_str().map(str::to_string)).unwrap_or_else(|| "none".to_string());
    let stale = state_source == "route_log_stale";
    let prev_ripped = prev_list("ripped");
    let prev_blocked = if rip_round_done { prev_blocked } else { BTreeSet::new() };
    let mut rip_up_candidates: Vec<(String, BTreeSet<String>)> = Vec::new();
    let mut protected_blockers: Vec<Value> = Vec::new();
    let mut recent_blockers: Vec<String> = Vec::new();
    for (net, blocks) in blockers {
        if let Some(why) = protected(&net) {
            protected_blockers.push(json!({"net": net, "protected": why, "blocks": blocks}));
            continue;
        }
        if recently_routed.contains(&net) || tried.contains(&net) {
            recent_blockers.push(net);
            continue;
        }
        // One rip-up round per airwire.
        let fresh: BTreeSet<String> = blocks.into_iter().filter(|b| !prev_blocked.contains(b)).collect();
        if !fresh.is_empty() {
            rip_up_candidates.push((net, fresh));
        }
    }
    rip_up_candidates.sort_by(|a, b| supply(&a.0).cmp(&supply(&b.0)).then(b.1.len().cmp(&a.1.len())).then(a.0.cmp(&b.0)));
    rip_up_candidates.truncate(8);
    if stalled {
        rip_up_candidates.clear();
    }
    let hand_route: Vec<&Airwire> = demand.iter().zip(&blocks).filter(|(w, b)| b.iter().all(|&n| n > 0) && (stalled || prev_blocked.contains(&w.net))).map(|(w, _)| w).collect();
    if blocked_everywhere_count > 0 {
        reasons.push(Reason {
            metric: "crossings",
            level: "tight",
            threshold: "crossings.blocked_everywhere",
            detail: format!(
                "{blocked_everywhere_count} open airwire(s) ({}) cross other nets' existing copper on every routing layer; a router must detour round it{}",
                blocked_nets.iter().take(6).cloned().collect::<Vec<_>>().join(", "),
                if stalled {
                    format!("; {stop_reason}: stop ripping up (needs_action[stop_rip_up])")
                } else if rip_up_candidates.is_empty() {
                    "; no blocker is left to rip up (locked, a protected pair, or routed in the last round): see needs_action".to_string()
                } else if grouped_failed {
                    format!("; the grouped pass left them open, so the fallback applies: rip up {}", rip_up_candidates.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>().join(", "))
                } else {
                    format!("; if a grouped pass does not route them, rip up {} (fallback)", rip_up_candidates.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>().join(", "))
                }
            ),
            measured: json!(blocked_everywhere_count),
        });
    }
    let vias_per_airwire = if e > 0 { plan.vias_estimate as f64 / e as f64 } else { 0.0 };
    if plan.colours as f64 > layers.len() as f64 + threshold("crossings.layers").value {
        reasons.push(Reason { metric: "crossings", level: "tight", threshold: "crossings.layers", detail: format!("the crossing graph needs {} colours (straight-line layers) and the board routes on {}", plan.colours, layers.len()), measured: json!(plan.colours) });
    }
    if e > 0 && k_over_e >= threshold("crossings.k_over_e").value {
        reasons.push(Reason { metric: "crossings", level: "tight", threshold: "crossings.k_over_e", detail: format!("{k} crossings over {e} airwires (K/E = {:.2})", k_over_e), measured: json!(round3(k_over_e)) });
    }
    if e > 0 && vias_per_airwire > threshold("crossings.vias").value {
        reasons.push(Reason { metric: "crossings", level: "tight", threshold: "crossings.vias", detail: format!("about {} vias for {e} airwires", plan.vias_estimate), measured: json!(round3(vias_per_airwire)) });
    }
    let crossings_json = json!({
        "airwires": e,
        "crossings": k,
        "k_over_e": round3(k_over_e),
        "layers_estimate": plan.colours,
        "vias_estimate": plan.vias_estimate,
        "end_vias": plan.end_vias,
        "unresolved_crossings": plan.unresolved_crossings,
        "smd_smd_airwires": demand.iter().filter(|w| w.smd_smd()).count(),
        "airwires_on_layer": layers.iter().enumerate().map(|(l, n)| (n.clone(), plan.layer_of.iter().filter(|&&x| x == l).count())).collect::<BTreeMap<_, _>>(),
        "crossing_existing_copper_per_layer": blocked_per_layer,
        "crossing_existing_copper_on_every_layer": blocked_everywhere_count,
        "crossing_existing_copper_on_every_layer_examples": blocked_everywhere,
        "worst_net_pairs": top_pairs,
        "crossings_by_part": top_n(&by_part, 10),
    });

    // 2. Escape.
    let mut packages = Vec::new();
    let mut part_frames: BTreeMap<String, (Pt, f64)> = BTreeMap::new();
    let mut by_footprint: BTreeMap<(String, i64, i64), Vec<&CopperPad>> = BTreeMap::new();
    for pad in &model.pads {
        let key = (pad.reference.clone(), (pad.footprint_center.0 * 1000.0).round() as i64, (pad.footprint_center.1 * 1000.0).round() as i64);
        by_footprint.entry(key).or_default().push(pad);
    }
    let demand_pads: BTreeSet<(String, String)> = demand.iter().flat_map(|w| [w.a.pad.clone(), w.b.pad.clone()]).flatten().collect();
    for ((reference, _, _), pads) in &by_footprint {
        let (centre, rotation) = (pads[0].footprint_center, pads[0].footprint_rotation);
        part_frames.insert(reference.clone(), (centre, rotation));
        if pads.iter().filter(|p| p.smd).count() < MIN_ESCAPE_PADS {
            continue;
        }
        let mut package_pads = Vec::new();
        let mut destinations = Vec::new();
        // Interior pads (centre pad, inner rows): not on the pad-centre box.
        let locals: Vec<Pt> = pads.iter().map(|p| to_local(p.center, centre, rotation)).collect();
        let (lx0, ly0, lx1, ly1) = locals.iter().fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), |(a, b, c, d), &(x, y)| (a.min(x), b.min(y), c.max(x), d.max(y)));
        let interior = |q: Pt| q.0 - lx0 > 0.05 && lx1 - q.0 > 0.05 && q.1 - ly0 > 0.05 && ly1 - q.1 > 0.05;
        for pad in pads {
            let relative = (pad.angle - rotation).to_radians();
            let (hw, hh) = (pad.size.0 / 2.0, pad.size.1 / 2.0);
            let half = ((hw * relative.cos()).abs() + (hh * relative.sin()).abs(), (hw * relative.sin()).abs() + (hh * relative.cos()).abs());
            let key = (pad.reference.clone(), pad.number.clone());
            let is_demand = demand_pads.contains(&key);
            // A connection to another pad of the same part on a shared layer
            // (a pin to its own exposed pad) is a direct stub inside the
            // part, not escape demand.
            // A connection to an interior pad of the same part (a pin to its
            // own exposed pad) is a direct stub, not escape demand, when both
            // are SMD on one layer and the straight stub crosses no pad of
            // another net. Anything else (pin to pin across the part, a
            // through-hole link) stays demand.
            let same_part_same_layer = |other: &AirwireEnd| {
                let Some((r, n)) = other.pad.as_ref() else { return false };
                if r != &pad.reference || !pad.smd || other.layers != EndLayers::One(pad.layer.to_string()) {
                    return false;
                }
                let Some(target) = pads.iter().find(|q| &q.number == n && (q.center.0 - other.at.0).hypot(q.center.1 - other.at.1) < 1e-3) else { return false };
                // One end must be interior (the stub runs from the pin inward).
                if !target.smd || !(interior(to_local(target.center, centre, rotation)) || interior(to_local(pad.center, centre, rotation))) {
                    return false;
                }
                let steps = (((other.at.0 - pad.center.0).hypot(other.at.1 - pad.center.1)) / 0.02).ceil().max(1.0) as usize;
                !pads.iter().filter(|q| q.net != pad.net && q.layer == pad.layer && q.smd).any(|q| {
                    (0..=steps).any(|k| {
                        let t = k as f64 / steps as f64;
                        let p = (pad.center.0 + t * (other.at.0 - pad.center.0), pad.center.1 + t * (other.at.1 - pad.center.1));
                        crate::tools::fanout::point_in_polygon(p, &q.outline)
                    })
                })
            };
            let far: Vec<Pt> = demand
                .iter()
                .filter_map(|w| {
                    let own = |end: &AirwireEnd| end.pad.as_ref() == Some(&key) && (end.at.0 - pad.center.0).hypot(end.at.1 - pad.center.1) < 1e-3;
                    if own(&w.a) {
                        Some(&w.b)
                    } else if own(&w.b) {
                        Some(&w.a)
                    } else {
                        None
                    }
                })
                .filter(|other| !same_part_same_layer(other))
                .map(|other| other.at)
                .map(|p| to_local(p, centre, rotation))
                .collect();
            package_pads.push(PackagePad {
                number: pad.number.clone(),
                net: pad.net.clone(),
                local: to_local(pad.center, centre, rotation),
                half,
                demand: is_demand && !far.is_empty(),
                round: pad.outline.len() > 4 && (pad.size.0 - pad.size.1).abs() <= 0.05 * pad.size.0.max(pad.size.1),
                rule: pad.net.as_deref().map(|n| rules.rule(n)),
            });
            destinations.push(far);
        }
        let package = Package { reference: reference.clone(), pads: package_pads, rotation };
        let (w, s) = dominant_rule(&package, rules);
        packages.push((escape::analyse_package(&package, &destinations, w, s, (rules.fab_w, rules.fab_s)), w, s));
    }
    let mut escape_json = Vec::new();
    for (report, w, s) in &packages {
        let (fw, fs) = (rules.fab_w.min(*w), rules.fab_s.min(*s));
        let over = |needed: Option<usize>| needed.is_none_or(|n| n > layers.len());
        // Doom only on the true lower bound (Tier 2 review H4); the row rule
        // and the channel assignment are estimates and give `tight`.
        let lb = report.layers_lower_bound;
        if lb.is_none_or(|n| n > proof_layers.len()) {
            reasons.push(Reason {
                metric: "escape",
                level: "doomed",
                threshold: "escape.layers",
                detail: match lb {
                    Some(n) => format!(
                        "{}: {} interior signal(s) must cross the pad ring, and its gaps carry {} even with traces necked to the fab minimum ({fw}/{fs} mm), so at least {n} signal layers are needed and the board has {} routable",
                        report.reference, report.interior_crossing_ring, report.ring_gap_capacity, proof_layers.len()
                    ),
                    None => format!("{}: inner rows cannot cross the ring on any number of layers at the fab minimum ({fw}/{fs} mm); needs via-in-pad/HDI or a finer process", report.reference),
                },
                measured: json!(lb),
            });
        } else if report.layers_needed.is_none_or(|n| n > proof_layers.len()) {
            reasons.push(Reason {
                metric: "escape",
                level: "tight",
                threshold: "escape.row_rule",
                detail: format!(
                    "{}: the escape estimate needs {} signal layers at the fab minimum ({fw}/{fs} mm) and the board has {}; the lower bound is {} layer(s), so it is not proven either way (dog-bones, routing two rows per layer, or a finer process may fit)",
                    report.reference,
                    report.layers_needed.map_or("more".to_string(), |n| n.to_string()),
                    proof_layers.len(),
                    lb.unwrap_or(0)
                ),
                measured: json!(report.layers_needed),
            });
        } else if let Some(needed) = report.layers_needed.filter(|&n| n > layers.len()) {
            reasons.push(Reason {
                metric: "escape",
                level: "tight",
                threshold: "escape.ambiguous_layers",
                detail: format!(
                    "{} needs {needed} signal layers to escape; that fits only if the poured signal-typed layer(s) {} are routed on",
                    report.reference,
                    ambiguous_used.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
                measured: json!(needed),
            });
        } else if report.needs_neck_down && over(report.layers_needed_at_class_rules) {
            reasons.push(Reason {
                metric: "escape",
                level: "tight",
                threshold: "escape.neck_down",
                detail: format!(
                    "{}: at the class rules ({w}/{s} mm) the escape needs {} signal layers; it fits in {} only with traces necked to the fab minimum ({fw}/{fs} mm) in the breakout",
                    report.reference,
                    report.layers_needed_at_class_rules.map_or("more".to_string(), |n| n.to_string()),
                    layers.len()
                ),
                measured: json!(report.layers_needed_at_class_rules),
            });
        }
        for side in &report.sides {
            if side.interior_assigned > 0 && (side.channel_utilization > threshold("escape.channel").value) {
                reasons.push(Reason { metric: "escape", level: "tight", threshold: "escape.channel", detail: format!("{} {} side: {} interior nets through {} channel(s)", report.reference, side.faces, side.interior_assigned, side.channel_total), measured: json!(side.channel_utilization) });
            }
            // Necking down in the breakout area is allowed
            // (`xilinx-ug1099-bga-design-rules`): only pads too close even
            // for fab-minimum traces make the board tight.
            let fab_pitch = rules.fab_w + rules.fab_s;
            if side.tightest_demand_pitch_mm.is_some_and(|p| p + 1e-9 < fab_pitch) {
                reasons.push(Reason { metric: "escape", level: "tight", threshold: "escape.fanout_pitch", detail: format!("{} {} side: neighbouring pads that both need a trace are {} mm apart; even fab-minimum traces need {} mm (their net classes need {} mm): stagger, swap pins or use a finer process", report.reference, side.faces, side.tightest_demand_pitch_mm.unwrap_or(0.0), round3(fab_pitch), side.needed_pitch_mm.unwrap_or(0.0)), measured: json!(side.tightest_demand_pitch_mm) });
            }
        }
        let mut value = serde_json::to_value(report).unwrap_or(Value::Null);
        value["rule"] = json!({ "track_mm": w, "clearance_mm": s });
        escape_json.push(value);
    }

    // 3a. Full-board cuts: the proof on the favourable layer set, the
    // advisory utilisation on the unfavourable one.
    let cuts = capacity::full_board_cuts(&board, &demand, &pitch, CUT_STEP_MM);
    let proof_cuts = if proof_differs {
        let proof_board = Board { layers: &proof_layers, edges: &edges, obstacles: &proof_obstacles, tracks: &tracks, raster: &raster, rules: cut_rules, straddlers: &straddlers };
        capacity::full_board_cuts(&proof_board, &demand, &pitch, CUT_STEP_MM)
    } else {
        cuts.clone()
    };
    let doomed_cuts: Vec<&capacity::Cut> = proof_cuts.iter().filter(|c| c.proves_doom()).collect();
    let worst_cuts: Vec<&capacity::Cut> = {
        let mut sorted: Vec<&capacity::Cut> = cuts.iter().filter(|c| c.demand_airwires > 0).collect();
        sorted.sort_by(|a, b| b.utilization.total_cmp(&a.utilization));
        sorted.into_iter().take(5).collect()
    };
    if let Some(worst) = doomed_cuts.iter().max_by(|a, b| a.lower_bound_utilization.total_cmp(&b.lower_bound_utilization)) {
        reasons.push(Reason {
            metric: "cuts",
            level: "doomed",
            threshold: "cut.lower_bound",
            detail: format!(
                "the {} line {}={} crosses the whole board; with existing copper kept, {} nets must cross it ({}) but it has {} lanes even at the fab minimum ({} at the class widths)",
                axis_name(worst.axis), if worst.axis == geom::Axis::Horizontal { "y" } else { "x" }, worst.at,
                worst.demand_nets_lower_bound, worst.lower_bound_nets.iter().take(6).cloned().collect::<Vec<_>>().join(", "),
                worst.capacity_lanes_at_fab_minimum, worst.capacity_lanes
            ),
            measured: json!(worst.lower_bound_utilization),
        });
    }
    if let Some(worst) = proof_cuts.iter().filter(|c| c.needs_neck_down()).max_by(|a, b| a.lower_bound_utilization.total_cmp(&b.lower_bound_utilization)).filter(|_| doomed_cuts.is_empty()) {
        reasons.push(Reason {
            metric: "cuts",
            level: "tight",
            threshold: "cut.neck_down",
            detail: format!(
                "the {} line {}={} crosses the whole board; with existing copper kept, {} nets must cross it ({}) and fit its {} lanes only with traces necked to the fab minimum ({} lanes at the class widths)",
                axis_name(worst.axis), if worst.axis == geom::Axis::Horizontal { "y" } else { "x" }, worst.at,
                worst.demand_nets_lower_bound, worst.lower_bound_nets.iter().take(6).cloned().collect::<Vec<_>>().join(", "),
                worst.capacity_lanes_at_fab_minimum, worst.capacity_lanes
            ),
            measured: json!(worst.lower_bound_utilization),
        });
    }
    if let Some(worst) = worst_cuts.first().filter(|c| c.utilization > threshold("cut.utilization").value && doomed_cuts.is_empty()) {
        reasons.push(Reason {
            metric: "cuts",
            level: "tight",
            threshold: "cut.utilization",
            detail: format!("{} cut at {}: {} airwires against {} lanes", axis_name(worst.axis), worst.at, worst.demand_airwires, worst.capacity_lanes),
            measured: json!(worst.utilization),
        });
    }

    // 3a'. Channels between parts, measured between their copper (pad
    // extents), not their courtyards: routes may run over a courtyard.
    let mut copper_boxes: BTreeMap<&str, ((f64, f64, f64, f64), usize)> = BTreeMap::new();
    for pad in &model.pads {
        let e = copper_boxes.entry(pad.reference.as_str()).or_insert(((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), 0));
        for &(x, y) in &pad.outline {
            e.0 = (e.0 .0.min(x), e.0 .1.min(y), e.0 .2.max(x), e.0 .3.max(y));
        }
        e.1 += 1;
    }
    let parts: Vec<PartBox> = copper_boxes
        .into_iter()
        .filter(|(r, _)| !r.is_empty())
        .map(|(reference, (bbox, pads))| PartBox { reference: reference.to_string(), bbox, pads })
        .collect();
    let channels = capacity::channel_cuts(&board, &demand, &pitch, &parts, CHANNEL_MAX_GAP_MM);
    // Informational only: a route can go round a channel, and when the gap
    // is the only way through, the full-board cut along the same line
    // already sees it (and proves doom if it does not fit).

    // 3b. Congestion grid.
    let congestion = capacity::congestion(&board, &demand, &pitch, options.cell_mm);
    if congestion.overflow_fraction > threshold("congestion.overflow").value {
        reasons.push(Reason {
            metric: "congestion",
            level: "tight",
            threshold: "congestion.overflow",
            detail: format!("{} of {} cells ({:.1} %) have more RUDY demand than free track", congestion.overflow_cells, congestion.cells, 100.0 * congestion.overflow_fraction),
            measured: json!(congestion.overflow_fraction),
        });
    }

    // 4. Density.
    let density = capacity::density(&board, &demand, &pitch, options.efficiency);
    if density.utilization > threshold("density.beyond_calibration").value {
        reasons.push(Reason { metric: "density", level: "tight", threshold: "density.beyond_calibration", detail: format!("wiring demand {} mm exceeds capacity {} mm at E = {}: denser than any board routed so far, not a proof", density.demand_mm, density.capacity_mm, options.efficiency), measured: json!(density.utilization) });
    } else if density.utilization > threshold("density.u_tight").value {
        reasons.push(Reason { metric: "density", level: "tight", threshold: "density.u_tight", detail: format!("wiring demand {} mm against capacity {} mm leaves less than 20 % spare (E = {})", density.demand_mm, density.capacity_mm, options.efficiency), measured: json!(density.utilization) });
    }

    // Pin density (informational, `cadence-burkhert-pcb-density-layer-count`).
    let pins = model.pads.len();
    let sides: BTreeSet<String> = model.parts.iter().map(|p| format!("{:?}", p.layer_side)).collect();
    let pin_density = json!({
        "pins": pins,
        "board_area_mm2": round3(board_area),
        "pins_per_cm2": if board_area > 0.0 { round3(pins as f64 / (board_area / 100.0)) } else { 0.0 },
        "pins_per_in2": if board_area > 0.0 { round3(pins as f64 / (board_area / 645.16)) } else { 0.0 },
        "sides_with_parts": sides.len(),
        "note": "informational, no sourced threshold: \"The first metric that comes to mind for PCB circuit density is the number of pins per square inch\" (cadence-burkhert-pcb-density-layer-count); compare with earlier boards",
    });

    // Rotation what-ifs for the parts most involved in crossings.
    let rotation_hints = rotation_hints(&demand, &by_part, &part_frames, &by_footprint, k);

    // Plane opens no autoroute makes (whole board only: a group pre-check is
    // about the group's routes; they are still reported).
    if !open_plane_pads.is_empty() {
        reasons.push(Reason {
            metric: "planes",
            level: "tight",
            threshold: "planes.unconnected_pads",
            detail: format!(
                "{} pad(s) of nets left to their planes have no way down ({}{}); export_specctra_dsn leaves those nets out of the routing job, so they stay open after any autoroute: fan them out first",
                open_plane_pads.len(),
                open_plane_pads.iter().take(8).map(|p| format!("{} ({})", p.pad, p.net)).collect::<Vec<_>>().join(", "),
                if open_plane_pads.len() > 8 { ", …" } else { "" }
            ),
            measured: json!(open_plane_pads.len()),
        });
    }
    let fill_issues: Vec<&crate::tools::plane_status::PlaneNet> =
        model.plane.nets.nets.values().filter(|n| model.plane.nets.not_demand(&n.net) && n.fill_issue.is_some()).collect();
    if !fill_issues.is_empty() {
        reasons.push(Reason {
            metric: "planes",
            level: "tight",
            threshold: "planes.split_or_unfilled",
            detail: fill_issues.iter().filter_map(|n| n.fill_issue.as_ref().map(|f| f.detail.clone())).collect::<Vec<_>>().join("; "),
            measured: json!(fill_issues.len()),
        });
    }
    // KiCad's airwires on plane nets left to their planes that no open pad
    // explains: an open between plane pieces, or a via in a void.
    let open_names: BTreeSet<(String, String)> = open_plane_pads.iter().map(|p| (p.pad.clone(), p.net.clone())).collect();
    let unexplained: Vec<&Airwire> = if options.kicad_airwires {
        all_airwires
            .iter()
            .filter(|w| model.plane.nets.not_demand(&w.net))
            .filter(|w| {
                ![&w.a, &w.b].iter().any(|e| {
                    e.pad.as_ref().is_some_and(|(r, n)| open_names.contains(&(format!("{r}.{n}"), w.net.clone())))
                        // An end on an excepted island's copper (a track end,
                        // its pad centre): that island explains it, counted
                        // once under connect_excepted_pads (re-review Low).
                        || open_plane_pads.iter().any(|p| p.net == w.net && p.island_points.iter().any(|q| (q.0 - e.at.0).hypot(q.1 - e.at.1) < 0.01))
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    // An airwire on a net whose plane is split is explained by the split
    // (counted once, under join_plane_pieces; re-review Low).
    let unexplained_rest: Vec<&&Airwire> = unexplained.iter().filter(|w| !fill_issues.iter().any(|n| n.net == w.net)).collect();
    if !unexplained_rest.is_empty() {
        reasons.push(Reason {
            metric: "planes",
            level: "tight",
            threshold: "planes.unexplained_airwires",
            detail: format!(
                "{} KiCad airwire(s) on plane nets ({}) are explained by no open plane pad: the plane is open at a via or across a keep-out; see needs_action",
                unexplained_rest.len(),
                unexplained_rest.iter().map(|w| w.net.clone()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
            ),
            measured: json!(unexplained_rest.len()),
        });
    }
    // Plane nets the export keeps in the job (mixed pour, no inner plane):
    // their open pads are joined by the routed traces (Pass 26 review M-A).
    let kept_open: Vec<&crate::tools::plane_status::PlanePad> = model
        .plane
        .pads
        .iter()
        .filter(|p| p.state == "unconnected" && model.plane.nets.is_plane(&p.net) && !model.plane.nets.not_demand(&p.net))
        .collect();

    // Pads joined against the own-via rule (re-review N5): fanout_to_plane
    // gives them a via of their own.
    if !rule_failing_plane_pads.is_empty() {
        reasons.push(Reason {
            metric: "planes",
            level: "tight",
            threshold: "planes.rule_failing_pads",
            detail: format!(
                "{} plane pad(s) are joined to their plane against the own-via rule ({}{}): fanout_to_plane gives each a via of its own",
                rule_failing_plane_pads.len(),
                rule_failing_plane_pads.iter().take(8).map(|p| format!("{} ({})", p.pad, p.connection)).collect::<Vec<_>>().join(", "),
                if rule_failing_plane_pads.len() > 8 { ", …" } else { "" }
            ),
            measured: json!(rule_failing_plane_pads.len()),
        });
    }

    // Verdict.
    let verdict = if reasons.iter().any(|r| r.level == "doomed") {
        "doomed"
    } else if reasons.iter().any(|r| r.level == "tight") {
        "tight"
    } else {
        "fine"
    };
    let worst_nets = worst_nets(&demand, &crossing_list, worst_cuts.first().copied(), &congestion);
    // What the AI must act on, first: decision-ready, each with the tool.
    let mut needs_action: Vec<Value> = Vec::new();
    let (excepted_open, fan_open): (Vec<&&crate::tools::plane_status::PlanePad>, Vec<&&crate::tools::plane_status::PlanePad>) =
        open_plane_pads.iter().partition(|p| crate::tools::plane_status::is_excepted_open(p.state));
    let (tht_open, smd_open): (Vec<&&crate::tools::plane_status::PlanePad>, Vec<&&crate::tools::plane_status::PlanePad>) =
        fan_open.into_iter().partition(|p| p.connection == "off_plane_fill");
    let shown = if options.verbose { usize::MAX } else { ACTION_PADS_SHOWN };
    let pad_rows = |pads: &[&crate::tools::plane_status::PlanePad]| -> Value {
        json!(pads.iter().take(shown).map(|p| json!({"pad": p.pad, "net": p.net, "at": p.at})).collect::<Vec<_>>())
    };
    let smd_open: Vec<&crate::tools::plane_status::PlanePad> = smd_open.into_iter().copied().collect();
    let tht_open: Vec<&crate::tools::plane_status::PlanePad> = tht_open.into_iter().copied().collect();
    if !smd_open.is_empty() {
        needs_action.push(json!({
            "action": "fan_out_plane_pads",
            "tool": "fanout_to_plane",
            "count": smd_open.len(),
            "pads": pad_rows(&smd_open),
            "why": "these nets are left to their planes (export_specctra_dsn drops them from the routing job), so a pad with no way down stays open after routing. For a pad fanout_to_plane already reported no_site, follow its site_advice (a rip-up checked against every site, or a part to move) rather than fanning out again",
        }));
    }
    if !excepted_open.is_empty() {
        needs_action.push(json!({
            "action": "connect_excepted_pads",
            "tool": "route_path",
            "count": excepted_open.len(),
            "pads": excepted_open.iter().take(shown).map(|p| json!({"pad": p.pad, "net": p.net, "at": p.at, "state": p.state, "isolated": p.state == "excepted_island", "exception": p.exception})).collect::<Vec<_>>(),
            "why": "an intent exception covers these pads, so no via is planned, but they have no copper yet (excepted_unconnected) or their copper is an isolated island that reaches no plane fill or joined pad of the net (excepted_island); the export leaves their net to its plane, so the autorouter is not given them: route each on as its exception says (route_path), then check again",
        }));
    }
    if !rule_failing_plane_pads.is_empty() {
        needs_action.push(json!({
            "action": "fix_plane_rule_pads",
            "tool": "fanout_to_plane",
            "count": rule_failing_plane_pads.len(),
            "pads": rule_failing_plane_pads.iter().take(shown).map(|p| json!({"pad": p.pad, "net": p.net, "at": p.at, "connection": p.connection})).collect::<Vec<_>>(),
            "why": "joined to the plane against the own-via rule (a daisy chain, a long stub, a forbidden shared via): fanout_to_plane plans a via of its own for each; a pad it reports no_site needs a part move or an intent exception with its source",
        }));
    }
    if !tht_open.is_empty() {
        needs_action.push(json!({
            "action": "join_through_hole_pads_to_plane",
            "tool": "route_path",
            "count": tht_open.len(),
            "pads": pad_rows(&tht_open),
            "why": "through-hole pads the plane's fill does not reach (fanout_to_plane drops no via for them): join each with a short track to a plane via, or let the pour reach it",
        }));
    }
    for net in &fill_issues {
        let Some(issue) = &net.fill_issue else { continue };
        let between: Vec<Value> = unexplained.iter().filter(|w| w.net == net.net).take(shown).map(|w| airwire_json(w)).collect();
        needs_action.push(json!({
            "action": issue.action,
            "tool": if issue.action == "refill_zones" { "refill_zones" } else { "route_path" },
            "net": net.net,
            "pieces": issue.pieces,
            "airwires_between": between,
            "why": issue.detail,
        }));
    }
    if !unexplained_rest.is_empty() {
        needs_action.push(json!({
            "action": "check_plane_connectivity",
            "tool": "check_design_intent",
            "count": unexplained_rest.len(),
            "airwires": unexplained_rest.iter().take(shown).map(|w| airwire_json(w)).collect::<Vec<_>>(),
            "why": "KiCad reports these plane-net connections open, and no open pad explains them: a via in a pour void, a keep-out across the plane, or pieces the fill check could not see; add a stitching via or track, or fix the keep-out, then refill",
        }));
    }
    // A kept net with no inner plane (an outer-only pour, e.g. a 2-layer
    // board's bottom GND): fanout_to_plane drops vias only to inner planes, so
    // name what works (final check, Low).
    let no_inner = |net: &str| model.plane.nets.nets.get(net).is_some_and(|n| n.disposition == crate::tools::plane_status::Disposition::KeptNoInnerPlane);
    let (outer_open, kept_open): (Vec<&crate::tools::plane_status::PlanePad>, Vec<&crate::tools::plane_status::PlanePad>) = kept_open.into_iter().partition(|p| no_inner(&p.net));
    if !outer_open.is_empty() {
        needs_action.push(json!({
            "action": "join_outer_plane_pads",
            "tool": "route_path",
            "count": outer_open.len(),
            "pads": pad_rows(&outer_open),
            "why": "these plane nets have no inner plane, only an outer-layer pour, and fanout_to_plane drops vias only to inner planes. Join each pad to the pour with route_path (a short track and a via to the pour's layer), or, if the board has no plane by design, declare the no_plane intent exception with its source (set_design_intent). export_specctra_dsn leaves these pads out of the job; routes that join plane pads by traces are rejected",
        }));
    }
    // Vias of a plane net that its fill does not reach (re-review Low 9).
    let off_vias: Vec<Value> = model
        .plane
        .nets
        .nets
        .values()
        .flat_map(|n| n.off_plane.iter().filter(|d| d.kind == "via").map(move |d| json!({"net": n.net, "at": d.at})))
        .collect();
    if !off_vias.is_empty() {
        needs_action.push(json!({
            "action": "join_off_plane_vias",
            "tool": "route_path",
            "count": off_vias.len(),
            "vias": off_vias.iter().take(shown).cloned().collect::<Vec<_>>(),
            "why": "vias of a plane net that its fill does not reach (a void, or off the pour): join each to the plane with a short track to a plane via, move it onto the fill, or delete it (delete_vias) if nothing uses it",
        }));
    }
    if !kept_open.is_empty() {
        needs_action.push(json!({
            "action": "fan_out_kept_plane_net_pads",
            "tool": "fanout_to_plane",
            "count": kept_open.len(),
            "pads": pad_rows(&kept_open),
            "why": "these plane nets stay in the routing job (a mixed-layer pour, or no inner plane), but export_specctra_dsn leaves these pads out of it: apply_specctra_ses rejects routes that join plane pads by traces (the own-via rule). Fan them out, or declare an intent exception with its source",
        }));
    }
    let mut group_nets: BTreeSet<String> = blocked_nets.clone();
    group_nets.extend(rip_up_candidates.iter().map(|(n, _)| n.clone()));
    let part_moves: Vec<Value> = {
        let mut parts: BTreeMap<String, usize> = BTreeMap::new();
        for w in &hand_route {
            for e in [&w.a, &w.b] {
                if let Some((r, _)) = &e.pad {
                    *parts.entry(r.clone()).or_default() += by_part.get(r).copied().unwrap_or(0) + 1;
                }
            }
        }
        top_n(&parts, 4)
    };
    // The undo route of the last round (re-review R3, Pass 28 F2): the
    // checkpoint rip_up_nets or apply_specctra_ses took before the round,
    // which restore_checkpoint puts back into the open board (a tool the AI
    // can call); else the user's Ctrl-Z, with the count the logged calls
    // added (refill_zones included), or "at least" when one is not known.
    let calls_since: Vec<Value> = prev.and_then(|p| p["calls_since"].as_array().cloned()).unwrap_or_default();
    let undo_known: u64 = calls_since.iter().filter_map(|c| c["undo_entries"].as_u64()).sum();
    let undo_unknown: Vec<String> = calls_since.iter().filter(|c| c["undo_entries"].is_null()).filter_map(|c| c["call"].as_str().map(str::to_string)).collect::<BTreeSet<_>>().into_iter().collect();
    let oldest_entry = calls_since.iter().find(|c| c["undo_entries"].as_u64().unwrap_or(1) > 0).and_then(|c| c["last_entry"].as_str().map(str::to_string));
    let checkpoint = calls_since.iter().find_map(|c| c["checkpoint"].as_str().map(str::to_string));
    let ctrl_z = if undo_unknown.is_empty() {
        format!(
            "ask the user to press Ctrl-Z {undo_known} time{} in the KiCad PCB editor{}",
            if undo_known == 1 { "" } else { "s" },
            oldest_entry.as_ref().map(|e| format!(" (the last one undoes '{e}')")).unwrap_or_default()
        )
    } else {
        format!(
            "ask the user to undo in the KiCad PCB editor (Edit > Undo) until {} is undone: at least {undo_known} Ctrl-Z, plus those of {} (not known)",
            oldest_entry.as_ref().map(|e| format!("'{e}'")).unwrap_or_else(|| "the round".into()),
            undo_unknown.join(", ")
        )
    };
    // Pass 29 review, H1: Ctrl-Z undoes a swap on the board only.
    let ctrl_z = if calls_since.iter().any(|c| c["call"] == "apply_pin_swaps") {
        format!("{ctrl_z}; this also undoes 'Swap pins' on the board only and leaves the schematic swapped, so prefer restore_checkpoint, which restores both")
    } else {
        ctrl_z
    };
    let undo_text = match &checkpoint {
        Some(id) => format!("call restore_checkpoint with checkpoint '{id}' (taken just before the round; it reloads the open board in KiCad, no restart), or {ctrl_z}"),
        None => format!("no checkpoint was taken before the round, so {ctrl_z}"),
    };
    if worse {
        needs_action.push(json!({
            "action": "undo_last_round",
            "tool": if checkpoint.is_some() { "restore_checkpoint" } else { "the user (Ctrl-Z in KiCad)" },
            "checkpoint": checkpoint,
            "user_alternative": ctrl_z,
            "open_nets_before": prev_open.len(),
            "open_nets_now": open_now.len(),
            "newly_open": newly_open,
            "undo_entries": undo_known,
            "undo_entries_unknown_for": undo_unknown,
            "calls_since_last_check": calls_since,
            "why": format!("the last round opened more nets than it closed; {undo_text}, back to the {} open net(s), then check again (the route log then knows the board is back and does not propose that round again). Route by hand only after that", prev_open.len()),
        }));
    }
    if stalled {
        needs_action.push(json!({
            "action": "stop_rip_up",
            "tool": "route_path",
            "open_nets_before": prev_open.len(),
            "open_nets_now": open_now.len(),
            "route_by_hand": hand_route.iter().take(shown).map(|w| airwire_json(w)).collect::<Vec<_>>(),
            "move_parts": part_moves,
            // Filled by the handler from the pin-swap optimiser (Pass 29).
            "pin_swap": Value::Null,
            "why": format!("{stop_reason}; another round would rip up nets that were just routed. Route these airwires by hand with route_path, or move one of the parts named, then check again"),
            "tried_from_this_state": tried,
        }));
    } else {
        if !hand_route.is_empty() {
            needs_action.push(json!({
                "action": "route_by_hand",
                "tool": "route_path",
                "airwires": hand_route.iter().take(shown).map(|w| airwire_json(w)).collect::<Vec<_>>(),
                "move_parts": part_moves,
                "why": "these airwires already had their rip-up round; route them by hand with route_path, or move a part",
            }));
        }
        if !rip_up_candidates.is_empty() {
            needs_action.push(json!({
                "action": "rip_up_and_reroute",
                "tool": "rip_up_nets",
                "fallback_for": if grouped_failed {
                    "the grouped pass the last check advised, which left these airwires open (it ripped nothing): this round applies now"
                } else {
                    "the grouped pass in the recommendation: use it only if that pass leaves these airwires open"
                },
                "rip_up_nets": rip_up_candidates.iter().map(|(n, blocks)| json!({"net": n, "blocks": blocks, "supply": supply(n)})).collect::<Vec<_>>(),
                "then_route_group": group_nets,
                "protected_blockers": protected_blockers,
                "recently_routed_blockers": recent_blockers,
                "why": "these open airwires cross other nets' copper on every routing layer; rip up the blockers (supply: true marks a power or ground trunk: last resort), dry run first, route then_route_group in one grouped pass, then call check_routability again: it reads what rip_up_nets and apply_specctra_ses did from the board's route log, so the next advice knows this round",
            }));
        } else if !blocked_nets.is_empty() && hand_route.is_empty() {
            needs_action.push(json!({
                "action": "blocked_by_protected_or_recent_nets",
                "tool": "route_path",
                "airwires": demand.iter().zip(&blocks).filter(|(_, b)| b.iter().all(|&n| n > 0)).take(shown).map(|(w, _)| airwire_json(w)).collect::<Vec<_>>(),
                "protected_blockers": protected_blockers,
                "recently_routed_blockers": recent_blockers,
                "why": "every net that blocks these airwires is locked, a protected pair, or was routed in the last round; route them by hand with route_path, or move a part",
            }));
        }
    }
    // Pass 32 (#9): an open net the last reroute left open, with no airwire
    // blocked on every layer and nothing to rip up for it: name the way
    // forward (route it with the nets sharing its parts; or the plane vias
    // that fence its only lane).
    // Review M2: the candidates are the nets the last import had in its job
    // and left open (the route log's `import_open`), not every open net, and
    // there is no cap on how many are open; the first few are shown.
    let import_open = prev_list("import_open");
    // Pass 34 review M1/M2: the tiebreak ladder's memory, per rung and keyed
    // by the rung's basis, derived from the whole route log (`ladder`).
    let ladder_mem = &options.ladder;
    let tried_neighbours = ladder_mem.tried_neighbour_nets();
    let lone_open: BTreeSet<String> = if rerouted && !stalled && !worse && verdict != "doomed" {
        open_now.intersection(&import_open).filter(|n| !blocked_nets.contains(*n)).cloned().collect()
    } else {
        BTreeSet::new()
    };
    let lone_actions: Vec<Value> = if lone_open.is_empty() {
        Vec::new()
    } else {
        let shown: BTreeSet<&String> = lone_open.iter().take(LONE_NETS).collect();
        let open: Vec<&Airwire> = demand.iter().filter(|w| shown.contains(&w.net)).take(LONE_AIRWIRES).collect();
        let pair = |n: &str| pair_nets.contains(n) || n.to_ascii_uppercase().contains("USB");
        let supply_net = |n: &str| (supply(n) || options.power_nets.contains(n)) && !model.plane.nets.is_plane(n);
        let same_job = |group: &BTreeSet<String>, rip: &BTreeSet<String>| -> bool {
            options.ladder.tried.iter().any(|t| {
                // Review M2: on its own whole-board sample, or the same rest.
                t.own_held
                    && t.same_sample_or_rest(model, &options.ladder.sample, rip)
                    && t.rung.order_seed == 0
                    && t.rung.kind != "resample"
                    && t.rung.nets.iter().cloned().collect::<BTreeSet<String>>() == *group
                    && t.bases.contains(&ladder::basis_after_rip(model, &ladder::basis_nets(&t.rung.kind, &t.rung.nets, &t.rung.rip), rip))
            })
        };
        let ctx = lone::LoneContext { pair: &pair, locked: &locked, supply: &supply_net, lock_routing: &options.lock_routing_nets, tried: &tried_neighbours, same_job: &same_job, replayed: &options.replayed };
        lone::actions(model, rules, &open, &layers, &ctx)
    };
    needs_action.extend(lone_actions.iter().cloned());
    // Review L4: the lone advice covers the first LONE_NETS nets and
    // LONE_AIRWIRES airwires; the nets past the cap are named, not dropped.
    let lone_covered: BTreeSet<String> = lone_actions
        .iter()
        .flat_map(|a| {
            let mut v: Vec<String> = a["nets"].as_array().into_iter().flatten().chain(a["then_route_group"].as_array().into_iter().flatten()).filter_map(|n| n.as_str().map(str::to_string)).collect();
            v.extend(a["net"].as_str().map(str::to_string));
            v.extend(a["airwires"].as_array().into_iter().flatten().filter_map(|w| w["net"].as_str().map(str::to_string)));
            v
        })
        .collect();
    let lone_not_shown: Vec<String> = lone_open.iter().filter(|n| !lone_covered.contains(*n)).cloned().collect();
    // The lone actions' group in Pass 31's `tiebreak` shape (wired below,
    // Pass 34: it is the tiebreak on a tight verdict, rip-up first).
    let lone_tiebreak: Option<Value> = lone::tiebreak_group(&lone_actions);
    // Review M1 (Pass 35): `lead_resample` when the whole-board resample is
    // the tiebreak: the stop sentence is then its fallback (the stop_rip_up
    // row carries `fallback_for`), never the first thing said.
    let actions_first = |rest: String, lead_resample: bool| -> String {
        let mut first = Vec::new();
        if !open_plane_pads.is_empty() {
            first.push(format!(
                "First connect the {} plane pad(s) with no way down (needs_action: {}); no autoroute connects them.",
                open_plane_pads.len(),
                [(!smd_open.is_empty(), "fan_out_plane_pads"), (!tht_open.is_empty(), "join_through_hole_pads_to_plane"), (!excepted_open.is_empty(), "connect_excepted_pads")]
                    .iter()
                    .filter(|(on, _)| *on)
                    .map(|(_, a)| *a)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for net in &fill_issues {
            if let Some(issue) = &net.fill_issue {
                first.push(format!("{} (needs_action[{}]).", issue.detail, issue.action));
            }
        }
        if !unexplained_rest.is_empty() {
            first.push(format!("{} KiCad airwire(s) on plane nets have no open pad behind them (needs_action[check_plane_connectivity]).", unexplained_rest.len()));
        }
        if worse {
            first.push(format!(
                "Undo the last round first: it made things worse ({} open nets before, {} now; newly open: {}): {undo_text} (needs_action[undo_last_round]).",
                prev_open.len(),
                open_now.len(),
                newly_open.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if stalled && !lead_resample {
            first.push(format!(
                "Stop ripping up: {stop_reason} ({} open nets before, {} now); {}route the blocked airwires by hand with route_path or move a part (needs_action[stop_rip_up]).",
                prev_open.len(),
                open_now.len(),
                if worse { "after the undo, " } else { "" }
            ));
        }
        if grouped_failed && !rip_up_candidates.is_empty() && !worse {
            first.push(format!(
                "The grouped pass left the airwires blocked on every layer open ({} open nets before, {} now; nothing was ripped up), so the fallback the last check named applies now: rip up {} (dry run first) and route them with then_route_group in one pass (needs_action[rip_up_and_reroute]), then check again.",
                prev_open.len(),
                open_now.len(),
                rip_up_candidates.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>().join(", ")
            ));
        }
        if !rule_failing_plane_pads.is_empty() {
            first.push(format!("Fix the {} plane pad(s) joined against the own-via rule (needs_action[fix_plane_rule_pads]).", rule_failing_plane_pads.len()));
        }
        let mut text = if first.is_empty() { rest } else { format!("{} {rest}", first.join(" ")) };
        if !rip_up_candidates.is_empty() && !grouped_failed {
            text.push_str(&format!(
                " If that pass leaves the airwires blocked on every layer ({}) open, the fallback is to rip up {} and route them together (needs_action[rip_up_and_reroute]); then call again (the route log remembers the round).",
                blocked_nets.iter().cloned().collect::<Vec<_>>().join(", "),
                rip_up_candidates.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>().join(", ")
            ));
        }
        text
    };
    let tiebreak_group: BTreeSet<String> = worst_nets.iter().cloned().chain(blocked_nets.iter().cloned()).collect();
    // Pass 31 (board run #11): the tiebreak group as data, so a script does
    // not parse the sentence; set exactly when the recommendation below is
    // the tight tiebreak.
    // Pass 34 (merge hook, Pass 32 review L-e; board-run N4): the tiebreak
    // is set only on `tight` (never on `fine`). Its ladder, by the route log:
    // the lone group (rip-up first, `kind: neighbours`) when one fires, else
    // the plain group less the nets a plain pass already left open, else
    // none, with `tiebreak_exhausted` saying why and what is next.
    let tiebreak_applies = verdict == "tight" && !reasons.iter().all(|r| r.metric == "planes") && !(stalled || worse || (grouped_failed && !rip_up_candidates.is_empty()));
    // Review M1/M2 (agreed 2026-11-28 row 2): one rung is one job (kind,
    // group, rip set). Ladder: the lone group when it fires and is not
    // tried; else a neighbours rung offered earlier and not run yet (also
    // half way: its rip-up done, its import not); else the plain group if
    // not tried; else stop, only when every applicable rung has a tried
    // record (`tiebreak_exhausted` lists them).
    let empty: BTreeSet<String> = BTreeSet::new();
    let set = |v: &Value| -> BTreeSet<String> { v.as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect() };
    let rippable_locked = |rip: &BTreeSet<String>| rip.iter().any(|n| locked(n));
    let lone_rung: Option<(BTreeSet<String>, BTreeSet<String>)> = lone_tiebreak.as_ref().map(|t| (set(&t["nets"]), set(&t["rip_up"]["args"]["nets"])));
    let lone_tried = lone_rung.as_ref().and_then(|(n, r)| ladder_mem.tried_covering("neighbours", n, r));
    let carried: Option<&ladder::Offered> = ladder_mem.offered.iter().find(|o| o.rung.kind == "neighbours" && o.rung.nets.iter().any(|n| open_now.contains(n)) && ladder_mem.tried_covering("neighbours", &o.rung.nets.iter().cloned().collect(), &o.rung.rip.iter().cloned().collect()).is_none());
    let plain_nets: BTreeSet<String> = tiebreak_group.clone();
    let plain_tried = (!plain_nets.is_empty()).then(|| ladder_mem.tried_covering("plain", &plain_nets, &empty)).flatten();
    let neighbours_json = |nets: &BTreeSet<String>, rip: &BTreeSet<String>, in_progress: bool| -> Value {
        json!({
            "kind": "neighbours",
            "nets": nets,
            "rip_up": {"tool": "rip_up_nets", "args": {"nets": rip, "include_locked": rippable_locked(rip), "dry_run": true}},
            "export_args": { "nets": nets },
            "route_args": { "max_passes": 15 },
            "import_args": { "accept": "per_net" },
            "steps": ["rip_up_nets (dry run, then dry_run false)", "export_specctra_dsn", "route_specctra_dsn", "apply_specctra_ses"],
            "in_progress": in_progress,
            "steps_remaining": if in_progress { json!(["export_specctra_dsn", "route_specctra_dsn", "apply_specctra_ses"]) } else { json!(["rip_up_nets", "export_specctra_dsn", "route_specctra_dsn", "apply_specctra_ses"]) },
            "note": if in_progress {
                format!("in progress: the rip-up of {} is done (route log); next a grouped Freerouting pass of these nets: export_specctra_dsn with export_args, route_specctra_dsn with route_args, apply_specctra_ses with import_args", rip.iter().cloned().collect::<Vec<_>>().join(", "))
            } else {
                format!("first rip_up_nets of {} (rip_up.args), then a grouped Freerouting pass of these nets: export_specctra_dsn with export_args, route_specctra_dsn with route_args, apply_specctra_ses with import_args", rip.iter().cloned().collect::<Vec<_>>().join(", "))
            },
        })
    };
    let canonical_tiebreak: Option<Value> = if !tiebreak_applies {
        None
    } else if let (Some(t), None) = (lone_tiebreak.clone(), lone_tried) {
        let mut t = t;
        t["in_progress"] = json!(false);
        Some(t)
    } else if let Some(o) = carried {
        Some(neighbours_json(&o.rung.nets.iter().cloned().collect(), &o.rung.rip.iter().cloned().collect(), o.in_progress))
    } else if !plain_nets.is_empty() && plain_tried.is_none() {
        Some(json!({
            "kind": "plain",
            "nets": plain_nets,
            "export_args": { "nets": plain_nets },
            "route_args": { "max_passes": 15 },
            "import_args": { "accept": "per_net" },
            "note": "a short time-boxed Freerouting pass of these nets: export_specctra_dsn with export_args, route_specctra_dsn with route_args, apply_specctra_ses with import_args",
        }))
    } else {
        None
    };
    // Exhausted only on positive records: the plain rung is tried, and so is
    // every neighbours rung that applies (the lone group, when it fires).
    let tried_rungs: Vec<&ladder::Tried> = ladder_mem.tried.iter().filter(|t| t.held && t.rung.nets.iter().any(|n| plain_nets.contains(n) || lone_rung.as_ref().is_some_and(|(g, _)| g.contains(n)))).collect();
    let ladder_done = tiebreak_applies && canonical_tiebreak.is_none() && ladder_mem.exhausted(&plain_nets, lone_rung.as_ref());
    // Pass 35: before "exhausted", a new sample of the whole-board pass this
    // board descends from: its start state again (the before-import
    // checkpoint) with an order_seed no sample from that start has used,
    // up to RESAMPLE_CAP resamples. Freerouting routes in the job's listing
    // order (`freerouting-2-3-0-batchautorouter-java` 476–483), so another
    // seed is another job; the same seed is the same job (never offered
    // twice). A resample whose restore is done (the board back at its
    // start) stays offered, in progress, until its import.
    let resample = ladder_mem.resample.as_ref();
    let resamples_used = |r: &ladder::BoardResample| r.seeds().iter().filter(|s| **s != 0).count();
    let resample_json = |r: &ladder::BoardResample, seed: u64, in_progress: bool| -> Value {
        let left = RESAMPLE_CAP.saturating_sub(resamples_used(r) + 1);
        json!({
            "kind": "resample",
            "scope": "board",
            "nets": open_now,
            "order_seed": seed,
            "restore_args": { "checkpoint": r.checkpoint },
            "export_args": { "order_seed": seed },
            "route_args": { "max_passes": 40 },
            "import_args": { "accept": "per_net" },
            "steps": ["restore_checkpoint (restore_args)", "lock_routing", "export_specctra_dsn (export_args: the whole board, no nets)", "route_specctra_dsn (route_args)", "apply_specctra_ses (import_args)"],
            "in_progress": in_progress,
            "steps_remaining": if in_progress { json!(["lock_routing", "export_specctra_dsn", "route_specctra_dsn", "apply_specctra_ses"]) } else { json!(["restore_checkpoint", "lock_routing", "export_specctra_dsn", "route_specctra_dsn", "apply_specctra_ses"]) },
            "samples": r.samples_json(),
            "cap": RESAMPLE_CAP,
            "resamples_left_after_this": left,
            "note": if in_progress {
                format!("in progress: the board is back at the whole-board pass's start; lock_routing, then export_specctra_dsn of the whole board with order_seed {seed} (export_args), route_specctra_dsn (route_args), apply_specctra_ses (import_args)")
            } else {
                format!("a new sample of the whole-board pass: restore_checkpoint {} (the board before that pass's import; the routing since is discarded), lock_routing, export_specctra_dsn of the whole board with order_seed {seed}, route_specctra_dsn, apply_specctra_ses; Freerouting is deterministic for one job, and another order_seed is another job", r.checkpoint.as_deref().unwrap_or("?"))
            },
        })
    };
    // Review L1: back at a sampled start by the caller's own restore, the
    // next unused seed is in progress only within the cap.
    let at_start_capped = resample.is_some_and(|r| r.at_start && resamples_used(r) >= RESAMPLE_CAP);
    let resample_in_progress: Option<Value> = resample.filter(|_| !at_start_capped).and_then(|r| r.in_progress.map(|s| resample_json(r, s, true))).filter(|_| verdict != "doomed");
    // When a resample is next: the canonical ladder is done (tight), or
    // the board stopped otherwise with every open net covered by a tried
    // canonical rung: a rip-up round undone (stalled, as on the eth board
    // run 2026-12-03: plain rung, rip_up_and_reroute, undo, stop) or a
    // `fine` verdict whose open nets the rungs left (route_by_hand
    // neighbours_tried). Never while a round is to be undone or the grouped
    // pass's own fallback applies.
    let all_open_tried = !open_now.is_empty()
        && open_now.iter().all(|n| ladder_mem.tried.iter().any(|t| t.held && t.rung.order_seed == 0 && t.rung.kind != "resample" && t.rung.nets.contains(n)));
    let fallback_pending = grouped_failed && !rip_up_candidates.is_empty();
    // Review M3 (live eth run 2026-12-03: `fine`, /ETH_MDIO open, nothing
    // in needs_action, 5 resamples unused, because the plain record that
    // covered it was released when /SWCLK got copper): the resample is also
    // next whenever nets stay open and no grouped step is left on this
    // board: no canonical rung, no rip-up round, no route_with_neighbours.
    // Hand routing, a pin swap or a fenced lane is then its fallback.
    let grouped_step_left = needs_action.iter().any(|a| matches!(a["action"].as_str(), Some("rip_up_and_reroute" | "route_with_neighbours")));
    let planes_only = verdict == "tight" && reasons.iter().all(|r| r.metric == "planes");
    let resample_ready = verdict != "doomed"
        && canonical_tiebreak.is_none()
        && !worse
        && !fallback_pending
        && !open_now.is_empty()
        && !planes_only
        && (ladder_done || ((stalled || verdict == "fine") && all_open_tried) || !grouped_step_left);
    // Why the resample is next, for the recommendation.
    let resample_why = if ladder_done || all_open_tried {
        format!("Every grouped pass offered for {} on this whole-board sample was run and left them open.", open_now.iter().take(8).cloned().collect::<Vec<_>>().join(", "))
    } else if stalled {
        format!("The rip-up rounds stop here ({stop_reason}), and no grouped pass is left for {}.", open_now.iter().take(8).cloned().collect::<Vec<_>>().join(", "))
    } else {
        format!("{} stay open and no grouped pass is left to offer for them on this board (no rung, rip-up round or route_with_neighbours applies).", open_now.iter().take(8).cloned().collect::<Vec<_>>().join(", "))
    };
    let resample_next: Option<Value> = resample
        .filter(|r| r.in_progress.is_none() && r.checkpoint.is_some() && resamples_used(r) < RESAMPLE_CAP)
        .map(|r| resample_json(r, r.next_seed(), false))
        .filter(|_| resample_ready);
    let tiebreak: Option<Value> = resample_in_progress.or(canonical_tiebreak).or(resample_next);
    let tiebreak_exhausted: Option<Value> = (ladder_done && tiebreak.is_none()).then(|| {
        let mut nets: BTreeSet<String> = plain_nets.clone();
        if let Some((n, _)) = &lone_rung {
            nets.extend(n.iter().cloned());
        }
        // Pass 35: the whole-board samples, and why no further one is offered.
        let resample_state = match resample {
            Some(r) if r.checkpoint.is_some() => json!({
                "available": false,
                "samples": r.samples_json(),
                "cap": RESAMPLE_CAP,
                "best": r.best().map(|b| json!({"order_seed": b.order_seed, "open_nets_after": b.open_after})),
                "why": format!("the {RESAMPLE_CAP} whole-board resamples the cap allows from this start were run (every order_seed in samples); a sample is replayed exactly by exporting its seed again from the same start (restore_args checkpoint {}), e.g. the best one", r.checkpoint.as_deref().unwrap_or("?")),
                "restore_args": { "checkpoint": r.checkpoint },
            }),
            Some(r) => json!({"available": false, "samples": r.samples_json(), "why": "no before-import checkpoint of that whole-board pass's start is left (or none hashes to its start), so its start cannot be restored"}),
            None => json!({"available": false, "why": "the board descends from no whole-board pass logged in the route log with its start state (a grouped pass only, a board routed before Pass 35, or no route log: previous_state cannot carry a checkpoint)"}),
        };
        json!({
            "nets": nets,
            "tried": tried_rungs.iter().map(|t| json!({"kind": t.rung.kind, "nets": t.rung.nets, "rip": t.rung.rip, "order_seed": t.rung.order_seed})).collect::<Vec<_>>(),
            "order_seeds_tried": resample.map(|r| json!(r.seeds())).unwrap_or(json!([])),
            "resample": resample_state,
            "why": "every grouped pass that applies to these nets (each rung: kind, group, rip set and order_seed) was run from a board with the same copper and pad places of its nets, and left them open (route log, or previous_state without one), and no further whole-board sample is offered (resample.why); the same job gives the same result (Freerouting is deterministic for one DSN, board-run 2026-11-27 N2), so no tiebreak is offered again",
            "next": "route them by hand with route_path (needs_action route_by_hand), apply a verified pin swap (its pin_swap field), or move a part of these nets: a change to their copper or pads makes another job, and the ladder offers it again",
        })
    });
    let tried_open: Vec<String> = tiebreak_exhausted.as_ref().map(|t| set(&t["nets"]).into_iter().collect()).unwrap_or_default();
    // Those nets get a hand-route action when nothing else names them.
    if tiebreak_exhausted.is_some() {
        let named: BTreeSet<String> = needs_action.iter().flat_map(|a| {
            let mut v: Vec<String> = a["net"].as_str().map(str::to_string).into_iter().collect();
            v.extend(a["airwires"].as_array().into_iter().flatten().filter_map(|w| w["net"].as_str().map(str::to_string)));
            v
        }).collect();
        let rows: Vec<Value> = demand.iter().filter(|w| tried_open.contains(&w.net) && !named.contains(&w.net)).take(shown).map(|w| {
            let mut row = airwire_json(w);
            row["why"] = json!("tiebreak_exhausted");
            row
        }).collect();
        if !rows.is_empty() {
            needs_action.push(json!({
                "action": "route_by_hand",
                "tool": "route_path",
                "airwires": rows,
                "why": "every grouped pass offered for these nets left them open (tiebreak_exhausted): route them by hand with route_path, swap a pin, or move a part",
            }));
        }
    }
    // What this pre-check offers (with each rung's basis), for the next one.
    let mut rungs_offered: Vec<crate::tools::route_log::RungRecord> = Vec::new();
    let vec_of = |v: &Value| -> Vec<String> { set(v).into_iter().collect() };
    if let Some(t) = &tiebreak {
        let kind = t["kind"].as_str().unwrap_or("plain");
        if kind == "resample" {
            // Pass 35: a resample's record is its start state and seed.
            if let Some(r) = resample {
                rungs_offered.push(crate::tools::route_log::RungRecord { kind: "resample".into(), nets: Vec::new(), rip: Vec::new(), basis: r.start.clone(), rip_needed: false, order_seed: t["order_seed"].as_u64().unwrap_or(0) });
            }
        } else {
            let rip = if kind == "neighbours" { vec_of(&t["rip_up"]["args"]["nets"]) } else { Vec::new() };
            rungs_offered.push(ladder::record(model, kind, &vec_of(&t["nets"]), &rip));
        }
    }
    if let Some(t) = &lone_tiebreak {
        let r = ladder::record(model, "neighbours", &vec_of(&t["nets"]), &vec_of(&t["rip_up"]["args"]["nets"]));
        if !rungs_offered.iter().any(|x| ladder::rung_key(x) == ladder::rung_key(&r)) && lone_tried.is_none() {
            rungs_offered.push(r);
        }
    }
    let mut rung_bases: BTreeMap<String, String> = BTreeMap::new();
    for r in ladder_mem.tried.iter().map(|t| &t.rung).chain(ladder_mem.offered.iter().map(|o| &o.rung)).chain(rungs_offered.iter()).filter(|r| r.kind != "resample") {
        let k = ladder::rung_key(r);
        rung_bases.insert(k, ladder::basis(model, &ladder::basis_nets(&r.kind, &r.nets, &r.rip)));
    }
    // Re-check RN1: the same rungs without the copper of the rip sets this
    // pre-check offers, for the "ladder's own step" check at the import.
    let offered_rips = ladder::rips_of(&rungs_offered);
    let rung_kept_bases: BTreeMap<String, String> = ladder_mem
        .tried
        .iter()
        .map(|t| &t.rung)
        .chain(ladder_mem.offered.iter().map(|o| &o.rung))
        .chain(rungs_offered.iter())
        .filter(|r| r.kind != "resample")
        .map(|r| (ladder::rung_key(r), ladder::kept_basis(model, &ladder::basis_nets(&r.kind, &r.nets, &r.rip), &offered_rips)))
        .collect();
    // Pass 35: while a whole-board resample is offered, the hand-routing
    // and stop actions for the open nets are its fallback, not the next
    // step (one order of advice across tiebreak, needs_action and the
    // recommendation).
    let resample_offered = tiebreak.as_ref().is_some_and(|t| t["kind"] == "resample");
    if resample_offered {
        for a in needs_action.iter_mut() {
            if matches!(a["action"].as_str(), Some("stop_rip_up" | "route_by_hand" | "route_power_by_hand" | "route_with_neighbours" | "lane_fenced_by_plane_vias")) && a.get("fallback_for").is_none() {
                a["fallback_for"] = json!("the whole-board resample in tiebreak: use it only if the samples leave these nets open (tiebreak_exhausted then says so)");
            }
        }
    }
    let recommendation: String = match verdict {
        "doomed" => format!(
            "Do not autoroute yet: a doomed reason is a proof (a full-board cut or a pin escape that cannot fit, with existing copper kept), so no router can finish. Act on the named place first ({}), then check again.",
            reasons.iter().filter(|r| r.level == "doomed").map(|r| r.detail.clone()).collect::<Vec<_>>().join("; ")
        ),
        "tight" if reasons.iter().all(|r| r.metric == "planes") => actions_first(
            if e == 0 {
                "No routing demand is left: after these, check again; there is nothing to autoroute.".to_string()
            } else {
                "Routing itself is near no limit: after these, autoroute (export_specctra_dsn, route_specctra_dsn, apply_specctra_ses accept 'per_net'; a whole-board export needs the existing tracks locked: lock_routing, or export a group).".to_string()
            },
            false,
        ),
        // Pass 35: the whole-board resample (in progress, or offered once
        // the grouped rungs are tried).
        "tight" | "fine" if tiebreak.as_ref().is_some_and(|t| t["kind"] == "resample" && t["in_progress"] == true) => actions_first(format!(
            "The whole-board resample with order_seed {} is in progress: the board is back at that pass's start, so run it now: lock_routing, export_specctra_dsn of the whole board with tiebreak.export_args, route_specctra_dsn (route_args), apply_specctra_ses (import_args).",
            tiebreak.as_ref().map(|t| t["order_seed"].to_string()).unwrap_or_default()
        ), true),
        "tight" | "fine" if tiebreak.as_ref().is_some_and(|t| t["kind"] == "resample") => actions_first(format!(
            "{} Next is a new sample of the whole-board pass this board came from (tiebreak, kind resample): Freerouting routes in the job's listing order and gives one result per job, so restore_checkpoint {} (tiebreak.restore_args; the routing since is discarded), lock_routing, then export_specctra_dsn of the whole board with order_seed {} (tiebreak.export_args), route_specctra_dsn (route_args), apply_specctra_ses (import_args). Samples so far: {}; {} resample(s) left after this one (cap {RESAMPLE_CAP}). Hand routing (needs_action) is the fallback if the samples leave them open.",
            resample_why,
            tiebreak.as_ref().and_then(|t| t["restore_args"]["checkpoint"].as_str().map(str::to_string)).unwrap_or_default(),
            tiebreak.as_ref().map(|t| t["order_seed"].to_string()).unwrap_or_default(),
            tiebreak.as_ref().map(|t| t["samples"].as_array().into_iter().flatten().map(|s| format!("order_seed {} left {} open", s["order_seed"], s["open_nets_after"].as_array().map_or(0, |a| a.len()))).collect::<Vec<_>>().join(", ")).unwrap_or_default(),
            tiebreak.as_ref().map(|t| t["resamples_left_after_this"].to_string()).unwrap_or_default()
        ), true),
        "tight" if stalled || worse || (grouped_failed && !rip_up_candidates.is_empty()) => actions_first(String::new(), false),
        "tight" if tiebreak.is_none() && tiebreak_exhausted.is_some() => actions_first(format!(
            "Tight, and the tiebreak is exhausted: every grouped pass offered for {} was run and left them open (tiebreak_exhausted); route them by hand or act on the reasons ({}).",
            tried_open.join(", "),
            reasons.iter().map(|r| r.metric).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
        ), false),
        "tight" if tiebreak.as_ref().is_some_and(|t| t["kind"] == "neighbours" && t["in_progress"] == true) => actions_first(format!(
            "Tight; the neighbours tiebreak is in progress: the rip-up of {} is done, so run its grouped Freerouting pass of {} now (tiebreak.steps_remaining).",
            tiebreak.as_ref().map(|t| t["rip_up"]["args"]["nets"].as_array().into_iter().flatten().filter_map(|n| n.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default(),
            tiebreak.as_ref().map(|t| t["nets"].to_string()).unwrap_or_default()
        ), false),
        "tight" if tiebreak.is_none() => actions_first(String::new(), false),
        "tight" if tiebreak.as_ref().is_some_and(|t| t["kind"] == "neighbours") => actions_first(format!(
            "Tight, not proven either way; the tiebreak is the lone group: rip up {} first (tiebreak.rip_up), then one grouped Freerouting pass of {} (tiebreak.export_args, route_args, import_args). If it leaves them open, the next check says what is next.",
            tiebreak.as_ref().map(|t| t["rip_up"]["args"]["nets"].as_array().into_iter().flatten().filter_map(|n| n.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default(),
            tiebreak.as_ref().map(|t| t["nets"].to_string()).unwrap_or_default()
        ), false),
        "tight" => actions_first(format!(
            "Tight, not proven either way: estimators miss what a real router sees (kim-iccad11-simplr), so the tiebreaker is a short time-boxed Freerouting pass of these nets first: export_specctra_dsn with nets {}, route_specctra_dsn with about 10-20 passes, apply_specctra_ses accept 'per_net'. If they route, route the rest; if not, act on the reasons ({}). Tight is the usual verdict for a real board; it does not predict how many nets stay open (calibrated in-sample on 5 designs, FORK_CHANGES Pass 23/26).",
            serde_json::to_string(&plain_nets).unwrap_or_default(),
            reasons.iter().map(|r| r.metric).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
        ), false),
        _ if group_note.is_some() => format!("Fine: nothing left to route in this group ({} net(s) already connected).", group.map_or(0, |g| g.nets.len())),
        _ if !open_plane_pads.is_empty() => format!(
            "Fine for this group's routes; note that {} plane pad(s) elsewhere have no way down (needs_action).",
            open_plane_pads.len()
        ),
        // Review M3: open nets after a reroute, and nothing in needs_action
        // or the tiebreak names them (no whole-board sample to resample:
        // a grouped-only flow, the cap reached, or no checkpoint): a
        // concrete step, not "autoroute".
        _ if rerouted && !open_now.is_empty() && needs_action.is_empty() && tiebreak.is_none() => format!(
            "Fine: no metric is near its limit, but {} net(s) are still open after the last reroute ({}){}. Route them in one grouped pass (export_specctra_dsn with nets {}, route_specctra_dsn, apply_specctra_ses accept 'per_net'), then check again: the next check names each net the pass leaves open with its own action. If the export reports repeated_job, that pass already ran from this board: route them by hand with route_path instead.",
            open_now.len(),
            open_now.iter().take(8).cloned().collect::<Vec<_>>().join(", "),
            match resample {
                Some(r) if r.checkpoint.is_some() && resamples_used(r) >= RESAMPLE_CAP => format!("; the {RESAMPLE_CAP} whole-board resamples from this board's start were run"),
                Some(r) if r.checkpoint.is_none() => "; the whole-board pass's start has no checkpoint left, so it cannot be resampled".to_string(),
                _ => String::new(),
            },
            serde_json::to_string(&open_now).unwrap_or_default()
        ),
        _ => "Fine: no metric is near its limit; autoroute.".to_string(),
    };

    // Review L1: back at a sampled start with every resample the cap allows
    // run: exporting it again repeats a sample; say which one to replay.
    let recommendation = match resample.filter(|_| at_start_capped) {
        Some(r) => format!(
            "{recommendation} Note: this board is the start of {} whole-board samples (order_seed {}; cap {RESAMPLE_CAP} resamples reached): a whole-board export of it with a used order_seed repeats that job (repeated_job). The best sample was order_seed {}{}: replay it with export_specctra_dsn order_seed {} if that is the one to keep, or route the nets it leaves open by hand.",
            r.samples.len(),
            r.seeds().iter().map(u64::to_string).collect::<Vec<_>>().join(", "),
            r.best().map_or(0, |b| b.order_seed),
            r.best().map(|b| format!(" ({} job net(s) left open)", b.open_after.len())).unwrap_or_default(),
            r.best().map_or(0, |b| b.order_seed)
        ),
        None => recommendation,
    };
    // Pass 32 (#9): say it first, whatever the verdict.
    let recommendation = if lone_actions.is_empty() || resample_offered {
        recommendation
    } else {
        // A "fine … autoroute" tail would repeat the step that just failed.
        let tail = if verdict == "fine" { "The metrics are fine, so another plain autoroute of these nets is not the next step.".to_string() } else { recommendation };
        format!(
            "{} stayed open after the last reroute and no rip-up round names it; each has its own action in needs_action{}: {}. {tail}",
            lone_open.iter().take(LONE_NETS).cloned().collect::<Vec<_>>().join(", ") + if lone_open.len() > LONE_NETS { ", …" } else { "" },
            if lone_not_shown.is_empty() { String::new() } else { format!(" (the advice covers {LONE_NETS} nets and {LONE_AIRWIRES} airwires at a time; {} more are listed in lone_not_shown and get theirs on the next check)", lone_not_shown.len()) },
            lone_actions.iter().filter_map(|a| a["action"].as_str()).collect::<BTreeSet<_>>().into_iter().map(|a| match a {
                "route_with_neighbours" => "rip up the nets that share its parts and route them together with it (route_with_neighbours)",
                "route_by_hand" => "route them by hand with route_path, each for the reason its row gives (route_by_hand)",
                "route_power_by_hand" => "route the supply nets by hand as trunks at their required width (route_power_by_hand)",
                _ => "delete the plane vias that fence its only lane, route it, then fan out again (lane_fenced_by_plane_vias)",
            }).collect::<Vec<_>>().join("; ")
        )
    };
    // Pass 37: no open airwire and nothing to do: say so (a board whose
    // copper a route-lock replay wrote is routed; "autoroute" would invite a
    // job that changes the reviewed copper).
    let recommendation = if demand.is_empty() && needs_action.is_empty() && tiebreak.is_none() {
        if options.replayed.is_empty() {
            "Nothing to route: no airwire is open. Do not autoroute this board again.".to_string()
        } else {
            format!("Nothing to route: no airwire is open, and the copper of {} net(s) was replayed from the route lock (rip_up_state.replayed: accepted copper, never ripped). No routing step is needed.", options.replayed.len())
        }
    } else {
        recommendation
    };
    let group_json = group.map(|g| {
        let plane_in_group: Vec<Value> = g.nets.iter().filter_map(|n| planes.get(n).map(|r| json!({ "net": n, "reason": r }))).collect();
        // `job_nets`: what export_specctra_dsn puts in the job for this group
        // (not left to a plane, at least two pads), the same meaning as the
        // export's group.nets (re-review Low 6); `nets` is every member.
        let job_nets: Vec<&String> = g
            .nets
            .iter()
            .filter(|n| !planes.contains_key(*n) && model.pads.iter().filter(|p| p.net.as_deref() == Some(n.as_str())).count() >= 2)
            .collect();
        json!({ "job_nets": job_nets, "nets": g.nets, "requested_nets": g.requested_nets, "classes": g.classes, "not_demand": plane_in_group, "note": group_note })
    });
    let demand_nets: BTreeSet<&String> = demand.iter().map(|w| &w.net).collect();
    // The response head is fixed (re-review N7, serde_json preserve_order):
    // verdict, recommendation, needs_action, reasons, then the state to pass
    // back, then the evidence.
    let next_group: BTreeSet<String> = if rip_up_candidates.is_empty() { BTreeSet::new() } else { group_nets.clone() };
    let proposed: Vec<String> = rip_up_candidates.iter().map(|(n, _)| n.clone()).collect();
    let mut ladder_json = ladder_mem.json();
    // Final check N4: the rungs this call offers, with their basis (read
    // back from previous_state when there is no route log).
    ladder_json["offered"] = json!(rungs_offered.iter().map(|r| json!({"kind": r.kind, "nets": r.nets, "rip": r.rip, "order_seed": r.order_seed, "basis": r.basis})).collect::<Vec<_>>());
    let rip_up_state = json!({
        "source": state_source,
        // Once per reroute (re-review Low): the log gives the last round.
        "round": if prev.is_none() || stale { 1 } else if rerouted { prev_round.saturating_add(1) } else { prev_round.max(1) },
        "open_nets": open_now,
        "blocked_nets": blocked_nets,
        "ripped": prev_ripped,
        "proposed": proposed,
        "then_route_group": next_group,
        "rerouted_before_this_round": rerouted,
        // Review D5: a previous_state echo of this object says nothing ran;
        // the caller sets it to true after it ran the advice.
        "rerouted": false,
        // Nets tried from this board state (F1), kept while what decides
        // their outcome is unchanged (M3; tried_note says when it moved).
        "tried": tried,
        // Pass 34 review M1/M2: the ladder memory (tried rungs that hold,
        // rungs offered and not run, records released and why).
        "ladder": ladder_json,
        // Pass 37: nets a route-lock replay in effect wrote: routed and
        // protected (never ripped, never in a rip set).
        "replayed": options.replayed,
        // Internal (recorded in the route log, removed from the reply).
        "rungs_offered": rungs_offered,
        "rung_bases": rung_bases,
        "rung_kept_bases": rung_kept_bases,
        // Re-check 2 (RN3): the rip nets' copper at this offer.
        "rip_copper": ladder::copper_items(model, &offered_rips),
    });
    let mut rip_up_state = rip_up_state;
    // Review M3: why `tried` was kept across an edit, or released.
    if let Some(note) = tried_note {
        rip_up_state["tried_note"] = json!(note);
    }
    for key in ["stale_note", "rewind_note"] {
        if let Some(note) = prev.and_then(|p| p[key].as_str()) {
            rip_up_state[key] = json!(note);
        }
    }
    // Pin swaps undone back to this state (Pass 29): reported, never proposed again.
    if let Some(swaps) = prev.and_then(|p| p["tried_swaps"].as_array()).filter(|a| !a.is_empty()) {
        rip_up_state["tried_swaps"] = json!(swaps);
    }
    let escape_flagged: BTreeSet<String> = reasons.iter().filter(|r| r.metric == "escape").filter_map(|r| r.detail.split([':', ' ']).next().map(str::to_string)).collect();
    let escape_json: Vec<Value> = if options.verbose { escape_json } else { escape_json.into_iter().filter(|e| e["reference"].as_str().is_some_and(|r| escape_flagged.contains(r))).collect() };
    let mut out = json!({
        "verdict": verdict,
        "recommendation": recommendation,
        "tiebreak": tiebreak,
        "tiebreak_exhausted": tiebreak_exhausted,
        // Review L4: open nets past the lone advice's cap (6 nets, 8
        // airwires), named so none is silently dropped.
        "lone_not_shown": lone_not_shown,
        "needs_action": needs_action,
        "reasons": reasons.iter().map(Reason::json).collect::<Vec<_>>(),
        "rip_up_state": rip_up_state,
        "airwires": {
            "total": all_airwires.len(),
            "demand": e,
            "demand_nets": demand_nets.len(),
            "demand_net_names": demand_nets,
            "plane_net_airwires": plane_airwires,
            "outside_group": outside_group,
            "plane_nets": planes,
            "plane_nets_in_job": plane_info.kept,
            "note": "plane_nets are left to their planes by export_specctra_dsn: their airwires are fan-out work (a via per pad), not routing demand. plane_nets_in_job stay in the routing job (mixed-layer or partial pour, no inner plane), so their airwires are demand",
        },
        "planes": {
            "unconnected_pads": open_plane_pads.len(),
            "kept_net_unconnected_pads": kept_open.len() + outer_open.len(),
            "fails_rule_pads": rule_failing_plane_pads.len(),
            "split_or_unfilled": fill_issues.iter().map(|n| n.net.clone()).collect::<Vec<_>>(),
            "unexplained_airwires": unexplained_rest.len(),
            "airwires_between_plane_pieces": unexplained.len() - unexplained_rest.len(),
            "pads_needing_action": open_plane_pads.iter().chain(rule_failing_plane_pads.iter()).take(40).collect::<Vec<_>>(),
            "nets": model.plane.nets.json(),
        },
        "rules": {
            "signal_layers": layers,
            "default_track_mm": w0,
            "default_clearance_mm": s0,
            "smallest_clearance_mm": s_min,
            "fab_minimum": { "track_mm": rules.fab_w, "clearance_mm": rules.fab_s },
            "edge_clearance_mm": rules.edge_clearance,
            "blocked_pours": blocked_pours,
            "plane_layers": plane_info.layers,
            "ambiguous_plane_layers": plane_info.ambiguous,
            "proof_layers": proof_layers,
            "ambiguous_plane_layers_note": if plane_info.ambiguous.is_empty() { Value::Null } else { json!("These inner layers are typed signal but poured over at least half the board. The doom proofs (escape, full-board cuts) treat them as routable with the pour unblocked; the advisory metrics (crossings, congestion, density) treat them as planes. Set the layer type to power if it is a plane, or remove/limit the pour if it is for routing.") },
            "raster_mm": round3(res),
        },
        "crossings": crossings_json,
        "escape": escape_json,
        "cuts": {
            "step_mm": CUT_STEP_MM,
            "count": cuts.len(),
            "doomed": doomed_cuts.iter().take(5).map(|c| cut_json(c)).collect::<Vec<_>>(),
            "worst": worst_cuts.iter().map(|c| cut_json(c)).collect::<Vec<_>>(),
        },
        "channels": channels.iter().take(8).map(|c| {
            let mut v = cut_json(&c.cut);
            v["between"] = json!(c.between);
            v["gap_mm"] = json!(c.gap_mm);
            v
        }).collect::<Vec<_>>(),
        "channels_note": "informational, never a verdict reason: a route can go round a channel, and when the gap is the only way through, the full-board cut along the same line counts it",
        "congestion": congestion,
        "density": density,
        "pin_density": pin_density,
        "rotation_hints": rotation_hints,
    });
    if options.verbose {
        out["thresholds"] = json!(THRESHOLDS.iter().map(threshold_json).collect::<Vec<_>>());
    } else {
        out["verbosity_note"] = json!("summary: escape only for parts with a reason, no thresholds table (each reason carries its own threshold); verbosity 'full' for all");
    }
    if let Some(g) = group_json {
        out["group"] = g;
    }
    out["density"]["layout_efficiency_source"] = json!(if options.efficiency_given {
        "caller"
    } else {
        "default 0.13: unsourced in the literature (Holden gives no number in the doc DB); calibrated as the densest completed benchmark board (stm32_demo, routed signal length / raw capacity = 0.126), so U > 1 means denser than any board routed so far (FORK_CHANGES Pass 23)"
    });
    Ok(out)
}

fn axis_name(axis: geom::Axis) -> &'static str {
    match axis {
        geom::Axis::Horizontal => "horizontal",
        geom::Axis::Vertical => "vertical",
    }
}

fn cut_json(cut: &capacity::Cut) -> Value {
    let mut v = serde_json::to_value(cut).unwrap_or(Value::Null);
    v["proves_doom"] = json!(cut.proves_doom());
    v["lower_bound_nets"] = json!(cut.lower_bound_nets.iter().take(12).collect::<Vec<_>>());
    v
}

fn airwire_json(w: &Airwire) -> Value {
    let end = |e: &AirwireEnd| match &e.pad {
        Some((r, n)) => json!({ "at": [round3(e.at.0), round3(e.at.1)], "pad": format!("{r}.{n}") }),
        None => json!({ "at": [round3(e.at.0), round3(e.at.1)] }),
    };
    json!({ "net": w.net, "from": end(&w.a), "to": end(&w.b) })
}

fn top_n(map: &BTreeMap<String, usize>, n: usize) -> Vec<Value> {
    let mut v: Vec<(&String, &usize)> = map.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    v.into_iter().take(n).map(|(k, c)| json!({ "reference": k, "crossings": c })).collect()
}

/// The (width, clearance) most of a package's demand nets use.
fn dominant_rule(package: &Package, rules: &NetRules) -> (f64, f64) {
    let mut counts: BTreeMap<(i64, i64), usize> = BTreeMap::new();
    for pad in package.pads.iter().filter(|p| p.demand) {
        if let Some(net) = &pad.net {
            let (w, s) = rules.rule(net);
            *counts.entry(((w * 1e4) as i64, (s * 1e4) as i64)).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|((w, s), _)| (w as f64 / 1e4, s as f64 / 1e4))
        .unwrap_or_else(|| rules.default_rule())
}

/// Nets to try first in a time-boxed route: those in the most crossings,
/// on the worst cut and in the worst congestion cells.
fn worst_nets(demand: &[Airwire], crossings: &[crossings::Crossing], cut: Option<&capacity::Cut>, congestion: &capacity::Congestion) -> Vec<String> {
    let mut score: BTreeMap<&str, usize> = BTreeMap::new();
    for c in crossings {
        *score.entry(&demand[c.i].net).or_default() += 1;
        *score.entry(&demand[c.j].net).or_default() += 1;
    }
    if let Some(cut) = cut {
        for (net, n) in &cut.nets {
            *score.entry(net).or_default() += n * 2;
        }
    }
    for cell in &congestion.worst_cells {
        for net in &cell.nets {
            *score.entry(net).or_default() += 2;
        }
    }
    let mut v: Vec<(&str, usize)> = score.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    v.into_iter().take(8).map(|(n, _)| n.to_string()).collect()
}

/// For the parts most involved in crossings: crossings and airwire length if
/// the part were turned 90°, 180° or 270° about its anchor, airwires kept
/// (the ratsnest is not rebuilt; judgement).
fn rotation_hints(
    demand: &[Airwire],
    by_part: &BTreeMap<String, usize>,
    frames: &BTreeMap<String, (Pt, f64)>,
    footprints: &BTreeMap<(String, i64, i64), Vec<&CopperPad>>,
    current_k: usize,
) -> Vec<Value> {
    let mut parts: Vec<(&String, &usize)> = by_part.iter().collect();
    parts.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let big = |r: &str| footprints.iter().any(|((reference, _, _), pads)| reference == r && pads.len() >= 4);
    let total_len = |wires: &[Airwire]| wires.iter().map(Airwire::length).sum::<f64>();
    let current_len = total_len(demand);
    let mut out = Vec::new();
    for (reference, involved) in parts.into_iter().filter(|(r, _)| big(r)).take(3) {
        let Some(&(centre, _)) = frames.get(reference) else { continue };
        let mut options = Vec::new();
        for angle in [90.0, 180.0, 270.0] {
            let moved: Vec<Airwire> = demand
                .iter()
                .map(|w| {
                    let mut w = w.clone();
                    for end in [&mut w.a, &mut w.b] {
                        if end.pad.as_ref().is_some_and(|(r, _)| r == reference) {
                            end.at = konnect_sexp::geometry::transform_pad(end.at.0 - centre.0, end.at.1 - centre.1, centre.0, centre.1, angle);
                        }
                    }
                    w
                })
                .collect();
            let k = crossings::airwire_crossings(&moved).len();
            options.push(json!({ "rotate_by_deg": angle, "crossings": k, "airwire_mm": round3(total_len(&moved)) }));
        }
        // Fewest crossings, then the shortest airwires.
        let best = options
            .iter()
            .min_by(|a, b| {
                let key = |o: &Value| (o["crossings"].as_u64().unwrap_or(u64::MAX), o["airwire_mm"].as_f64().unwrap_or(f64::INFINITY));
                let (ka, kb) = (key(a), key(b));
                ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
            })
            .cloned();
        let improves = best.as_ref().is_some_and(|b| b["crossings"].as_u64().is_some_and(|k| (k as usize) < current_k));
        out.push(json!({
            "reference": reference,
            "improves": improves,
            "crossings_involving_part": involved,
            "now": { "crossings": current_k, "airwire_mm": round3(current_len) },
            "rotations": options,
            "best": best,
            "note": "airwires kept and their part ends turned with the part; the ratsnest is not rebuilt (judgement)",
        }));
    }
    out
}

/// Review R3-M2 / R3-L1: why a spacing rule's condition is not a
/// board-wide floor, or `None` when it is: every `&&` term is an item type
/// (`A.Type == 'track'`, KiCad's names in any case: track, pad, via) or
/// `A.Net != B.Net`, and a track is in the pair (no type term on a side
/// means any item).
pub(crate) fn floor_condition_refusal(condition: &str) -> Option<String> {
    if condition.contains("||") {
        return Some("its condition has an 'or'".into());
    }
    let mut types: [Option<String>; 2] = [None, None];
    for term in condition.split("&&") {
        let t: String = term.trim().trim_start_matches('(').trim_end_matches(')').split_whitespace().collect::<Vec<_>>().join(" ");
        let lower = t.to_ascii_lowercase();
        if lower == "a.net != b.net" || lower == "b.net != a.net" {
            continue;
        }
        let typed = ["a", "b"].iter().enumerate().find_map(|(i, side)| {
            let rest = lower.strip_prefix(&format!("{side}.type =="))?.trim();
            let name = rest.strip_prefix('\'')?.strip_suffix('\'')?;
            Some((i, name.to_string()))
        });
        match typed {
            Some((i, name)) if ["track", "pad", "via"].contains(&name.as_str()) => {
                if types[i].as_ref().is_some_and(|n| *n != name) {
                    return Some(format!("its condition '{t}' contradicts another item type"));
                }
                types[i] = Some(name);
            }
            Some((_, name)) => return Some(format!("it is about '{name}' items, not track pairs")),
            None => return Some(format!("its condition '{t}' is not an item type (a class, region, part, pair or other test)")),
        }
    }
    match &types {
        [Some(a), Some(b)] if a != "track" && b != "track" => Some(format!("it is about {a} to {b}, not tracks")),
        _ => None,
    }
}

/// Review R3-M2: add the planning-clearance report (`clearance_floor_rules`,
/// [`NetRules::floor_report`]) to a planner's JSON reply. The board is the
/// call's `board` argument, or the board of its `project`; a reply that is
/// not a JSON object is left as it is.
pub(crate) fn with_floor_report(result: anyhow::Result<CallToolResult>, args: &Value) -> anyhow::Result<CallToolResult> {
    let mut result = result?;
    let board = args["board"].as_str().map(std::path::PathBuf::from).or_else(|| {
        let project = std::path::PathBuf::from(args["project"].as_str()?);
        Some(if project.is_dir() { return None } else { project.with_extension("kicad_pcb") })
    });
    let Some(rules) = board.as_deref().and_then(NetRules::for_board) else { return Ok(result) };
    for content in &mut result.content {
        if let crate::mcp::protocol::ToolContent::Text { text } = content {
            if let Ok(Value::Object(mut body)) = serde_json::from_str::<Value>(text) {
                body.insert("clearance_floor_rules".to_string(), rules.floor_report());
                *text = Value::Object(body).to_string();
            }
            break;
        }
    }
    Ok(result)
}
