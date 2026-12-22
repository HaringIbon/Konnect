//! `pcb_routing` toolset — traces, vias, copper pours, nets, netclasses, and diff pairs.
//!
//! Routing operations use the KiCAD IPC API; `add_net`, `create_netclass`, and
//! `add_copper_pour` use S-expression file manipulation.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::board_source::{self, BoardSource};
use crate::tools::{
    get_path, opt_f64, require_f64, require_str, with_board_ipc_classified,
    with_bound_board_ipc_classified, BoardBinding, ToolContext, ToolDef,
};
use anyhow::Context;
use konnect_sexp::writer::{apply_edits, write_atomic_if_unchanged, SexpEdit};
use prost::Message;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use super::cli;

macro_rules! ipc {
    ($ctx:expr, $args:expr, |$c:ident| $body:expr) => {
        ipc!($ctx, $args, |$c, _| $body)
    };
    // The closure also receives the document KiCad resolved for the board.
    ($ctx:expr, $args:expr, |$c:ident, $doc:pat_param| $body:expr) => {{
        let requested_board = get_path($args, "board")?;
        // Review F-COMMIT1 sweep (round 3): what KiCad acknowledged to this
        // call's client, read after the body, so a failure after a change
        // is that change's reply.
        let ledger_cell: std::sync::Arc<std::sync::Mutex<konnect_ipc::MutationLedger>> = Default::default();
        let ledger_out = ledger_cell.clone();
        let answer = with_bound_board_ipc_classified($ctx, &requested_board, move |$c, $doc| {
            #[allow(clippy::redundant_closure_call)]
            let answer = (|| $body)();
            *ledger_out.lock().unwrap_or_else(|p| p.into_inner()) = $c.mutation_ledger();
            answer
        })
        .await?;
        let ledger = ledger_cell.lock().unwrap_or_else(|p| p.into_inner()).clone();
        match answer {
            Ok(BoardBinding::Bound(v)) => v,
            Ok(BoardBinding::Unserved { message, .. }) => {
                return Ok(crate::tools::commit_outcome::acknowledged_change_reply("board change", &ledger, &message, true).unwrap_or_else(|| {
                    CallToolResult::error(format!("KiCAD must be running with the board loaded (IPC error: {message})"))
                }))
            }
            Err(failure) => return Ok(crate::tools::commit_outcome::ipc_tool_failure_reply(failure, &ledger)),
        }
    }};
}

// ─── Tool definitions ─────────────────────────────────────────────────────────

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "add_net",
            "Idempotently add a net to the top-level net table of a pre-KiCad-10 board \
             (S-expression insert, no KiCAD IPC required). An existing name returns its \
             observed ID without writing. Fails on a KiCad 10 board, which has no net \
             table — there, name the net on copper (route_trace, add_via, add_copper_pour) \
             instead.",
            json!({
                "type": "object",
                "properties": {
                    "board":    { "type": "string" },
                    "net_name": { "type": "string" }
                },
                "required": ["board", "net_name"]
            }),
            |args, ctx| async move { handle_add_net(args, ctx).await }
        ),
        tool!(
            "route_trace",
            "Route a trace segment between two points on a copper layer via KiCAD IPC.",
            json!({
                "type": "object",
                "properties": {
                    "board":    { "type": "string" },
                    "net_name": { "type": "string" },
                    "layer":    { "type": "string", "description": "Copper layer (e.g. 'F.Cu')" },
                    "x1": { "type": "number" }, "y1": { "type": "number" },
                    "x2": { "type": "number" }, "y2": { "type": "number" },
                    "width": { "type": "number", "default": 0.25 }
                },
                "required": ["board", "net_name", "layer", "x1", "y1", "x2", "y2"]
            }),
            |args, ctx| async move { handle_route_trace(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "route_pad_to_pad",
            "Route a direct trace between two pads of named components (L-bend routing) via KiCAD IPC.",
            json!({
                "type": "object",
                "properties": {
                    "board":       { "type": "string" },
                    "net_name":    { "type": "string" },
                    "ref1":        { "type": "string", "description": "First component reference" },
                    "pad1":        { "type": "string", "description": "First pad number" },
                    "ref2":        { "type": "string", "description": "Second component reference" },
                    "pad2":        { "type": "string", "description": "Second pad number" },
                    "layer":       { "type": "string", "default": "F.Cu" },
                    "width":       { "type": "number", "default": 0.25 }
                },
                "required": ["board", "net_name", "ref1", "pad1", "ref2", "pad2"]
            }),
            |args, ctx| async move { handle_route_pad_to_pad(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "add_via",
            "Add a via at a given position and assign it to a net via KiCAD IPC. Through \
             (F.Cu → B.Cu) by default; give start_layer/end_layer for a blind (one outer layer) \
             or buried (both inner) via, and via_type 'micro' for a microvia.",
            json!({
                "type": "object",
                "properties": {
                    "board":     { "type": "string" },
                    "net_name":  { "type": "string" },
                    "x":         { "type": "number" },
                    "y":         { "type": "number" },
                    "drill":     { "type": "number", "description": "Drill diameter in mm", "default": 0.4 },
                    "pad_size":  { "type": "number", "description": "Via pad diameter in mm", "default": 0.8 },
                    "start_layer": { "type": "string", "description": "First copper layer of the span", "default": "F.Cu" },
                    "end_layer":   { "type": "string", "description": "Last copper layer of the span", "default": "B.Cu" },
                    "via_type":    { "type": "string", "enum": ["through", "blind", "buried", "micro"], "description": "Inferred from the span when omitted" }
                },
                "required": ["board", "net_name", "x", "y"]
            }),
            |args, ctx| async move { handle_add_via(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "delete_zones",
            "Delete copper zones (pours, planes) and rule-area keep-outs from the live board in one \
             undo step, selected by net, layer and/or name (all three filters must match; no \
             filter selects every zone; an empty list is refused, omit the key instead). Dry run by default: lists what would go. Zones are \
             matched in the board text KiCad serialises from memory and deleted by UUID \
             (board-level zones only; a footprint's own zones are never touched).",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "nets": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "layers": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "names": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "dry_run": { "type": "boolean", "default": true }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_delete_zones(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "add_keepout_area",
            "Add a rule-area keep-out to the live board in one undo step: a polygon on the given \
             copper layers (default all) that forbids tracks, vias and copper pours (and \
             optionally pads and footprints). Use it for an antenna's no-copper zone or a \
             probe's pad field when the footprint's own keep-out did not survive the sync. \
             KiCad's DRC enforces it and its Specctra export hands it to the autorouter as a \
             keep-out. Remove one with delete_zones(names=[…]).",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "name": { "type": "string", "description": "Zone name, used to find or delete it later" },
                    "points": { "type": "array", "description": "Polygon vertices [{x, y}] in mm", "items": { "type": "object", "properties": { "x": { "type": "number" }, "y": { "type": "number" } } } },
                    "layers": { "type": "array", "items": { "type": "string" }, "description": "Copper layers; default every copper layer of the board" },
                    "tracks": { "type": "boolean", "default": true },
                    "vias": { "type": "boolean", "default": true },
                    "copper_pour": { "type": "boolean", "default": true },
                    "pads": { "type": "boolean", "default": false },
                    "footprints": { "type": "boolean", "default": false }
                },
                "required": ["board", "name", "points"]
            }),
            |args, ctx| async move { handle_add_keepout_area(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "route_path",
            "Route one net as polylines in one KiCad undo step: each path is a layer and a list \
             of points, each point {x, y} (mm) or {ref, pad} to land exactly on a pad; plus \
             optional vias (through, or blind/buried with start_layer/end_layer). The net is \
             given or inferred from the named pads (all must share it); a surface-mount pad on \
             another layer is refused. Width and via size default to the net's net class. \
             lock: true locks the copper (for routing critical nets before autorouting). \
             The route is first laid on the board text offline and checked by KiCad's DRC \
             (project rules, zones refilled): a refusal commits nothing (no undo entry) and \
             lists every new error in violations with its position, layer and both items \
             (pads as REF.PAD with net, tracks and vias with net). dry_run: true returns the \
             trial only. With KiCad closed (no editor holds the board) the route works on the \
             saved file: dry_run as above, or, with no KiCad lock, written to the file after a \
             checkpoint (basis 'saved_file').",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": false, "description": "Check the route by KiCad DRC on the board text, live or the saved file, and change nothing" },
                    "board_source": board_source::board_source_schema(),
                    "net": { "type": "string" },
                    "width": { "type": "number", "description": "mm; default from the net class" },
                    "lock": { "type": "boolean", "default": false },
                    "drc_gate": { "type": "boolean", "default": true, "description": "Run KiCad DRC before and after (project rules, zones refilled) and undo the path if it adds any DRC error. Always on when writing the saved file (KiCad closed): false is refused there" },
                    "independent": { "type": "boolean", "default": false, "description": "Pass 33: the routes are independent. One DRC trial for all. A route that adds a DRC error (named by the error; of two routes that clash, the later) is refused with its located violations; a net whose unconnected count rises has its routes trialled alone, and one that raises it alone is refused. A refused route takes its pair partner (intent pair or _P/_N names) and its net's other routes with it. The rest are committed together in one undo step and one gate, which passes only with no new error and no net with more unconnected items. Saves a DRC run per route over one call per route" },
                    "routes": { "type": "array", "description": "Several nets in one undo step and one DRC gate (a differential pair must go in together): each {net?, width?, paths, vias} as at the top level", "items": {
                        "type": "object",
                        "properties": {
                            "net": { "type": "string" },
                            "width": { "type": "number" },
                            "paths": { "type": "array" },
                            "vias": { "type": "array" }
                        },
                        "additionalProperties": false
                    } },
                    "paths": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "layer": { "type": "string" },
                            "width": { "type": "number" },
                            "points": { "type": "array", "minItems": 2, "items": {
                    "type": "object",
                    "description": "Either {x, y} in mm, or {ref, pad} to end exactly on a pad",
                    "properties": {
                        "x": { "type": "number" }, "y": { "type": "number" },
                        "ref": { "type": "string" }, "pad": { "type": "string" }
                    },
                    "additionalProperties": false
                } }
                        },
                        "required": ["layer", "points"],
                        "additionalProperties": false
                    } },
                    "vias": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "number" }, "y": { "type": "number" },
                            "size": { "type": "number" }, "drill": { "type": "number" },
                            "start_layer": { "type": "string" }, "end_layer": { "type": "string" },
                            "via_type": { "type": "string", "enum": ["through", "blind", "buried", "micro"] }
                        },
                        "required": ["x", "y"],
                        "additionalProperties": false
                    } }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { crate::tools::routability::with_floor_report(handle_route_path(args, ctx).await, args) }
        )
        .with_board_access(crate::tools::BoardAccess::LivePreferredWithFallback),
        tool!(
            "lock_routing",
            "Lock (or unlock) existing tracks, arcs and vias on the live board, optionally only \
             on the named nets. Use it to freeze hand-routed critical nets (USB pairs, power, \
             crystal) before autorouting: export_specctra_dsn requires existing routing to be \
             locked, and the router keeps locked copper as fixed. One undoable commit; the \
             result is read back.",
            json!({
                "type": "object",
                "properties": {
                    "board":  { "type": "string" },
                    "locked": { "type": "boolean", "default": true, "description": "false unlocks" },
                    "nets":   { "type": "array", "items": { "type": "string" }, "description": "Only items on these nets; omit for every track, arc and via" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_lock_routing(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "fanout_to_plane",
            "Drop every surface-mount pad on a plane net to its plane. Default mode \
             'low_inductance' (Pass 24): every SMD pad that does not already pass the \
             plane_connection check gets its own via against the pad (drill edge via_hole_gap, \
             0.25 mm, from the pad edge; not in the pad unless via_in_pad 'filled_capped'), beside \
             the pads of a two-pad part on the side facing the IC it serves, both pads treated \
             alike; a capacitor pad shares an adjacent IC pin's via only when share_with_ic \
             'auto', same side and planes > 0.5 mm apart in the stack-up. Never touches another \
             part's pad (same net or not), another part's courtyard on the same side \
             (avoid_courtyards), keep-outs, the edge, or copper on any layer. Intent exceptions \
             are honoured. Every pad gets a decision in `pads` (via, share, kept, exception, \
             through_hole, no_site with what blocked it), and `self_check` returns the \
             plane_connection verdict per pad on the planned (dry run) or applied board. Mode \
             'legacy' keeps the old planner. Items are locked by default; drc_gate blames new DRC \
             errors by item on the pads whose fan-out they name and removes only those pads' \
             items (drc_gate.rejected_pads; an error naming no fan-out item, or more unconnected \
             items, undoes it all); exclude_pads leaves pads out. The response leads with \
             unconnected_pads, needs_action and a next_step naming them; pads lists only the pads \
             that need action unless verbosity 'full'. dry_run works on the saved file when \
             KiCad is closed.",
            json!({
                "type": "object",
                "properties": {
                    "board":       { "type": "string" },
                    "nets":        { "type": "array", "items": { "type": "string" }, "description": "Plane nets; defaults to the plane nets with an inner plane layer, by the rule check_routability and export_specctra_dsn share (plane_status: a pour over a quarter of the board, or the intent)" },
                    "mode":        { "type": "string", "enum": ["low_inductance", "legacy"], "default": "low_inductance" },
                    "share_with_ic": { "type": "string", "enum": ["auto", "never"], "default": "auto", "description": "auto: a capacitor pad shares an adjacent IC pin's via when they are on the same side and the planes are > 0.5 mm apart (learnemc widely-spaced); never: own via always" },
                    "via_in_pad":  { "type": "string", "enum": ["never", "filled_capped"], "default": "never", "description": "filled_capped declares filled and capped vias: small pads take the via in the pad, both pads of a two-pad part alike" },
                    "vias_in_large_pads": { "type": "string", "enum": ["grid", "never"], "default": "grid", "description": "Pads whose short side is at least large_pad_mm (exposed/thermal pads): grid puts open vias inside the pad (paste can wick: check the paste aperture); never gives them one stub via like any pad. Echoed with what it did in large_pads (review G-L1)" },
                    "large_pad_mm": { "type": "number", "default": 2.0, "description": "A pad whose short side is at least this counts as large (vias_in_large_pads), mm" },
                    "via_hole_gap": { "type": "number", "default": 0.25, "description": "Pad edge to via drill edge, mm (Eurocircuits tombstoning guide)" },
                    "share_max_gap": { "type": "number", "description": "A shared IC via must be this close to the capacitor pad (copper edge to pad edge), mm. Omitted: butted, i.e. no trace beyond the via-against-pad placement ((via_hole_gap + drill/2) - size/2 + 0.05; 0.15 mm for a 0.6/0.3 via), per learnemc-decoupling-widely-spaced-planes. A larger value (e.g. 0.5) is an explicit, unsourced opt-in that allows a short trace" },
                    "avoid_courtyards": { "type": "boolean", "default": true, "description": "No via in another part's courtyard on the pad's side" },
                    "via_size":    { "type": "number", "description": "Via diameter, mm, for every net. Omitted: each net's class (no schema default, so a client that fills in defaults does not override the net classes)" },
                    "via_drill":   { "type": "number", "description": "Via drill, mm, for every net. Omitted: each net's class" },
                    "track_width": { "type": "number", "description": "Stub width, mm, for every net. Omitted: each net's class width, raised to any .kicad_dru track_width minimum naming the net" },
                    "clearance":   { "type": "number", "description": "Minimum copper clearance used when choosing via sites, mm. Omitted: each net's class" },
                    "max_stub":    { "type": "number", "default": 2.5, "description": "Longest stub from pad centre to via centre (mm); low_inductance also keeps the connecting trace within the plane_connection limit" },
                    "lock":        { "type": "boolean", "default": true },
                    "drc_gate":    { "type": "boolean", "default": true, "description": "Run KiCad DRC before and after (project rules, zones refilled) and undo the fan-out if it adds any DRC error" },
                    "dry_run":     { "type": "boolean", "default": false },
                    "exclude_pads": { "type": "array", "items": { "type": "string" }, "description": "Pads ('REF.PAD') to leave out of this fan-out, e.g. one whose via the DRC gate refused" },
                    "verbosity":   { "type": "string", "enum": ["summary", "full"], "default": "summary", "description": "summary: pads lists only the pads that need action (unconnected, failing, unverified, no_site), each with its decision and self-check; full: every pad in pads (those that need action first, needs_action true), plus all_pads, fanouts, skipped and self_check.pads" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { crate::tools::routability::with_floor_report(handle_fanout_to_plane(args, ctx).await, args) }
        )
        .with_board_access(crate::tools::BoardAccess::ApplyModeDependent),
        tool!(
            "plan_specctra_ses_import",
            "Validate a Freerouting Specctra SES against its revision-bound Konnect manifest and the exact live KiCad board. Returns every track and via that would be created and a per-net summary (tracks, vias, length); never mutates or saves the board.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Open source .kicad_pcb used for the DSN export" },
                    "ses_path": { "type": "string", "description": "Freerouting .ses result" },
                    "manifest_path": { "type": "string", "description": "Konnect reverse manifest written with the DSN" },
                    "nets": { "type": "array", "items": { "type": "string" }, "description": "Only these nets' routes (each must be in the routing job)" }
                },
                "required": ["board", "ses_path", "manifest_path"]
            }),
            |args, ctx| async move { handle_plan_specctra_ses_import(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "apply_specctra_ses",
            "Apply a fully validated Freerouting SES to the exact live KiCad board as one undo transaction, without saving over the source. Creates a new candidate .kicad_pcb, proves IPC read-back counts, and runs KiCad DRC (project rules, zones refilled) against the board before the import. accept 'all' (default) keeps every route or none: any new DRC error by identity rolls everything back. accept 'per_net' judges each net on KiCad's DRC of the board, not the router's log: a net is kept when its routes add no DRC error and join something (fewer unconnected items, or none left); a plane net's routes that make one of its pads newly fail plane_connection (a daisy chain, a long stub) are rejected in either mode. Pairs and skew groups are kept or dropped whole. Trials run offline on the imported board's text; an error no net is named in, or another net cut open, is traced to its nets by bisection. The rejected nets' copper is then removed and the kept nets re-imported in one commit; the response's undo block says what Ctrl-Z would do. Every response lists nets[] (status imported/rejected/no_routes, reason, tracks, vias, session and board length, unconnected before/after, complete, new_drc_errors) and unconnected_by_net for the whole board.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Open source .kicad_pcb used for the DSN export" },
                    "ses_path": { "type": "string", "description": "Freerouting .ses result" },
                    "manifest_path": { "type": "string", "description": "Konnect reverse manifest written with the DSN" },
                    "candidate_output_path": { "type": "string", "description": "New .kicad_pcb path. Existing files are never replaced." },
                    "accept": { "type": "string", "enum": ["all", "per_net"], "default": "all", "description": "'all': all routes or none. 'per_net': keep each net that adds no DRC error and joins something" },
                    "require_complete": { "type": "boolean", "default": false, "description": "With accept 'per_net', also drop nets left with unconnected items (no partial routes)" },
                    "nets": { "type": "array", "items": { "type": "string" }, "description": "Import only these nets' routes (each must be in the routing job)" },
                    "groups": { "type": "array", "items": { "type": "array", "items": { "type": "string" } }, "description": "With accept 'per_net': nets kept or dropped together, beyond the pairs and skew groups found in the design intent, the .kicad_dru and _P/_N or +/- names" }
                },
                "required": ["board", "ses_path", "manifest_path", "candidate_output_path"]
            }),
            |args, ctx| async move { handle_apply_specctra_ses(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "add_copper_pour",
            "Alias of pcb_board's add_zone, kept for compatibility: identical arguments, \
             defaults and behaviour. Adds a copper fill zone polygon on a layer/net, trying \
             KiCAD IPC first and falling back to an S-expression file insert (with a warning) \
             only when no live KiCAD answers.",
            crate::tools::pcb_board::zone_schema(),
            |args, ctx| async move { handle_add_copper_pour(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LivePreferredWithFallback),
        tool!(
            "delete_trace",
            "Delete a trace segment identified by its UUID via KiCAD IPC. Refuses UUIDs that are not observed trace segments on the requested board, then verifies the segment is absent before reporting success. Returns the observed preimage and postcondition.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "uuid":  { "type": "string", "description": "UUID of the track segment to delete" }
                },
                "required": ["board", "uuid"]
            }),
            |args, ctx| async move { handle_delete_trace(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "query_traces",
            "List trace segments on the board, optionally filtered by net and/or layer. \
             Each result includes the track's UUID, which delete_trace takes.",
            json!({
                "type": "object",
                "properties": {
                    "board":    { "type": "string" },
                    "net_name": { "type": "string", "description": "Filter by net (optional)" },
                    "layer":    { "type": "string", "description": "Filter by layer (optional)" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_query_traces(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "get_nets_list",
            "Return all nets defined on the PCB via KiCAD IPC.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_nets_list(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "modify_trace",
            "Modify a trace segment by deleting and re-adding it with new parameters.",
            json!({
                "type": "object",
                "properties": {
                    "board":     { "type": "string" },
                    "uuid":      { "type": "string" },
                    "net_name":  { "type": "string" },
                    "layer":     { "type": "string" },
                    "x1": { "type": "number" }, "y1": { "type": "number" },
                    "x2": { "type": "number" }, "y2": { "type": "number" },
                    "width":     { "type": "number", "default": 0.25 }
                },
                "required": ["board", "uuid", "net_name", "layer", "x1", "y1", "x2", "y2"]
            }),
            |args, ctx| async move { handle_modify_trace(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "create_netclass",
            "Create or update a netclass in the project's design rules. Writes \
             net_settings in the sibling .kicad_pro (where KiCad keeps netclasses \
             since v7); the board file is never touched. Requires the project file \
             to exist. Refuses while KiCad holds the board or the project (its \
             ~<project>.kicad_pro.lck), because pcbnew and Eeschema rewrite the project \
             file from their own copy when they save. An update changes only \
             the settings you name. To see what a \
             class holds, call get_netclasses rather than this tool: naming a class \
             that does not exist here creates it with the defaults, so a call meant \
             as a look writes one instead — and its result is nearly \
             indistinguishable from a read of an existing class. The class \
             named 'Default' is special: it is written complete, because KiCad \
             replaces its own default with it and backfills every other class \
             from it. Calling this on an existing, incomplete 'Default' \
             repairs it in place without touching values already set.",
            json!({
                "type": "object",
                "properties": {
                    "board":        { "type": "string", "description": "Path to .kicad_pcb file; the sibling .kicad_pro is edited" },
                    "name":         { "type": "string", "description": "Netclass name (e.g. 'Power')" },
                    "clearance":    { "type": "number", "description": "Clearance in mm", "default": 0.2 },
                    "trace_width":  { "type": "number", "description": "Default trace width in mm", "default": 0.25 },
                    "via_drill":    { "type": "number", "description": "Via drill diameter in mm", "default": 0.4 },
                    "via_diameter": { "type": "number", "description": "Via pad diameter in mm", "default": 0.8 }
                },
                "required": ["board", "name"]
            }),
            |args, ctx| async move { handle_create_netclass(args, ctx).await }
        ),
        tool!(
            "get_netclasses",
            "Read every netclass in the project's design rules, with its settings, \
             its netclass_patterns and the board nets those patterns match. The \
             answer is mixed-source and says so in 'sources': definitions and \
             patterns always come from the sibling .kicad_pro, while the board nets \
             come from the board KiCad holds open where it can and from the saved \
             board file otherwise ('board_source' selects that); KiCad need not be \
             running. Call before create_netclass to see what a class holds — an \
             update changes only the values you name, and this is the only way to \
             see the rest. A net can match several classes: KiCad takes each \
             property from the highest-priority class that sets it (lower number = \
             higher priority) and falls back to Default. Settings are reported \
             resolved, with 'inherits' naming the ones a class takes from the \
             Default rather than setting itself; 'missing_fields' on the \
             Default names settings nothing can resolve. 'orphan_patterns' \
             lists patterns naming a class that does not exist; \
             'unmatched_patterns' lists patterns whose class exists but which \
             fit no net on the board read (null when its nets are \
             unavailable).",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file; the sibling .kicad_pro is read" },
                    "board_source": board_source::board_source_schema()
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_netclasses(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LivePreferredWithFallback),
        tool!(
            "assign_net_to_class",
            "Assign a net to an existing netclass, as a netclass_patterns entry in \
             the sibling .kicad_pro. The class must already exist (create_netclass). \
             Reassigning moves the net's entry to the new class. Refuses while KiCad \
             holds the board or the project (its ~<project>.kicad_pro.lck), because \
             pcbnew and Eeschema rewrite the project file from their own copy when \
             they save.",
            json!({
                "type": "object",
                "properties": {
                    "board":     { "type": "string", "description": "Path to .kicad_pcb file; the sibling .kicad_pro is edited" },
                    "net_name":  { "type": "string", "description": "Net name to assign" },
                    "netclass":  { "type": "string", "description": "Netclass name to assign the net to" }
                },
                "required": ["board", "net_name", "netclass"]
            }),
            |args, ctx| async move { handle_assign_net_to_class(args, ctx).await }
        ),
        tool!(
            "route_differential_pair",
            "Route a differential pair (two parallel traces with a specified gap).",
            json!({
                "type": "object",
                "properties": {
                    "board":    { "type": "string" },
                    "net_pos":  { "type": "string", "description": "Positive net name" },
                    "net_neg":  { "type": "string", "description": "Negative net name" },
                    "layer":    { "type": "string", "default": "F.Cu" },
                    "x1": { "type": "number" }, "y1": { "type": "number" },
                    "x2": { "type": "number" }, "y2": { "type": "number" },
                    "width": { "type": "number", "default": 0.1 },
                    "gap":   { "type": "number", "description": "Gap between pair traces in mm", "default": 0.1 }
                },
                "required": ["board", "net_pos", "net_neg", "x1", "y1", "x2", "y2"]
            }),
            |args, ctx| async move { handle_route_diff_pair(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
    ]
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

async fn handle_add_net(
    args: &serde_json::Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let net_name = match require_str(args, "net_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };

    let content = std::fs::read_to_string(&board_path)?;
    let tree = konnect_sexp::parse_sexp(&content)?;

    if board_is_kicad_10(&tree) {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::UnsupportedCapability {
                capability: "legacy_top_level_net_table".to_string(),
                kicad_version: Some("10".to_string()),
            },
            format!(
                "Cannot add net '{net_name}' to this board: it is in the KiCad 10 format, which has \
             no top-level net table. A net exists only by being named on an item — \
             (net \"{net_name}\") on a pad, segment, via or zone — so there is nothing for a \
             file-level insert to add, and appending a net node would report success while \
             KiCad discarded it on load. Create the net by naming it on copper instead: \
             route_trace / add_via / add_copper_pour take a net_name, as does assigning a pad \
             in KiCad. get_nets_list reads the live net list over IPC."
            ),
        ));
    }

    // Pre-KiCad-10: the top-level table is real, so an insert is meaningful.
    // The next id is one past the highest in use — not the number of "(net "
    // occurrences in the file, which counted every reference on every pad,
    // segment and zone and so collided with existing ids almost immediately.
    let declarations = tree
        .children()
        .into_iter()
        .flatten()
        .filter(|node| node.head() == Some("net"));
    let mut highest_id = 0_i64;
    for declaration in declarations {
        let Some(id) =
            konnect_sexp::net::net_id(declaration).and_then(|value| value.parse::<i64>().ok())
        else {
            continue;
        };
        highest_id = highest_id.max(id);
        if konnect_sexp::net::net_name(declaration) == Some(net_name.as_str()) {
            return Ok(CallToolResult::json(&json!({
                "net_id": id,
                "net_name": net_name,
                "created": false
            })));
        }
    }
    let net_id = highest_id.checked_add(1).context("net ID overflow")?;
    let escaped_name = net_name
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    // Insert before the last closing paren
    let close_pos = content.rfind(')').unwrap_or(content.len());
    let prefix = if content[..close_pos].ends_with(eol) {
        ""
    } else {
        eol
    };
    let net_sexp = format!("{prefix}\t(net {net_id} \"{escaped_name}\"){eol}");
    let new_content = apply_edits(content.clone(), vec![SexpEdit::insert(close_pos, net_sexp)]);
    write_atomic_if_unchanged(&board_path, &content, &new_content)?;

    Ok(CallToolResult::json(
        &json!({ "net_id": net_id, "net_name": net_name, "created": true }),
    ))
}

/// Whether a board is in the KiCad 10 format, where nets are implicit.
///
/// The detection (shape first, version fallback) moved to
/// [`konnect_sexp::net::names_nets_in_place`] so the write side (#192) shares
/// it; this wrapper keeps the call sites readable.
fn board_is_kicad_10(tree: &konnect_sexp::SexpNode) -> bool {
    konnect_sexp::net::names_nets_in_place(tree)
}

async fn handle_route_trace(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let net_name = match require_str(args, "net_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let layer = match require_str(args, "layer") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let x1 = match require_f64(args, "x1") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y1 = match require_f64(args, "y1") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let x2 = match require_f64(args, "x2") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y2 = match require_f64(args, "y2") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let width = args["width"].as_f64().unwrap_or(0.25);

    let net_ipc = net_name.clone();
    let layer_ipc = layer.clone();
    ipc!(ctx, args, |c| c
        .add_track(&net_ipc, &layer_ipc, width, x1, y1, x2, y2));
    Ok(CallToolResult::json(&json!({
        "net": net_name, "layer": layer, "width": width,
        "from": { "x": x1, "y": y1 }, "to": { "x": x2, "y": y2 }
    })))
}

async fn handle_route_pad_to_pad(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let net_name = match require_str(args, "net_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let ref1 = match require_str(args, "ref1") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let pad1 = match require_str(args, "pad1") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let ref2 = match require_str(args, "ref2") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let pad2 = match require_str(args, "pad2") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let layer = args["layer"].as_str().unwrap_or("F.Cu").to_string();
    let width = args["width"].as_f64().unwrap_or(0.25);

    // Both pads come from the board open in KiCad, the one the tracks are
    // written to. The saved file lags any unsaved move, including
    // move_component's own, and routing to it left a dangling track (#700).
    let (net_ipc, layer_ipc) = (net_name.clone(), layer.clone());
    let ends = [(ref1.clone(), pad1.clone()), (ref2.clone(), pad2.clone())];
    let routed = ipc!(ctx, args, |c, document| {
        let [(ref1, pad1), (ref2, pad2)] = &ends;
        let (x1, y1) = match get_live_pad(c, &document, ref1, pad1)? {
            Ok(at) => at,
            Err(message) => return Ok(Err(message)),
        };
        let (x2, y2) = match get_live_pad(c, &document, ref2, pad2)? {
            Ok(at) => at,
            Err(message) => return Ok(Err(message)),
        };
        let segments: &[_] = if (x1 - x2).abs() < 0.01 || (y1 - y2).abs() < 0.01 {
            // Already axis-aligned: single segment
            &[(x1, y1, x2, y2)]
        } else {
            // L-bend: horizontal then vertical
            &[(x1, y1, x2, y1), (x2, y1, x2, y2)]
        };
        c.add_tracks_in(document, &net_ipc, &layer_ipc, width, segments)?;
        Ok(Ok(((x1, y1), (x2, y2))))
    });
    let ((x1, y1), (x2, y2)) = match routed {
        Ok(ends) => ends,
        Err(message) => return Ok(CallToolResult::error(message)),
    };

    Ok(CallToolResult::json(&json!({
        "routed": true,
        "net": net_name, "layer": layer, "width": width,
        "from": { "ref": ref1, "pad": pad1, "x": x1, "y": y1 },
        "to":   { "ref": ref2, "pad": pad2, "x": x2, "y": y2 },
        "source": "ipc"
    })))
}

/// A pad's board position on the live board, or the tool error naming what
/// is missing from it.
fn get_live_pad(
    c: &konnect_ipc::client::KiCadIpcClient,
    document: &konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
    reference: &str,
    pad: &str,
) -> anyhow::Result<Result<(f64, f64), String>> {
    let Some(pads) = c.get_footprint_pads_in(document.clone(), reference)? else {
        return Ok(Err(format!(
            "Footprint '{reference}' not found on the board open in KiCad"
        )));
    };
    Ok(pads
        .iter()
        .find(|p| p.number == pad)
        .map(|p| (p.x, p.y))
        .ok_or_else(|| format!("Pad '{pad}' not found on '{reference}'")))
}

/// Set the lock state of tracks, arcs and vias, optionally only on `nets`.
/// Returns the items that need an update and per-type counts.
fn set_lock_state(
    items: Vec<prost_types::Any>,
    locked: bool,
    nets: Option<&std::collections::BTreeSet<String>>,
) -> anyhow::Result<(Vec<prost_types::Any>, serde_json::Value)> {
    use konnect_ipc::gen::kiapi::board::types::{Arc, Track, Via};
    use konnect_ipc::gen::kiapi::common::types::LockedState;
    let target = if locked { LockedState::LsLocked } else { LockedState::LsUnlocked } as i32;
    let wanted = |net: Option<&konnect_ipc::gen::kiapi::board::types::Net>| {
        nets.is_none_or(|nets| net.is_some_and(|net| nets.contains(&net.name)))
    };
    let mut updates = Vec::new();
    let mut counts = BTreeMap::<&str, [usize; 2]>::new();
    for item in items {
        macro_rules! retarget {
            ($ty:ty, $url:literal, $key:literal) => {{
                let mut value = <$ty>::decode(item.value.as_slice())?;
                if !wanted(value.net.as_ref()) {
                    continue;
                }
                let entry = counts.entry($key).or_default();
                if value.locked == target {
                    entry[1] += 1;
                } else {
                    entry[0] += 1;
                    value.locked = target;
                    // Review G-M1: a via's teardrop and free flag, and any
                    // later KiCad's field, go back as KiCad sent them.
                    updates.push(konnect_ipc::wire::pack_keeping_unknown(&item.value, &value, $url)?);
                }
            }};
        }
        if konnect_ipc::builders::any_is(&item, "kiapi.board.types.Track") {
            retarget!(Track, "kiapi.board.types.Track", "tracks");
        } else if konnect_ipc::builders::any_is(&item, "kiapi.board.types.Arc") {
            retarget!(Arc, "kiapi.board.types.Arc", "arcs");
        } else if konnect_ipc::builders::any_is(&item, "kiapi.board.types.Via") {
            retarget!(Via, "kiapi.board.types.Via", "vias");
        }
    }
    let summary = counts
        .into_iter()
        .map(|(key, [changed, already])| (key.to_string(), json!({ "changed": changed, "already": already })))
        .collect::<serde_json::Map<_, _>>();
    Ok((updates, serde_json::Value::Object(summary)))
}

async fn handle_lock_routing(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    use konnect_ipc::gen::kiapi::common::types::KiCadObjectType as ObjectType;
    let board = get_path(args, "board")?;
    let locked = args["locked"].as_bool().unwrap_or(true);
    let nets = args["nets"].as_array().map(|nets| {
        nets.iter()
            .filter_map(|net| net.as_str().map(str::to_string))
            .collect::<std::collections::BTreeSet<_>>()
    });
    let types = [ObjectType::KotPcbTrace, ObjectType::KotPcbArc, ObjectType::KotPcbVia];
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let items = client.get_items_of_types_in(document.clone(), &types)?;
        let (updates, counts) = set_lock_state(items, locked, nets.as_ref())?;
        let changed = updates.len();
        if changed == 0 {
            // Nothing to commit: a failed read-back is an ordinary failure.
            let after = client.get_items_of_types_in(document, &types)?;
            set_lock_state(after, locked, nets.as_ref())?;
            return Ok(Ok((changed, counts)));
        }
        let label = if locked { "Lock routing" } else { "Unlock routing" };
        client.run_commit(label, |client| client.update_items_in(document.clone(), updates))?;
        // Read back: nothing in scope may still be in the old state. From
        // here the commit is in KiCad (review F-COMMIT1).
        let after = konnect_ipc::after_commit!("read_back", client.get_items_of_types_in(document, &types));
        let (remaining, _) = konnect_ipc::after_commit!("read_back", set_lock_state(after, locked, nets.as_ref()));
        if !remaining.is_empty() {
            return Ok(Err(konnect_ipc::AfterCommitFailure::new(
                "read_back",
                format!("KiCad accepted the update but {} item(s) still read back in the old lock state", remaining.len()),
            )));
        }
        Ok(Ok((changed, counts)))
    })
    .await?;
    let label = if locked { "Lock routing" } else { "Unlock routing" };
    match result {
        Ok(Ok((changed, counts))) => Ok(CallToolResult::json(&json!({
            "locked": locked,
            "changed": changed,
            "by_type": counts,
            "readback": "verified"
        }))),
        Ok(Err(after)) => Ok(crate::tools::commit_outcome::after_commit_reply(
            "lock_routing",
            &format!("one KiCad undo step ('{label}')"),
            &after,
            json!({"locked": locked}),
        )),
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("lock_routing", "failed", &failure)),
    }
}

/// Per-net fan-out and route sizes from the one rule resolver
/// (`routability::NetRules`, Pass 26 review M3): the net's class by
/// `netclass_assignments`, then `netclass_patterns`, else `Default`; its
/// width raised to any `.kicad_dru` minimum that names the net; the class
/// via size. A board with no readable project gets the built-in defaults
/// for every net.
pub(crate) fn netclass_fanout_options(
    board: &Path,
) -> impl Fn(&str) -> crate::tools::fanout::FanoutOptions + Send + 'static {
    use crate::tools::fanout::FanoutOptions;
    let rules = crate::tools::routability::NetRules::for_board(board);
    move |net: &str| {
        let defaults = FanoutOptions::default();
        let Some(rules) = &rules else { return defaults };
        let (track_width_mm, clearance_mm) = rules.rule(net);
        let (via_size_mm, via_drill_mm) = rules.via(net).unwrap_or((defaults.via_size_mm, defaults.via_drill_mm));
        FanoutOptions { via_size_mm, via_drill_mm, track_width_mm, clearance_mm, ..defaults }
    }
}

#[cfg(test)]
pub(crate) fn netclass_fanout_options_for_tests(board: &Path) -> impl Fn(&str) -> crate::tools::fanout::FanoutOptions + Send + 'static {
    netclass_fanout_options(board)
}

/// KiCad netclass pattern match: `*` and `?` wildcards, otherwise exact.
/// Review C-L7: the iterative matcher, linear in practice; the recursive one
/// was exponential in the number of `*`.
pub(crate) fn glob_matches(pattern: &str, name: &str) -> bool {
    wildcard_matches(pattern, name)
}

async fn handle_fanout_to_plane(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    use crate::tools::fanout::{board_with_plan, plan_with_judge, FanoutOptions, LowInductance};
    let board = get_path(args, "board")?;
    // Sizes come from each net's net class in the .kicad_pro; explicit
    // arguments override them for every net.
    let classes = netclass_fanout_options(&board);
    let overrides = [
        ("via_size", args["via_size"].as_f64()),
        ("via_drill", args["via_drill"].as_f64()),
        ("track_width", args["track_width"].as_f64()),
        ("clearance", args["clearance"].as_f64()),
        ("max_stub", args["max_stub"].as_f64()),
    ];
    // Review G-L1: a via grid inside a large pad is the caller's choice.
    let vias_in_large_pads = match args["vias_in_large_pads"].as_str().unwrap_or("grid") {
        "grid" => true,
        "never" => false,
        _ => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::InvalidArgument { field: "vias_in_large_pads".into(), reason: "must be 'grid' or 'never'".into() },
                "invalid vias_in_large_pads: must be 'grid' or 'never'",
            ))
        }
    };
    let large_pad_mm = match args.get("large_pad_mm") {
        None | Some(serde_json::Value::Null) => FanoutOptions::default().large_pad_mm,
        Some(v) => match v.as_f64().filter(|v| v.is_finite() && *v > 0.0) {
            Some(v) => v,
            None => {
                return Ok(CallToolResult::error_kind(
                    ToolErrorKind::InvalidArgument { field: "large_pad_mm".into(), reason: "must be a number > 0".into() },
                    "invalid large_pad_mm: must be a number > 0",
                ))
            }
        },
    };
    let options_for = move |net: &str| {
        let mut options = classes(net);
        options.large_pad_mm = if vias_in_large_pads { large_pad_mm } else { f64::INFINITY };
        for (key, value) in overrides {
            if let Some(value) = value {
                match key {
                    "via_size" => options.via_size_mm = value,
                    "via_drill" => options.via_drill_mm = value,
                    "track_width" => options.track_width_mm = value,
                    "clearance" => options.clearance_mm = value,
                    _ => options.max_stub_mm = value,
                }
            }
        }
        options
    };
    let check: FanoutOptions = options_for("");
    if !(check.via_drill_mm > 0.0 && check.via_size_mm > check.via_drill_mm)
        || check.track_width_mm <= 0.0
        || check.clearance_mm < 0.0
        || check.max_stub_mm <= 0.0
    {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: "via_size".to_string(),
                reason: "need via_size > via_drill > 0, track_width > 0, clearance >= 0, max_stub > 0"
                    .to_string(),
            },
            "invalid fan-out geometry",
        ));
    }
    let invalid = |field: &str, reason: &str| {
        CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: field.to_string(), reason: reason.to_string() },
            format!("invalid {field}: {reason}"),
        )
    };
    let legacy = match args["mode"].as_str().unwrap_or("low_inductance") {
        "low_inductance" => false,
        "legacy" => true,
        _ => return Ok(invalid("mode", "must be 'low_inductance' or 'legacy'")),
    };
    let share_with_ic = match args["share_with_ic"].as_str().unwrap_or("auto") {
        "auto" => true,
        "never" => false,
        _ => return Ok(invalid("share_with_ic", "must be 'auto' or 'never'")),
    };
    let via_in_pad = match args["via_in_pad"].as_str().unwrap_or("never") {
        "never" => false,
        "filled_capped" => true,
        _ => return Ok(invalid("via_in_pad", "must be 'never' or 'filled_capped'")),
    };
    let mut settings = LowInductance { share_with_ic, via_in_pad, vias_in_large_pads, large_pad_mm, ..LowInductance::default() };
    if let Some(gap) = args["via_hole_gap"].as_f64() {
        if !(0.0..=2.0).contains(&gap) {
            return Ok(invalid("via_hole_gap", "must be between 0 and 2 mm"));
        }
        settings.hole_gap_mm = gap;
    }
    if let Some(gap) = args["share_max_gap"].as_f64() {
        if !(0.0..=2.0).contains(&gap) {
            return Ok(invalid("share_max_gap", "must be between 0 and 2 mm"));
        }
        settings.share_max_gap_mm = Some(gap);
    }
    settings.avoid_courtyards = args["avoid_courtyards"].as_bool().unwrap_or(settings.avoid_courtyards);
    // Pass 34 (board-run N9): keep new vias clear of every hole-to-hole rule
    // the board's DRC applies (warnings included).
    settings.pad_hole_gap = crate::tools::fanout::hole_rules_for_board(&board);
    // The judge's limits and exceptions come from the intent beside the board.
    let (intent, intent_file) = match crate::tools::design_intent::intent_for_board(&board) {
        Ok(found) => found,
        Err(error) => return Ok(invalid("board", &format!("the design intent beside the board cannot be used: {error:#}"))),
    };
    let requested_nets = args["nets"].as_array().map(|nets| {
        nets.iter()
            .filter_map(|net| net.as_str().map(str::to_string))
            .collect::<Vec<_>>()
    });
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let lock = args["lock"].as_bool().unwrap_or(true);
    let drc_gate = args["drc_gate"].as_bool().unwrap_or(true);
    // Pads the caller keeps out of this fan-out (`REF.PAD`), e.g. one whose
    // via the DRC gate refused (review M2).
    let exclude_pads: BTreeSet<String> = match &args["exclude_pads"] {
        serde_json::Value::Null => BTreeSet::new(),
        serde_json::Value::Array(items) => match items.iter().map(|v| v.as_str().map(|p| p.trim().to_string()).filter(|p| p.contains('.'))).collect::<Option<BTreeSet<_>>>() {
            Some(pads) => pads,
            None => return Ok(invalid("exclude_pads", "must be an array of 'REF.PAD' names")),
        },
        _ => return Ok(invalid("exclude_pads", "must be an array of 'REF.PAD' names")),
    };
    let verbose = match args["verbosity"].as_str().unwrap_or("summary") {
        "summary" => false,
        "full" => true,
        _ => return Ok(invalid("verbosity", "must be 'summary' or 'full'")),
    };
    let cli_path = ctx.config.kicad_cli.clone();
    let runtime = tokio::runtime::Handle::current();
    let board_for_gate = board.canonicalize().unwrap_or_else(|_| board.clone());
    let nets_for_plan = requested_nets.clone();
    let board_for_rip = board.clone();
    let planner = {
        let settings = settings.clone();
        let intent = intent.clone();
        move |tree: &konnect_sexp::SexpNode| -> anyhow::Result<_> {
            // Pass 34 (N3): plan_with_judge plans on the board in canonical
            // order (an item shuffle alone moved 11 of 65 module vias at
            // f4068cc); the rip-up completion and the plane nets read the
            // same order.
            let canonical = crate::tools::canonical::canonical_board(tree);
            let tree = &canonical;
            // The plane nets by the one rule every Tier 2 tool shares
            // (`plane_status`, Pass 26 review H1).
            let nets = nets_for_plan.clone().unwrap_or_else(|| crate::tools::plane_status::PlaneNets::read(tree, &intent).fanout_nets());
            if nets.is_empty() {
                anyhow::bail!("no plane nets: no net has an inner-layer pour that is a plane (a pour over a quarter of the board, or the intent's plane_layers / role plane; a 2-layer board without a plane: the plane rule does not apply, declare a no_plane exception in the intent); pass `nets` to name them");
            }
            let (mut plan, before) = plan_with_judge(tree, &nets, &options_for, legacy, &settings, &intent);
            exclude_from_plan(&mut plan, &exclude_pads);
            // Pass 34 (L-d): decision-ready rip-up arguments for part moves.
            for d in plan.pads.iter_mut() {
                if let Some(advice) = d.site_advice.as_mut() {
                    complete_move_rip_args(advice, tree, &board_for_rip);
                }
            }
            Ok((plan, before))
        }
    };
    let planner = std::sync::Arc::new(planner);
    let live_planner = planner.clone();

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let snapshot = client.save_document_to_string_in(document.clone())?;
        let tree = konnect_sexp::parse_sexp(&snapshot).context("parse live board snapshot")?;
        let (fanout, before) = live_planner(&tree)?;
        if dry_run || fanout.fanouts.is_empty() {
            let after = (!fanout.fanouts.is_empty()).then(|| board_with_plan(&snapshot, &fanout));
            return Ok(Ok((fanout, before, 0usize, None, after.or(Some(snapshot)))));
        }
        let codes = client
            .get_nets_in(document.clone())?
            .into_iter()
            .map(|net| (net.name, net.netcode))
            .collect::<BTreeMap<_, _>>();
        let locked = if lock {
            konnect_ipc::gen::kiapi::common::types::LockedState::LsLocked
        } else {
            konnect_ipc::gen::kiapi::common::types::LockedState::LsUnlocked
        } as i32;
        let items = fanout_ipc_items(&fanout, &codes, locked)?;
        // The plan was made from this exact revision.
        if client.save_document_to_string_in(document.clone())? != snapshot {
            anyhow::bail!("the board changed while the fan-out was planned; retry");
        }
        if drc_gate {
            let units = fanout_item_units(&fanout);
            let shares: Vec<(String, String)> = fanout
                .fanouts
                .iter()
                .filter_map(|f| f.shares_via_of.as_ref().map(|owner| (unit_key(&format!("{}.{}", f.reference, f.pad), f.pad_x, f.pad_y), owner.clone())))
                .collect();
            let evidence = match gated_fanout_commit(client, document.clone(), &snapshot, items, &units, &shares, &board_for_gate, &cli_path, &runtime)? {
                Ok(evidence) => evidence,
                Err(after) => return Ok(Err(after)),
            };
            // The fan-out is committed: a failed read-back loses only the
            // self-check, never the success (review L1).
            let after = client.save_document_to_string_in(document).ok();
            return Ok(Ok((fanout, before, evidence.created, Some(evidence), after)));
        }
        let expected = items.len();
        let created = client.run_commit("Fan out to plane", |client| {
            client.create_items_in_returning(document.clone(), items)
        })?;
        // Review F-COMMIT1: the created items are on the board.
        if created.len() != expected {
            return Ok(Err(konnect_ipc::AfterCommitFailure::new("count_check", format!("KiCad created {} of {} fan-out items", created.len(), expected))));
        }
        let after = client.save_document_to_string_in(document).ok();
        Ok(Ok((fanout, before, created.len(), None, after)))
    })
    .await?;
    // KiCad is not serving the board: a dry run plans from the saved file.
    let (result, board_source) = match result {
        Err(konnect_ipc::IpcFailure::Unreachable(_)) if dry_run => (plan_saved(&board, &*planner).map(Ok), "saved_file"),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) if dry_run && error.proves_not_open() => (plan_saved(&board, &*planner).map(Ok), "saved_file"),
        Err(konnect_ipc::IpcFailure::Unreachable(message)) => {
            return Ok(crate::tools::commit_outcome::with_outcome(
                CallToolResult::error(format!("fanout_to_plane: KiCad is not reachable ({message}); applying needs the board open in KiCad, dry_run plans from the saved file")),
                konnect_ipc::CommitOutcome::NotCommitted,
            ))
        }
        other => (other, "ipc"),
    };
    match result {
        Ok(Err(after)) => Ok(crate::tools::commit_outcome::after_commit_reply(
            "fanout_to_plane",
            "one KiCad commit ('Fan out to plane')",
            &after,
            json!({"dry_run": false, "drc_gate": drc_gate}),
        )),
        Ok(Ok(outcome)) => Ok(CallToolResult::json(&fanout_response(
            outcome,
            &FanoutRequestEcho { dry_run, drc_gate, lock, legacy, board_source, settings: &settings, intent: &intent, intent_file: intent_file.as_deref(), verbose },
        ))),
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("fanout_to_plane", "failed", &failure)),
    }
}

/// What the response echoes of the request.
pub(crate) struct FanoutRequestEcho<'a> {
    pub(crate) dry_run: bool,
    pub(crate) drc_gate: bool,
    pub(crate) lock: bool,
    pub(crate) legacy: bool,
    pub(crate) board_source: &'static str,
    pub(crate) settings: &'a crate::tools::fanout::LowInductance,
    pub(crate) intent: &'a crate::tools::design_intent::DesignIntent,
    pub(crate) intent_file: Option<&'a Path>,
    /// `verbosity: "full"`: every pad, fan-out and skip; else only the pads
    /// that need action (Tier 2 review M4).
    pub(crate) verbose: bool,
}

/// The IPC items for a plan: a via where the item places one (a tie into an
/// exposed pad and a stub to a shared IC via place none; Pass 24: ties used
/// to get one too) and a stub unless the via is in the pad.
fn fanout_ipc_items(
    fanout: &crate::tools::fanout::FanoutPlan,
    codes: &BTreeMap<String, i32>,
    locked: i32,
) -> anyhow::Result<Vec<prost_types::Any>> {
    let mut items = Vec::new();
    for item in &fanout.fanouts {
        let code = *codes.get(&item.net).with_context(|| format!("live board has no net '{}'", item.net))?;
        if item.via {
            let mut via = konnect_ipc::builders::build_via(&item.net, code, item.via_x, item.via_y, item.via_drill_mm, item.via_size_mm);
            via.locked = locked;
            items.push(konnect_ipc::builders::pack_any(&via, "kiapi.board.types.Via"));
        }
        if !item.in_pad {
            // Pass 32 (#5): a dog-leg stub is two tracks through its elbow.
            for w in item.stub_points().windows(2) {
                let mut stub = konnect_ipc::builders::build_track(&item.net, code, &item.layer, item.track_width_mm, w[0].0, w[0].1, w[1].0, w[1].1);
                stub.locked = locked;
                items.push(konnect_ipc::builders::pack_any(&stub, "kiapi.board.types.Track"));
            }
        }
    }
    Ok(items)
}

/// `text` cut to at most `n` characters, at a word or list boundary.
fn cut_words(text: &str, n: usize) -> String {
    if text.chars().count() <= n {
        return text.to_string();
    }
    let head: String = text.chars().take(n).collect();
    match head.rfind([',', ';', ' ']) {
        Some(at) if at > n / 2 => format!("{}…", head[..at].trim_end_matches([',', ';', ' '])),
        _ => format!("{head}…"),
    }
}

/// The response, with the judge's self-check on the planned or applied board.
///
/// Action first (Tier 2 review H2): `unconnected_pads` (plane pads with no
/// way down after the fan-out, e.g. `no_site`), `needs_action` (those plus
/// pads still failing or unverified) and `next_step` naming them. By default
/// `pads` holds only those pads, each with its decision and its self-check;
/// `verbosity: "full"` adds every pad, `fanouts`, `skipped` and
/// `self_check.pads` (review M4).
pub(crate) fn fanout_response((fanout, before, created, gate, after): FanoutOutcome, echo: &FanoutRequestEcho) -> serde_json::Value {
    use crate::tools::fanout::self_check;
    let nets = fanout.nets.clone();
    let applied = !echo.dry_run && !fanout.fanouts.is_empty();
    let after_tree = after.as_deref().and_then(|text| konnect_sexp::parse_sexp(text).ok());
    let after_verdicts = after_tree.as_ref().map(|tree| crate::tools::design_intent::plane_verdicts(tree, echo.intent));
    let after_status = after_tree.as_ref().zip(after_verdicts.as_deref()).map(|(tree, v)| {
        crate::tools::plane_status::PlaneStatus::from_verdicts(tree, crate::tools::plane_status::PlaneNets::read(tree, echo.intent), v)
    });
    let stage = if echo.dry_run && !fanout.fanouts.is_empty() {
        "planned (dry run: the plan's items added to the board text, zones not refilled)"
    } else if applied {
        "applied (read back from KiCad)"
    } else {
        "nothing to place: the board as it is"
    };
    let mut check = match after_verdicts.as_deref() {
        Some(v) => self_check(v, &nets),
        None if applied => json!({"note": "the fan-out was applied, but the board could not be read back from KiCad, so there is no self-check: run check_design_intent"}),
        None => serde_json::Value::Null,
    };
    if let serde_json::Value::Object(m) = &mut check {
        m.insert("stage".into(), json!(stage));
        m.insert("before".into(), self_check(&before, &nets)["summary"].clone());
    }
    let failing = check["failing"].as_u64().unwrap_or(0);
    let shared = fanout.fanouts.iter().filter(|f| f.shares_via_of.is_some()).count();
    let vias = fanout.fanouts.iter().filter(|f| f.via).count();
    let settings = echo.settings;
    // One row per pad that needs action: its self-check (not `pass`) or a
    // decision that placed nothing it needed, with that decision's reason.
    let same_pad = |d: &crate::tools::fanout::PadDecision, row: &serde_json::Value| match (row["pad_uuid"].as_str(), d.pad_uuid.as_deref()) {
        (Some(a), Some(b)) => a == b,
        _ => row["pad"] == json!(d.pad) && row["at"].as_array().is_some_and(|at| at.len() == 2 && (at[0].as_f64().unwrap_or(f64::NAN) - d.at[0]).abs() < 1e-3 && (at[1].as_f64().unwrap_or(f64::NAN) - d.at[1]).abs() < 1e-3),
    };
    let check_rows: Vec<serde_json::Value> = check["pads"].as_array().cloned().unwrap_or_default();
    // Pads whose fan-out the DRC gate refused (review Low 1): their row says
    // so, with the error, instead of the planned decision.
    let rejected: Vec<&RejectedPad> = gate.as_ref().map(|g| g.rejected_pads.iter().collect()).unwrap_or_default();
    let refused_of = |pad: &serde_json::Value, at: &serde_json::Value| {
        rejected.iter().copied().find(|r| {
            json!(r.pad) == *pad
                && r.at.is_none_or(|ra| at.as_array().is_some_and(|xy| xy.len() == 2 && (xy[0].as_f64().unwrap_or(f64::NAN) - ra[0]).abs() < 1e-3 && (xy[1].as_f64().unwrap_or(f64::NAN) - ra[1]).abs() < 1e-3))
        })
    };
    let refused_reason = |r: &RejectedPad| {
        format!(
            "the DRC gate refused its fan-out ({}); planning it again gives the same via: leave it out with exclude_pads, or remove the cause (move the part or the rule's object) or declare an intent exception",
            r.errors.iter().map(|e| format!("{}: {}", e.rule, e.description)).collect::<Vec<_>>().join("; ")
        )
    };
    let mut action_pads: Vec<serde_json::Value> = Vec::new();
    for row in check_rows.iter().filter(|r| r["status"] != "pass") {
        let decision = fanout.pads.iter().find(|d| same_pad(d, row));
        let state = after_status
            .as_ref()
            .and_then(|st| st.pads.iter().find(|p| p.pad == row["pad"].as_str().unwrap_or("") && p.at == row["at"]))
            .map(|p| p.state);
        // Pass 28, Low 7: an excepted pad whose copper reaches its net is
        // closed: no action.
        if state == Some("excepted") {
            continue;
        }
        let advice = decision.and_then(|d| d.site_advice.clone());
        let (decision, reason) = match refused_of(&row["pad"], &row["at"]) {
            Some(r) => (Some("refused_by_drc"), Some(refused_reason(r))),
            None => (decision.map(|d| d.action), decision.map(|d| d.reason.clone())),
        };
        action_pads.push(json!({
            "pad": row["pad"], "pad_uuid": row["pad_uuid"], "at": row["at"], "net": row["net"],
            "state": state, "status": row["status"], "connection": row["connection"], "detail": row["detail"],
            "decision": decision, "decision_reason": reason, "site_advice": advice,
        }));
    }
    // A no_site or not_planned pad the judge has no row for (a net it does
    // not judge, e.g. `nets: ["+5V"]` that is no plane): open, since no via
    // was placed (review Low 11).
    for d in fanout.pads.iter().filter(|d| matches!(d.action, "no_site" | "not_planned")) {
        if !check_rows.iter().any(|row| same_pad(d, row)) {
            action_pads.push(json!({ "pad": d.pad, "pad_uuid": d.pad_uuid, "at": d.at, "net": d.net, "state": "unconnected", "decision": d.action, "decision_reason": d.reason, "site_advice": d.site_advice }));
        }
    }
    // Through-hole pads the plane's fill does not reach (no fan-out drops a
    // via for them): open too, from the same plane_status.
    if let Some(st) = &after_status {
        for p in st.pads.iter().filter(|p| p.connection == "off_plane_fill" && nets.contains(&p.net)) {
            action_pads.push(json!({
                "pad": p.pad, "pad_uuid": p.pad_uuid, "at": p.at, "net": p.net,
                "state": p.state, "status": p.judge, "connection": p.connection, "detail": p.detail,
                "decision": "through_hole", "decision_reason": "a through-hole pad: no via is planned for it, and the plane's fill does not reach it",
            }));
        }
    }
    let unconnected: Vec<&serde_json::Value> = action_pads.iter().filter(|p| p["state"] == "unconnected" || p["state"].as_str().is_some_and(crate::tools::plane_status::is_excepted_open)).collect();
    let left_nets: Vec<String> = after_status.as_ref().map(|st| st.nets.left_to_planes()).unwrap_or_default();
    let open_left: BTreeSet<String> = unconnected.iter().filter_map(|p| p["net"].as_str()).filter(|n| left_nets.iter().any(|l| l == n)).map(str::to_string).collect();
    let refused: Vec<String> = rejected.iter().map(|r| format!("{} ({})", r.pad, r.errors.first().map_or("", |e| e.rule.as_str()))).collect();
    let refused_note = if refused.is_empty() {
        String::new()
    } else {
        format!(
            "The DRC gate refused the fan-out of {} pad(s) ({}): their items were removed and the rest kept; the undo history holds 2 entries from this call, and one Ctrl-Z re-creates the refused items. Planning them again gives the same vias: pass them in exclude_pads, or remove the cause. ",
            refused.len(),
            refused.join(", ")
        )
    };
    // A split or unfilled plane, and pads landing only on a smaller piece
    // (review H-A).
    let fill_note: String = after_status
        .as_ref()
        .map(|st| {
            st.nets
                .nets
                .values()
                .filter(|n| nets.contains(&n.net))
                .filter_map(|n| n.fill_issue.as_ref())
                .map(|f| format!("{} ", f.detail.trim_end_matches('.')))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    let unverified = action_pads.iter().filter(|p| p["status"] == "unverified" && p["state"] != "unconnected").count();
    let fill_note = if fill_note.is_empty() {
        String::new()
    } else {
        format!("{}({} pad(s) are unverified, many landing only on a smaller piece). ", fill_note, unverified)
    };
    let next_step = if !unconnected.is_empty() {
        let names: Vec<String> = unconnected
            .iter()
            .take(8)
            .map(|p| {
                let why = if p["decision_reason"].as_str().is_some_and(|r| r.contains("no zone on an inner layer")) {
                    ": its net has no inner plane, so fanout_to_plane cannot drop it; it is routed as an ordinary net (export_specctra_dsn)".to_string()
                } else if p["state"] == "excepted_unconnected" {
                    ": an intent exception covers it but it has no copper: route it as the exception says with route_path (the autorouter is not given this net)".to_string()
                } else if p["state"] == "excepted_island" {
                    ": an intent exception covers it, but its copper is an isolated island (it reaches no plane fill or joined pad): route it on as the exception says with route_path (the autorouter is not given this net)".to_string()
                } else if p["connection"] == "off_plane_fill" {
                    ": a through-hole pad the plane's fill does not reach (join it with a track to a plane via)".to_string()
                } else {
                    match p["decision"].as_str() {
                        Some("refused_by_drc") => ": refused by the DRC gate (exclude_pads)".to_string(),
                        _ => match p["site_advice"]["text"].as_str() {
                            Some(advice) => format!(": {advice}"),
                            None => p["decision_reason"].as_str().map(|r| r.split("; refused sites: ").nth(1).map(|b| format!(": blocked by {}", cut_words(b, 140))).unwrap_or_default()).unwrap_or_default(),
                        },
                    }
                };
                format!("{} ({}){why}", p["pad"].as_str().unwrap_or(""), p["net"].as_str().unwrap_or(""))
            })
            .collect();
        format!(
            "{refused_note}{fill_note}{} plane pad(s) still have no way down to their plane: {}{}. {}{}",
            unconnected.len(),
            names.join("; "),
            if unconnected.len() > 8 { "; …" } else { "" },
            if open_left.is_empty() {
                String::new()
            } else {
                format!(
                    "export_specctra_dsn leaves {} to the plane (out of the routing job), so the autorouter will not connect these pads. ",
                    open_left.iter().cloned().collect::<Vec<_>>().join(", ")
                )
            },
            // Pass 28, Low 6: the site_advice sentence only when a listed pad has one.
            if unconnected.iter().any(|p| p["site_advice"].is_object()) {
                "Each pad's site_advice says the smallest change that frees a site (a rip-up checked against every site, or a part to move); after it, run fanout_to_plane again; or declare an intent exception with its source and route the pad with route_path."
            } else {
                ""
            }
        )
        .trim_end()
        .to_string()
    } else if failing > 0 {
        format!("{failing} pad(s) still fail plane_connection: see pads; a no_site decision names what blocks each site (move the part, free the site, or declare an exception with its source)")
    } else if !refused_note.is_empty() || !fill_note.is_empty() {
        format!("{refused_note}{fill_note}").trim_end().to_string()
    } else if echo.drc_gate && applied {
        "KiCad DRC found no new errors (zones refilled); autoroute the remaining nets.".to_string()
    } else {
        "Refill zones and run DRC.".to_string()
    };
    let mut decisions: BTreeMap<&str, usize> = BTreeMap::new();
    for d in &fanout.pads {
        *decisions.entry(d.action).or_default() += 1;
    }
    // Legacy mode makes no per-pad decisions: count its fan-outs and skips
    // (re-review Low 13).
    if fanout.pads.is_empty() && fanout.mode == "legacy" {
        decisions.insert("via", fanout.fanouts.iter().filter(|f| f.via).count());
        decisions.insert("skipped", fanout.skipped.len());
        decisions.insert("through_hole", fanout.through_hole_pads);
    }
    let mut out = json!({
        "unconnected_pads": unconnected.len(),
        "needs_action": action_pads.len(),
        "next_step": if fanout.exclude_pads_unknown.is_empty() {
            next_step
        } else {
            format!("exclude_pads named no pad of the plan: {} (check the name; REF.PAD or REF.PAD@x,y). {next_step}", fanout.exclude_pads_unknown.join(", "))
        },
        "exclude_pads_unknown": fanout.exclude_pads_unknown,
        "drc_gate": gate,
        "dry_run": echo.dry_run,
        "board_source": echo.board_source,
        "mode": fanout.mode,
        "intent": echo.intent_file.map(|p| p.display().to_string()),
        "nets": fanout.nets,
        "plane_source": fanout.plane_source,
        "planned": fanout.fanouts.len(),
        "vias_planned": vias,
        "vias_shared": shared,
        "created_items": created,
        "locked": echo.lock && applied,
        "through_hole_pads_skipped": fanout.through_hole_pads,
        "decisions": decisions,
        "settings": if echo.legacy { serde_json::Value::Null } else { json!({
            "share_with_ic": if settings.share_with_ic { "auto" } else { "never" },
            "via_in_pad": if settings.via_in_pad { "filled_capped" } else { "never" },
            "via_hole_gap_mm": settings.hole_gap_mm,
            // Pass 34 (N9): the via-to-pad-hole minimum the plan keeps.
            "pad_hole_to_hole_mm": settings.pad_hole_gap.as_ref().map(|(v, from)| json!({"min_mm": v, "from": from})),
            "share_max_gap_mm": settings.share_max_gap_mm.map_or(json!("butted (no connecting trace beyond the own-via gap)"), |g| json!(g)),
            "avoid_courtyards": settings.avoid_courtyards,
        }) },
        // Review G-L1: what was done with large pads, and the choice.
        "large_pads": json!({
            "vias_in_large_pads": if settings.vias_in_large_pads { "grid" } else { "never" },
            "large_pad_mm": settings.large_pad_mm,
            "default": "grid",
            "via_grid_pads": fanout.pads.iter().filter(|d| d.action == "via_grid").map(|d| json!({"pad": d.pad, "reason": d.reason})).collect::<Vec<_>>(),
            "note": "grid: open vias inside each pad whose short side is at least large_pad_mm (exposed or thermal pads; solder paste can wick into open vias: check the paste aperture). never: such pads get one stub via like any other pad. Konnect's default, not a fab rule: the choice is the caller's",
        }),
        "pads": action_pads,
        "self_check": check,
    });
    if echo.verbose {
        // Pass 32 (#12): `full` lists every pad in `pads`: the rows that
        // need action first (`needs_action: true`), then every other pad's
        // decision with its self-check row.
        let mut rows: Vec<serde_json::Value> = action_pads
            .iter()
            .cloned()
            .map(|mut r| {
                r["needs_action"] = json!(true);
                r
            })
            .collect();
        let listed = |d: &crate::tools::fanout::PadDecision| {
            action_pads.iter().any(|r| match (r["pad_uuid"].as_str(), d.pad_uuid.as_deref()) {
                (Some(a), Some(b)) => a == b,
                _ => r["pad"] == json!(d.pad) && r["at"] == json!(d.at),
            })
        };
        for d in fanout.pads.iter().filter(|d| !listed(d)) {
            let row = check_rows.iter().find(|row| same_pad(d, row));
            rows.push(json!({
                "pad": d.pad, "pad_uuid": d.pad_uuid, "at": d.at, "net": d.net,
                "status": row.map(|r| r["status"].clone()), "connection": row.map(|r| r["connection"].clone()), "detail": row.map(|r| r["detail"].clone()),
                "decision": d.action, "decision_reason": d.reason, "via": d.via, "elbow": d.elbow, "site_advice": d.site_advice,
                "needs_action": false,
            }));
        }
        out["pads"] = json!(rows);
        out["all_pads"] = json!(fanout.pads);
        out["fanouts"] = json!(fanout.fanouts);
        out["skipped"] = json!(fanout.skipped);
    } else if let Some(m) = out["self_check"].as_object_mut() {
        m.remove("pads");
        // The skips that are not a pass (no_site, not_planned, exception,
        // excluded) stay, so a script reading `skipped` for what is left is
        // not silently satisfied (review M-C).
        // A pad that passes after the fan-out (J1.B12 through its stacked
        // twin's via) is not left; a pad the DRC gate refused is (re-review).
        let passes = |d: &crate::tools::fanout::PadDecision| check_rows.iter().any(|row| same_pad(d, row) && row["status"] == "pass");
        let open: BTreeSet<String> = fanout
            .pads
            .iter()
            .filter(|d| matches!(d.action, "no_site" | "not_planned" | "exception" | "excluded") && !passes(d))
            .map(|d| d.pad.clone())
            .collect();
        let mut skipped: Vec<serde_json::Value> =
            fanout.skipped.iter().filter(|k| open.contains(&format!("{}.{}", k.reference, k.pad))).map(|k| json!(k)).collect();
        for r in &rejected {
            let (reference, pad) = r.pad.split_once('.').unwrap_or((r.pad.as_str(), ""));
            let net = fanout.fanouts.iter().find(|f| f.reference == reference && f.pad == pad).map(|f| f.net.clone()).unwrap_or_default();
            skipped.push(json!({"reference": reference, "pad": pad, "net": net, "reason": refused_reason(r)}));
        }
        out["skipped"] = json!(skipped);
        out["verbosity_note"] = json!("summary: pads lists only the pads that need action and skipped only the skips that are not a pass; verbosity 'full' lists every pad in pads (needs_action true first) and adds all_pads, fanouts, every skip and self_check.pads");
    }
    out
}

pub(crate) type FanoutOutcome = (
    crate::tools::fanout::FanoutPlan,
    Vec<crate::tools::design_intent::PlaneVerdict>,
    usize,
    Option<GateEvidence>,
    Option<String>,
);

/// A plan with the judge's verdicts on the board it was made from.
type JudgedPlan = (crate::tools::fanout::FanoutPlan, Vec<crate::tools::design_intent::PlaneVerdict>);

/// A dry run on the saved board file (KiCad not serving it).
fn plan_saved(
    board: &Path,
    planner: &dyn Fn(&konnect_sexp::SexpNode) -> anyhow::Result<JudgedPlan>,
) -> Result<FanoutOutcome, konnect_ipc::IpcFailure> {
    let run = || -> anyhow::Result<FanoutOutcome> {
        let text = konnect_sexp::writer::read_consistent(board).with_context(|| format!("read {}", board.display()))?;
        let tree = konnect_sexp::parse_sexp(&text).context("parse saved board")?;
        let (fanout, before) = planner(&tree)?;
        let after = if fanout.fanouts.is_empty() { text } else { crate::tools::fanout::board_with_plan(&text, &fanout) };
        Ok((fanout, before, 0, None, Some(after)))
    };
    run().map_err(|e| konnect_ipc::IpcFailure::Rejected(format!("{e:#}")))
}

/// A zone as the board file records it.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ZoneRecord {
    pub(crate) uuid: String,
    pub(crate) net: Option<String>,
    layers: Vec<String>,
    name: Option<String>,
    keepout: bool,
}

/// Also read by `update_pcb_from_schematic` to confirm each zone's net (Pass 30).
pub(crate) fn zone_records(tree: &konnect_sexp::SexpNode) -> Vec<ZoneRecord> {
    tree.find_all("zone")
        .into_iter()
        .filter_map(|zone| {
            let uuid = zone.find_str("uuid")?.to_string();
            let mut layers = Vec::new();
            for tag in ["layers", "layer"] {
                if let Some(node) = zone.find(tag) {
                    layers.extend(node.children().unwrap_or_default().iter().skip(1).filter_map(konnect_sexp::SexpNode::as_str).map(str::to_string));
                }
            }
            Some(ZoneRecord {
                uuid,
                net: zone.find("net").and_then(konnect_sexp::net::net_name).filter(|n| !n.is_empty()).map(str::to_string),
                layers,
                name: zone.find_str("name").map(str::to_string),
                keepout: zone.find("keepout").is_some(),
            })
        })
        .collect()
}

fn zone_matches(zone: &ZoneRecord, nets: &[String], layers: &[String], names: &[String]) -> bool {
    (nets.is_empty() || zone.net.as_ref().is_some_and(|n| nets.contains(n)))
        && (layers.is_empty() || zone.layers.iter().any(|l| layers.contains(l)))
        && (names.is_empty() || zone.name.as_ref().is_some_and(|n| names.contains(n)))
}

async fn handle_delete_zones(args: &serde_json::Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let list = |key: &str| -> Vec<String> {
        args[key].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
    };
    // Review C-L0: an empty list is a filter that came out empty (a
    // caller's computed list), not "no filter": refused, never every zone.
    if let Some(key) = ["nets", "layers", "names"].into_iter().find(|k| args[*k].as_array().is_some_and(|a| a.is_empty())) {
        return Ok(CallToolResult::error(format!("delete_zones: {key} is an empty list, which selects no zone; omit {key} to leave it unfiltered")));
    }
    let (nets, layers, names) = (list("nets"), list("layers"), list("names"));
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let snapshot = client.save_document_to_string_in(document.clone())?;
        let tree = konnect_sexp::parse_sexp(&snapshot).context("parse live board snapshot")?;
        let selected: Vec<ZoneRecord> = zone_records(&tree).into_iter().filter(|z| zone_matches(z, &nets, &layers, &names)).collect();
        if dry_run || selected.is_empty() {
            return Ok((selected, false));
        }
        // The UUIDs must still be zones KiCad holds.
        let live: BTreeSet<String> = client
            .get_items_in(document.clone(), konnect_ipc::gen::kiapi::common::types::KiCadObjectType::KotPcbZone)?
            .iter()
            .filter_map(|item| konnect_ipc::gen::kiapi::board::types::Zone::decode(item.value.as_slice()).ok())
            .filter_map(|zone| zone.id.map(|id| id.value))
            .collect();
        if let Some(stale) = selected.iter().find(|z| !live.contains(&z.uuid)) {
            anyhow::bail!("zone {} is in the saved text but not among KiCad's zones; retry", stale.uuid);
        }
        let ids: Vec<String> = selected.iter().map(|z| z.uuid.clone()).collect();
        client.run_commit("Delete zones", |client| client.delete_items_in(document.clone(), ids))?;
        Ok((selected, true))
    })
    .await?;
    match result {
        Ok((zones, deleted)) => Ok(CallToolResult::json(&json!({
            "dry_run": dry_run,
            "deleted": deleted,
            "count": zones.len(),
            "zones": zones,
            "undo": if deleted { "one KiCad undo step ('Delete zones')" } else { "nothing changed" },
        }))),
        // Review 2b2 L-1: the typed commit outcome.
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("delete_zones", "refused", &failure)),
    }
}

async fn handle_add_keepout_area(args: &serde_json::Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let name = args["name"].as_str().unwrap_or("").to_string();
    if name.is_empty() {
        return Ok(CallToolResult::error("add_keepout_area needs a 'name' (delete_zones finds it by name)"));
    }
    let points: Vec<(f64, f64)> = args["points"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| Some((p["x"].as_f64()?, p["y"].as_f64()?))).collect())
        .unwrap_or_default();
    if points.len() < 3 {
        return Ok(CallToolResult::error("a keep-out needs at least 3 points"));
    }
    let flag = |key: &str, default: bool| args[key].as_bool().unwrap_or(default);
    let rules = konnect_ipc::builders::KeepoutRules {
        tracks: flag("tracks", true),
        vias: flag("vias", true),
        copper_pour: flag("copper_pour", true),
        pads: flag("pads", false),
        footprints: flag("footprints", false),
    };
    let requested: Option<Vec<String>> =
        args["layers"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
    let (name_ipc, points_ipc) = (name.clone(), points.clone());
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let snapshot = client.save_document_to_string_in(document.clone())?;
        let tree = konnect_sexp::parse_sexp(&snapshot).context("parse live board snapshot")?;
        let copper: Vec<String> =
            konnect_sexp::layers::copper(&konnect_sexp::layers::layers(&tree)).into_iter().map(|l| l.name.clone()).collect();
        let layers = match &requested {
            Some(list) => {
                if let Some(bad) = list.iter().find(|l| !copper.contains(l)) {
                    anyhow::bail!("'{bad}' is not a copper layer of this board ({})", copper.join(", "));
                }
                list.clone()
            }
            None => copper,
        };
        let refs: Vec<&str> = layers.iter().map(String::as_str).collect();
        let zone = konnect_ipc::builders::build_keepout(&points_ipc, &refs, &name_ipc, rules);
        let any = konnect_ipc::builders::pack_any(&zone, "kiapi.board.types.Zone");
        client.run_commit("Add keep-out area", |client| client.create_items_in(document.clone(), vec![any]))?;
        // Review F-COMMIT1: the keep-out is on the board; a failed refill
        // is a step after the commit, not a refusal.
        konnect_ipc::after_commit!("refill", client.refill_zones());
        Ok(Ok(layers))
    })
    .await?;
    match result {
        Ok(Err(after)) => Ok(crate::tools::commit_outcome::after_commit_reply(
            "add_keepout_area",
            "one KiCad undo step ('Add keep-out area')",
            &after,
            json!({"name": name, "next_step_if_refill_failed": "call refill_zones once KiCad answers; the keep-out is already on the board"}),
        )),
        Ok(Ok(layers)) => Ok(CallToolResult::json(&json!({
            "name": name,
            "layers": layers,
            "point_count": points.len(),
            "forbids": { "tracks": rules.tracks, "vias": rules.vias, "copper_pour": rules.copper_pour, "pads": rules.pads, "footprints": rules.footprints },
            "undo": "one KiCad undo step ('Add keep-out area')",
        }))),
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("add_keepout_area", "refused", &failure)),
    }
}

/// A via as `delete_vias` reports it.
#[derive(Debug, Clone, serde::Serialize)]
struct ViaRecord {
    uuid: String,
    x: f64,
    y: f64,
    net: String,
}

/// Vias matching any UUID or any position (within `tol`, and the position's
/// net when given). Pure, so it can be tested without KiCad.
fn select_vias(vias: &[ViaRecord], uuids: &[String], at: &[(f64, f64, Option<String>)], tol: f64) -> Vec<ViaRecord> {
    vias.iter()
        .filter(|v| {
            uuids.contains(&v.uuid)
                || at.iter().any(|(x, y, net)| {
                    (v.x - x).hypot(v.y - y) <= tol && net.as_ref().map_or(true, |n| n == &v.net)
                })
        })
        .cloned()
        .collect()
}

pub(crate) async fn handle_delete_vias(args: &serde_json::Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    use konnect_ipc::gen::kiapi::board::types::Via;
    use konnect_ipc::gen::kiapi::common::types::KiCadObjectType;
    let board = get_path(args, "board")?;
    let uuids: Vec<String> = args["uuids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let at: Vec<(f64, f64, Option<String>)> = args["at"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| Some((p["x"].as_f64()?, p["y"].as_f64()?, p["net"].as_str().map(str::to_string)))).collect())
        .unwrap_or_default();
    if uuids.is_empty() && at.is_empty() {
        return Ok(CallToolResult::error("delete_vias needs 'uuids' or 'at'"));
    }
    let tol = args["tolerance_mm"].as_f64().unwrap_or(0.05);
    // Review F-L3: a tolerance is a non-negative finite distance. Every via
    // within it of a position is selected (the dry run, the default, lists
    // them first).
    if !(tol.is_finite() && tol >= 0.0) {
        return Ok(CallToolResult::error(format!("delete_vias: tolerance_mm {tol} is not a distance (>= 0 mm)")));
    }
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let read = |client: &konnect_ipc::KiCadIpcClient| -> anyhow::Result<Vec<ViaRecord>> {
            Ok(client
                .get_items_in(document.clone(), KiCadObjectType::KotPcbVia)?
                .iter()
                .filter_map(|item| Via::decode(item.value.as_slice()).ok())
                .filter_map(|via| {
                    let p = via.position?;
                    Some(ViaRecord {
                        uuid: via.id?.value,
                        x: konnect_ipc::builders::nm_to_mm(p.x_nm),
                        y: konnect_ipc::builders::nm_to_mm(p.y_nm),
                        net: via.net.map(|n| n.name).unwrap_or_default(),
                    })
                })
                .collect())
        };
        let selected = select_vias(&read(client)?, &uuids, &at, tol);
        if dry_run || selected.is_empty() {
            return Ok(Ok((selected, false)));
        }
        let ids: Vec<String> = selected.iter().map(|v| v.uuid.clone()).collect();
        client.run_commit("Delete vias", |client| client.delete_items_in(document.clone(), ids.clone()))?;
        let left: Vec<String> = konnect_ipc::after_commit!("read_back", read(client)).into_iter().map(|v| v.uuid).filter(|u| ids.contains(u)).collect();
        if !left.is_empty() {
            return Ok(Err(konnect_ipc::AfterCommitFailure::new("read_back", format!("{} via(s) still present after the delete: {}", left.len(), left.join(", ")))));
        }
        Ok(Ok((selected, true)))
    })
    .await?;
    match result {
        Ok(Err(after)) => Ok(crate::tools::commit_outcome::after_commit_reply("delete_vias", "one KiCad undo step ('Delete vias')", &after, json!({"dry_run": false}))),
        Ok(Ok((vias, deleted))) => Ok(CallToolResult::json(&json!({
            "dry_run": dry_run,
            "deleted": deleted,
            "count": vias.len(),
            "vias": vias,
            "undo": if deleted { "one KiCad undo step ('Delete vias')" } else { "nothing changed" },
        }))),
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("delete_vias", "refused", &failure)),
    }
}

/// A track, arc or via as `rip_up_nets` sees it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct CopperRecord {
    pub uuid: String,
    /// `track`, `arc` or `via`.
    pub kind: &'static str,
    pub net: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    pub locked: bool,
    /// The points that place the item: a track's ends, an arc's start, mid and
    /// end, a via's centre (mm).
    #[serde(skip)]
    pub points: Vec<(f64, f64)>,
    pub length_mm: f64,
    /// Track width, or a via's diameter (mm), from the board file.
    #[serde(skip)]
    pub width_mm: f64,
}

/// A rectangle in board mm, corners in any order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Region {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Region {
    fn contains(&self, (x, y): (f64, f64)) -> bool {
        let (xa, xb) = (self.x0.min(self.x1), self.x0.max(self.x1));
        let (ya, yb) = (self.y0.min(self.y1), self.y0.max(self.y1));
        (xa..=xb).contains(&x) && (ya..=yb).contains(&y)
    }

    /// Whether the segment `a`–`b` has any point in the rectangle
    /// (Liang–Barsky clipping), so a track crossing it with both ends
    /// outside counts.
    fn meets_segment(&self, a: (f64, f64), b: (f64, f64)) -> bool {
        let (xa, xb) = (self.x0.min(self.x1), self.x0.max(self.x1));
        let (ya, yb) = (self.y0.min(self.y1), self.y0.max(self.y1));
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let (mut t0, mut t1) = (0.0f64, 1.0f64);
        for (p, q) in [(-dx, a.0 - xa), (dx, xb - a.0), (-dy, a.1 - ya), (dy, yb - a.1)] {
            if p == 0.0 {
                if q < 0.0 {
                    return false;
                }
            } else {
                let t = q / p;
                if p < 0.0 {
                    t0 = t0.max(t);
                } else {
                    t1 = t1.min(t);
                }
                if t0 > t1 {
                    return false;
                }
            }
        }
        true
    }

    /// A via by its centre; a track or arc (by its chords) when any part of
    /// it lies in the rectangle.
    fn touches(&self, item: &CopperRecord) -> bool {
        match item.points.as_slice() {
            [p] => self.contains(*p),
            points => points.windows(2).any(|w| self.meets_segment(w[0], w[1])),
        }
    }
}

/// The items of `nets` to rip up: touching `region` when given (a via by its
/// centre, a track or arc by any part of it; the item goes whole), locked ones
/// only with `include_locked`. Returns the selection and the locked items it
/// left. Pure, so it is tested without KiCad.
pub(crate) fn select_rip_up(
    items: &[CopperRecord],
    nets: &BTreeSet<String>,
    region: Option<Region>,
    include_locked: bool,
) -> (Vec<CopperRecord>, Vec<CopperRecord>) {
    let in_scope = |item: &&CopperRecord| {
        nets.contains(&item.net) && region.is_none_or(|r| r.touches(item))
    };
    let (locked, unlocked): (Vec<CopperRecord>, Vec<CopperRecord>) =
        items.iter().filter(in_scope).cloned().partition(|item| item.locked);
    if include_locked {
        let mut all = unlocked;
        all.extend(locked);
        (all, Vec::new())
    } else {
        (unlocked, locked)
    }
}

/// Every track, arc and via of the live board as a [`CopperRecord`].
fn copper_records(items: &[prost_types::Any]) -> anyhow::Result<Vec<CopperRecord>> {
    use konnect_ipc::gen::kiapi::board::types::{Arc, BoardLayer, Track, Via};
    use konnect_ipc::gen::kiapi::common::types::LockedState;
    let mm = |v: &Option<konnect_ipc::gen::kiapi::common::types::Vector2>| {
        v.as_ref().map(|v| (konnect_ipc::builders::nm_to_mm(v.x_nm), konnect_ipc::builders::nm_to_mm(v.y_nm)))
    };
    let layer = |id: i32| {
        BoardLayer::try_from(id).ok().and_then(konnect_ipc::builders::layer_name).map(str::to_string)
    };
    let locked = |state: i32| state == LockedState::LsLocked as i32;
    let mut out = Vec::new();
    for item in items {
        if konnect_ipc::builders::any_is(item, "kiapi.board.types.Track") {
            let t = Track::decode(item.value.as_slice())?;
            let (Some(a), Some(b)) = (mm(&t.start), mm(&t.end)) else { continue };
            out.push(CopperRecord {
                uuid: t.id.map(|id| id.value).unwrap_or_default(),
                kind: "track",
                net: t.net.map(|n| n.name).unwrap_or_default(),
                layer: layer(t.layer),
                locked: locked(t.locked),
                points: vec![a, b],
                length_mm: (b.0 - a.0).hypot(b.1 - a.1),
                width_mm: t.width.map_or(0.0, |w| konnect_ipc::builders::nm_to_mm(w.value_nm)),
            });
        } else if konnect_ipc::builders::any_is(item, "kiapi.board.types.Arc") {
            let t = Arc::decode(item.value.as_slice())?;
            let (Some(a), Some(m), Some(b)) = (mm(&t.start), mm(&t.mid), mm(&t.end)) else { continue };
            out.push(CopperRecord {
                uuid: t.id.map(|id| id.value).unwrap_or_default(),
                kind: "arc",
                net: t.net.map(|n| n.name).unwrap_or_default(),
                layer: layer(t.layer),
                locked: locked(t.locked),
                points: vec![a, m, b],
                length_mm: (m.0 - a.0).hypot(m.1 - a.1) + (b.0 - m.0).hypot(b.1 - m.1),
                width_mm: t.width.map_or(0.0, |w| konnect_ipc::builders::nm_to_mm(w.value_nm)),
            });
        } else if konnect_ipc::builders::any_is(item, "kiapi.board.types.Via") {
            let v = Via::decode(item.value.as_slice())?;
            let Some(p) = mm(&v.position) else { continue };
            out.push(CopperRecord {
                uuid: v.id.map(|id| id.value).unwrap_or_default(),
                kind: "via",
                net: v.net.map(|n| n.name).unwrap_or_default(),
                layer: None,
                locked: locked(v.locked),
                points: vec![p],
                length_mm: 0.0,
                // The pad stack's diameter is filled in from the board file.
                width_mm: 0.0,
            });
        }
    }
    Ok(out)
}

/// Per-net totals of a rip-up selection.
fn rip_up_summary(items: &[CopperRecord]) -> serde_json::Value {
    let mut by_net: BTreeMap<&str, (usize, usize, usize, f64)> = BTreeMap::new();
    for item in items {
        let entry = by_net.entry(item.net.as_str()).or_default();
        match item.kind {
            "track" => entry.0 += 1,
            "arc" => entry.1 += 1,
            _ => entry.2 += 1,
        }
        entry.3 += item.length_mm;
    }
    serde_json::Value::Array(
        by_net
            .into_iter()
            .map(|(net, (tracks, arcs, vias, length))| {
                json!({ "net": net, "tracks": tracks, "arcs": arcs, "vias": vias, "length_mm": (length * 1000.0).round() / 1000.0 })
            })
            .collect(),
    )
}

/// A pad as the footprint walk sees it.
#[derive(Debug, Clone)]
pub(crate) struct WalkPad {
    pub reference: String,
    pub net: Option<String>,
    pub outline: Vec<(f64, f64)>,
    /// The copper layer of a surface-mount pad; `None` for a plated hole,
    /// which is on every layer.
    pub layer: Option<String>,
}

/// One net's filled zone copper on one layer.
#[derive(Debug, Clone)]
pub(crate) struct ZoneFill {
    pub net: String,
    pub layer: String,
    pub polygon: Vec<(f64, f64)>,
}

/// What the walk from one footprint found on one net.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct WalkReport {
    pub footprint: String,
    pub net: String,
    /// A plane net (`plane_status`, or the intent role `plane`): only the
    /// footprint's own fan-out goes (the walk stops at its vias). Every
    /// net's walk also stops where its copper enters the net's fill.
    pub plane_net: bool,
    /// A power or ground net (a plane net, intent role `power`, a ground-like
    /// name, or more than 3 pads): the walk also stops at the first branch,
    /// so a shared trunk and the other parts' taps stay.
    pub supply_net: bool,
    pub items: usize,
    /// Where the walk stopped, and how often: `other_pad`, `plane_via`,
    /// `zone`, `branch` (a tee or a node where 3 or more tracks meet, on a
    /// supply net).
    pub stopped_at: BTreeMap<&'static str, usize>,
}

fn point_segment_mm(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0) };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

/// A ground-like net name: `GND`, `AGND`, `GND_ISO`, `VSS…`, `0V` (after the
/// sheet path).
/// A power or ground trunk by name (`check_routability`'s supply rule):
/// never proposed for a rip-up by the fan-out (Pass 28, F5), last resort in
/// the pre-check.
pub(crate) fn supply_like(net: &str) -> bool {
    let name = net.rsplit('/').next().unwrap_or(net).to_ascii_uppercase();
    ground_like(net) || name.starts_with('+') || ["VBUS", "VCC", "VDD", "VIN", "VBAT"].iter().any(|p| name.starts_with(p))
}

pub(crate) fn ground_like(net: &str) -> bool {
    let name = net.rsplit('/').next().unwrap_or(net).to_ascii_uppercase();
    name.contains("GND") || name.starts_with("VSS") || name == "0V"
}

/// Whether copper of half-width `reach` at `p` on `layer` (`None`: every
/// layer, a via) touches `item`.
fn reaches_item(p: (f64, f64), reach: f64, layer: Option<&str>, item: &CopperRecord) -> bool {
    let tolerance = 1e-3;
    if item.kind == "via" {
        return (p.0 - item.points[0].0).hypot(p.1 - item.points[0].1) <= reach + item.width_mm / 2.0 + tolerance;
    }
    if layer.is_some_and(|l| item.layer.as_deref() != Some(l)) {
        return false;
    }
    item.points.windows(2).any(|w| point_segment_mm(p, w[0], w[1]) <= reach + item.width_mm / 2.0 + tolerance)
}

fn reaches_pad(p: (f64, f64), reach: f64, layer: Option<&str>, pad: &WalkPad) -> bool {
    let shared = match (layer, pad.layer.as_deref()) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    };
    shared && crate::tools::fanout::polygon_distance(&[p, p, p], &pad.outline) <= reach + 1e-3
}

/// The points where an item meets other copper: a track's or arc's ends, a
/// via's centre.
fn node_points(item: &CopperRecord) -> Vec<(f64, f64)> {
    match item.points.as_slice() {
        [p] => vec![*p],
        points => vec![points[0], points[points.len() - 1]],
    }
}

/// The copper connected to `reference`'s pads, net by net: a walk outward
/// from its pads that stops at another footprint's pad and where the copper
/// enters the net's filled zone, and on a plane net (`plane_nets`: the
/// shared `plane_status` rule, or the intent role `plane`) also at a via. So a moved part takes its own
/// stubs, fan-out and the tracks up to the next pad with it, never a plane
/// net's other copper. Pure, for tests.
pub(crate) fn walk_from_footprint(
    reference: &str,
    items: &[CopperRecord],
    pads: &[WalkPad],
    fills: &[ZoneFill],
    plane_nets: &BTreeSet<String>,
    power_nets: &BTreeSet<String>,
) -> (BTreeSet<String>, Vec<WalkReport>) {
    let own: Vec<&WalkPad> = pads.iter().filter(|pad| pad.reference == reference).collect();
    let nets: BTreeSet<&str> = own.iter().filter_map(|pad| pad.net.as_deref()).collect();
    let mut selected = BTreeSet::new();
    let mut reports = Vec::new();
    for net in nets {
        let plane = plane_nets.contains(net);
        let supply = plane
            || power_nets.contains(net)
            || ground_like(net)
            || pads.iter().filter(|pad| pad.net.as_deref() == Some(net)).count() > 3;
        let on_net: Vec<&CopperRecord> = items.iter().filter(|item| item.net == net).collect();
        let others: Vec<&WalkPad> = pads.iter().filter(|pad| pad.reference != reference && pad.net.as_deref() == Some(net)).collect();
        let own_pads: Vec<&&WalkPad> = own.iter().filter(|pad| pad.net.as_deref() == Some(net)).collect();
        let layer_of = |item: &CopperRecord| if item.kind == "via" { None } else { item.layer.clone() };
        let mut visited = vec![false; on_net.len()];
        let mut queue = std::collections::VecDeque::new();
        for (i, item) in on_net.iter().enumerate() {
            let layer = layer_of(item);
            if node_points(item).iter().any(|p| own_pads.iter().any(|pad| reaches_pad(*p, item.width_mm / 2.0, layer.as_deref(), pad))) {
                visited[i] = true;
                queue.push_back(i);
            }
        }
        let mut stops: BTreeMap<&'static str, usize> = BTreeMap::new();
        while let Some(i) = queue.pop_front() {
            let item = on_net[i];
            let layer = layer_of(item);
            if plane && item.kind == "via" {
                *stops.entry("plane_via").or_default() += 1;
                continue;
            }
            // Where the walk may not go on from: another part's pad, and on
            // a plane net the pour.
            let stop_at = |p: (f64, f64), reach: f64, layer: Option<&str>| -> Option<&'static str> {
                if others.iter().any(|pad| reaches_pad(p, reach, layer, pad)) {
                    Some("other_pad")
                } else if fills.iter().any(|fill| {
                        fill.net == net
                            && layer.is_none_or(|l| l == fill.layer)
                            && crate::tools::fanout::point_in_polygon(p, &fill.polygon)
                    })
                {
                    Some("zone")
                } else {
                    None
                }
            };
            let reach = item.width_mm / 2.0;
            for p in node_points(item) {
                if let Some(stop) = stop_at(p, reach, layer.as_deref()) {
                    *stops.entry(stop).or_default() += 1;
                    continue;
                }
                if supply {
                    // A branch point: three or more tracks meet here, or this
                    // item lands on another one's body (a tap onto a trunk).
                    let touching: Vec<&CopperRecord> = on_net
                        .iter()
                        .enumerate()
                        .filter(|(j, next)| *j != i && reaches_item(p, reach, layer.as_deref(), next))
                        .map(|(_, next)| *next)
                        .collect();
                    let onto_body = touching.iter().any(|next| {
                        next.kind != "via"
                            && !node_points(next).iter().any(|q| (p.0 - q.0).hypot(p.1 - q.1) <= reach + next.width_mm / 2.0)
                    });
                    // Vias are joints, not branches: count the tracks and
                    // arcs that meet here, this one included.
                    let tracks_here = touching.iter().filter(|next| next.kind != "via").count()
                        + usize::from(item.kind != "via");
                    if tracks_here >= 3 || onto_body {
                        *stops.entry("branch").or_default() += 1;
                        continue;
                    }
                }
                for (j, next) in on_net.iter().enumerate() {
                    if !visited[j] && reaches_item(p, reach, layer.as_deref(), next) {
                        visited[j] = true;
                        queue.push_back(j);
                    }
                }
            }
            // A track that ends on this one's body (a tee), away from a stop.
            for (j, next) in on_net.iter().enumerate() {
                if visited[j] {
                    continue;
                }
                let next_layer = layer_of(next);
                let tee = node_points(next).into_iter().any(|q| {
                    reaches_item(q, next.width_mm / 2.0, next_layer.as_deref(), item)
                        && stop_at(q, next.width_mm / 2.0, next_layer.as_deref()).is_none()
                        && !node_points(item).iter().any(|p| (p.0 - q.0).hypot(p.1 - q.1) <= reach + next.width_mm / 2.0)
                });
                if tee && supply {
                    // A tap onto this item's body: on a supply net this item
                    // is a trunk; the tap belongs to another part.
                    *stops.entry("branch").or_default() += 1;
                } else if tee {
                    visited[j] = true;
                    queue.push_back(j);
                }
            }
        }
        let found: Vec<&CopperRecord> = on_net.iter().zip(&visited).filter(|(_, v)| **v).map(|(item, _)| *item).collect();
        selected.extend(found.iter().map(|item| item.uuid.clone()));
        reports.push(WalkReport {
            footprint: reference.to_string(),
            net: net.to_string(),
            plane_net: plane,
            supply_net: supply,
            items: found.len(),
            stopped_at: stops,
        });
    }
    (selected, reports)
}

/// Pads, zone fills and plane nets for the footprint walk, from the board
/// text (and the design intent's `plane` roles beside it).
/// Pads, fills, plane nets (`plane_status`, or intent role `plane`) and
/// power nets (intent role `power`).
type WalkContext = (Vec<WalkPad>, Vec<ZoneFill>, BTreeSet<String>, BTreeSet<String>);

fn walk_context(tree: &konnect_sexp::SexpNode, intent: &crate::tools::design_intent::DesignIntent) -> WalkContext {
    let pads = crate::tools::fanout::copper_pads(tree)
        .into_iter()
        .map(|pad| WalkPad {
            reference: pad.reference,
            net: pad.net,
            outline: pad.outline,
            layer: pad.smd.then(|| pad.layer.to_string()),
        })
        .collect();
    // Every net's fill stops the walk where its copper enters it; plane nets
    // (the rule every Tier 2 tool shares, `plane_status`, Pass 26 review H1)
    // also stop it at a via.
    let mut fills = Vec::new();
    for zone in tree.find_all("zone") {
        let Some(net) = zone.find("net").and_then(konnect_sexp::net::net_name).filter(|n| !n.is_empty()) else { continue };
        for fill in zone.find_all("filled_polygon") {
            let points: Vec<(f64, f64)> = fill
                .find("pts")
                .map(|pts| pts.find_all("xy").iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect())
                .unwrap_or_default();
            if let (Some(layer), true) = (fill.find_str("layer"), points.len() >= 3) {
                fills.push(ZoneFill { net: net.to_string(), layer: layer.to_string(), polygon: points });
            }
        }
    }
    let mut plane_nets: BTreeSet<String> = crate::tools::plane_status::PlaneNets::read(tree, intent).nets.into_keys().collect();
    // A `plane` net whose pour is not drawn yet still keeps its fan-out.
    plane_nets.extend(intent.nets.iter().filter(|(_, n)| n.role == "plane").map(|(net, _)| net.clone()));
    let power_nets = intent.nets.iter().filter(|(_, n)| n.role == "power").map(|(net, _)| net.clone()).collect();
    (pads, fills, plane_nets, power_nets)
}

/// Item widths (tracks, arcs) and via diameters by KIID, from the board text.
/// The board's tracks, arcs and vias as `rip_up_nets` sees them, read from
/// the board text (Pass 34: the footprint walk on a planned board).
pub(crate) fn records_from_tree(tree: &konnect_sexp::SexpNode) -> Vec<CopperRecord> {
    let mut out = Vec::new();
    let locked = |n: &konnect_sexp::SexpNode| n.find("locked").is_some_and(|l| l.get(1).and_then(konnect_sexp::SexpNode::as_str) != Some("no"));
    for kind in ["segment", "arc"] {
        for node in tree.find_all(kind) {
            let pt = |tag: &str| node.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
            let points: Vec<(f64, f64)> = if kind == "arc" { [pt("start"), pt("mid"), pt("end")].into_iter().flatten().collect() } else { [pt("start"), pt("end")].into_iter().flatten().collect() };
            let length_mm = points.windows(2).map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1)).sum();
            out.push(CopperRecord {
                uuid: node.find_str("uuid").unwrap_or("").to_string(),
                kind: if kind == "arc" { "arc" } else { "track" },
                net: node.find("net").and_then(konnect_sexp::net::net_name).unwrap_or("").to_string(),
                layer: node.find_str("layer").map(str::to_string),
                locked: locked(node),
                points,
                length_mm,
                width_mm: node.find("width").and_then(|w| w.get_f64(1)).unwrap_or(0.2),
            });
        }
    }
    for node in tree.find_all("via") {
        let Some(at) = node.find("at").and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?))) else { continue };
        out.push(CopperRecord {
            uuid: node.find_str("uuid").unwrap_or("").to_string(),
            kind: "via",
            net: node.find("net").and_then(konnect_sexp::net::net_name).unwrap_or("").to_string(),
            layer: None,
            locked: locked(node),
            points: vec![at],
            length_mm: 0.0,
            width_mm: node.find("size").and_then(|w| w.get_f64(1)).unwrap_or(0.6),
        });
    }
    out
}

/// Pass 34 (Pass 32 review L-d): complete a `move_part_to` advice's rip-up:
/// its `rip_up_nets` arguments get `board`, as every other `apply_args`
/// do, and its `then: delete_vias` stays only for the vias `rip_up_nets`'
/// own footprint walk would not take (on the module it took them all, and
/// the follow-up found nothing to delete).
pub(crate) fn complete_move_rip_args(advice: &mut serde_json::Value, tree: &konnect_sexp::SexpNode, board: &Path) {
    if advice["kind"] != "move_part_to" || !advice["rip_up_args"].is_object() {
        return;
    }
    let reference = advice["reference"].as_str().unwrap_or("").to_string();
    advice["rip_up_args"]["args"]["board"] = serde_json::json!(board);
    let Some(at) = advice["rip_up_args"]["then"]["args"]["at"].as_array().cloned() else { return };
    // Advice for check_routability, which reports an unusable intent in its
    // own `intent_note` (review F-INT1); the rip-up itself refuses.
    let intent = crate::tools::design_intent::intent_for_board(board).map(|(intent, _)| intent).unwrap_or_default();
    let (pads, fills, plane_nets, power_nets) = walk_context(tree, &intent);
    let records = records_from_tree(tree);
    let (found, _) = walk_from_footprint(&reference, &records, &pads, &fills, &plane_nets, &power_nets);
    let left: Vec<serde_json::Value> = at
        .into_iter()
        .filter(|v| {
            let (x, y) = (v["x"].as_f64().unwrap_or(f64::NAN), v["y"].as_f64().unwrap_or(f64::NAN));
            !records.iter().any(|r| r.kind == "via" && found.contains(&r.uuid) && !r.uuid.is_empty() && (r.points[0].0 - x).abs() < 1e-3 && (r.points[0].1 - y).abs() < 1e-3)
        })
        .collect();
    if left.is_empty() {
        advice["rip_up_args"]["then"] = serde_json::Value::Null;
        advice["rip_up_args"]["then_note"] = serde_json::json!("rip_up_nets' footprint walk takes the attached via(s) too: no delete_vias needed");
    } else {
        advice["rip_up_args"]["then"]["args"]["at"] = serde_json::json!(left);
        advice["rip_up_args"]["then"]["args"]["board"] = serde_json::json!(board);
    }
}

fn copper_widths(tree: &konnect_sexp::SexpNode) -> std::collections::HashMap<String, f64> {
    let mut out = std::collections::HashMap::new();
    for kind in ["segment", "arc"] {
        for node in tree.find_all(kind) {
            if let (Some(uuid), Some(width)) = (node.find_str("uuid"), node.find("width").and_then(|w| w.get_f64(1))) {
                out.insert(uuid.to_string(), width);
            }
        }
    }
    for via in konnect_sexp::board::vias(tree).items {
        if let Some(uuid) = via.uuid {
            out.insert(uuid, via.size);
        }
    }
    out
}

pub(crate) async fn handle_rip_up_nets(args: &serde_json::Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    use konnect_ipc::gen::kiapi::common::types::KiCadObjectType as ObjectType;
    let board = get_path(args, "board")?;
    // Items (one row per KIID) only on request (Pass 27, re-review N7).
    let verbose = match args["verbosity"].as_str().unwrap_or("summary") {
        "summary" => false,
        "full" => true,
        _ => return Ok(invalid_specctra_argument("verbosity", "must be 'summary' or 'full'")),
    };
    let names = |field: &str| -> Result<Vec<String>, CallToolResult> {
        let value = &args[field];
        if value.is_null() {
            return Ok(Vec::new());
        }
        let items = value.as_array().ok_or_else(|| invalid_specctra_argument(field, "must be an array of names"))?;
        items
            .iter()
            .map(|item| match item.as_str() {
                Some(name) if !name.trim().is_empty() => Ok(name.to_string()),
                _ => Err(invalid_specctra_argument(field, "every entry must be a non-empty name")),
            })
            .collect()
    };
    let nets = match names("nets") {
        Ok(nets) => nets,
        Err(refusal) => return Ok(refusal),
    };
    let footprints = match names("footprints") {
        Ok(footprints) => footprints,
        Err(refusal) => return Ok(refusal),
    };
    // Pass 31 (board run #12): a region alone takes every net's copper
    // touching it (locked copper kept unless include_locked).
    let region_only = nets.is_empty() && footprints.is_empty() && !args["region"].is_null();
    if nets.is_empty() && footprints.is_empty() && !region_only {
        return Ok(invalid_specctra_argument("nets", "name nets, footprints, a region, or a combination"));
    }
    let region = if args["region"].is_null() {
        None
    } else {
        let r = &args["region"];
        match (r["x0"].as_f64(), r["y0"].as_f64(), r["x1"].as_f64(), r["y1"].as_f64()) {
            (Some(x0), Some(y0), Some(x1), Some(y1)) => Some(Region { x0, y0, x1, y1 }),
            _ => return Ok(invalid_specctra_argument("region", "must be {x0, y0, x1, y1} in mm")),
        }
    };
    let include_locked = args["include_locked"].as_bool().unwrap_or(false);
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let types = [ObjectType::KotPcbTrace, ObjectType::KotPcbArc, ObjectType::KotPcbVia];
    let board_for_walk = board.clone();
    // Review F-INT1: the walk stops at plane and power nets the intent names;
    // an intent file that cannot be used refuses, as fanout_to_plane does.
    let walk_intent = match crate::tools::design_intent::intent_or_refusal(&board, "rip_up_nets") {
        Ok((intent, _)) => intent,
        Err(refusal) => return Ok(crate::tools::commit_outcome::with_outcome(invalid_specctra_argument("board", &refusal), konnect_ipc::CommitOutcome::NotCommitted)),
    };
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let source = client.save_document_to_string_in(document.clone())?;
        let tree = konnect_sexp::parse_sexp(&source).context("parse the live board")?;
        let (pads, fills, plane_nets, power_nets) = walk_context(&tree, &walk_intent);
        let widths = copper_widths(&tree);
        let board_nets: BTreeSet<&str> = pads.iter().filter_map(|pad| pad.net.as_deref()).collect();
        let mut records = copper_records(&client.get_items_of_types_in(document.clone(), &types)?)?;
        for record in &mut records {
            if let Some(width) = widths.get(&record.uuid) {
                record.width_mm = *width;
            }
        }
        let named_nets: BTreeSet<String> = if region_only {
            records.iter().filter(|r| !r.net.is_empty() && region.is_some_and(|region| region.touches(r))).map(|r| r.net.clone()).collect()
        } else {
            nets.iter().cloned().collect()
        };
        let unknown: Vec<&String> = nets
            .iter()
            .filter(|net| !board_nets.contains(net.as_str()) && !records.iter().any(|r| &&r.net == net))
            .collect();
        if !unknown.is_empty() {
            anyhow::bail!("net(s) {} are not on the board", unknown.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", "));
        }
        // Named nets go whole (inside the region); a footprint takes only the
        // copper connected to its pads.
        let (mut selected, mut kept_locked) = select_rip_up(&records, &named_nets, region, include_locked);
        let mut walks = Vec::new();
        for reference in &footprints {
            if !pads.iter().any(|pad| &pad.reference == reference) {
                anyhow::bail!("footprint '{reference}' has no copper pad on the board");
            }
            let (found, reports) = walk_from_footprint(reference, &records, &pads, &fills, &plane_nets, &power_nets);
            walks.extend(reports);
            let walked: Vec<CopperRecord> = records
                .iter()
                .filter(|r| found.contains(&r.uuid) && !named_nets.contains(&r.net))
                .filter(|r| region.is_none_or(|region| region.touches(r)))
                .cloned()
                .collect();
            for record in walked {
                let pool = if record.locked && !include_locked { &mut kept_locked } else { &mut selected };
                if !pool.iter().any(|r| r.uuid == record.uuid) {
                    pool.push(record);
                }
            }
        }
        let selected_nets: BTreeSet<String> = named_nets
            .iter()
            .cloned()
            .chain(walks.iter().map(|w| w.net.clone()))
            .collect();
        // Pass 37 fix F4: the nets of a route-lock replay in effect whose
        // accepted copper this rip-up takes.
        let replayed = crate::tools::route_log::since_replay(crate::tools::route_log::read(&board_for_walk), &crate::tools::route_log::sha256_hex(&source)).1;
        let accepted: BTreeSet<String> = selected.iter().map(|item| item.net.clone()).filter(|n| replayed.contains(n)).collect();
        if dry_run || selected.is_empty() {
            return Ok(Ok((selected_nets, selected, kept_locked, walks, false, None, None, accepted)));
        }
        let ids: Vec<String> = selected.iter().map(|item| item.uuid.clone()).collect();
        if ids.iter().any(String::is_empty) {
            anyhow::bail!("KiCad returned a track or via without a KIID; nothing was deleted");
        }
        // The state before the round, as a checkpoint restore_checkpoint can
        // put back into the open board (Pass 28, F2).
        let checkpoint = crate::tools::board_history::write_checkpoint(&board_for_walk, &source, "before-rip-up", "live").ok();
        client.run_commit("Rip up nets", |client| client.delete_items_in(document.clone(), ids.clone()))?;
        // Review F-COMMIT1 / C-M1: the rip-up is on the board from here; a
        // failed read-back is reported as such, and still logged.
        let ripped: BTreeSet<String> = selected.iter().map(|item| item.net.clone()).collect();
        let after_commit = |step: &str, error: String| Ok(Err((konnect_ipc::AfterCommitFailure::new(step, error), ripped.clone(), checkpoint.clone())));
        let left: Vec<String> = match client.get_items_of_types_in(document.clone(), &types).and_then(|items| copper_records(&items)) {
            Ok(records) => records.into_iter().map(|item| item.uuid).filter(|uuid| ids.contains(uuid)).collect(),
            Err(error) => return after_commit("read_back", format!("{error:#}")),
        };
        if !left.is_empty() {
            return after_commit("read_back", format!("{} item(s) still present after the rip-up: {}", left.len(), left.join(", ")));
        }
        // The board's hash after the rip-up, for the route log (re-review R2).
        let after_sha = client.save_document_to_string_in(document.clone()).ok().map(|t| crate::tools::route_log::sha256_hex(&t));
        Ok(Ok((selected_nets, selected, kept_locked, walks, true, after_sha, checkpoint, accepted)))
    })
    .await?;
    let result = match result {
        Ok(Ok(done)) => Ok(done),
        Ok(Err((after, ripped, checkpoint))) => {
            // The rip-up happened: the route log records it (check_routability
            // reads it), with no board hash, as the board was not read.
            let logged = crate::tools::route_log::append(&board, crate::tools::route_log::Event {
                kind: "rip_up".into(),
                nets: ripped.iter().cloned().collect(),
                board_sha256: None,
                undo_entries: Some(1),
                undo_last_entry: Some("Rip up nets".into()),
                checkpoint: checkpoint.clone(),
                ..Default::default()
            });
            return Ok(crate::tools::commit_outcome::after_commit_reply(
                "rip_up_nets",
                "one KiCad undo step ('Rip up nets')",
                &after,
                json!({
                    "deleted": true,
                    "nets_ripped": ripped,
                    "checkpoint_before": checkpoint,
                    "route_log_note": match logged {
                        Ok(()) => "the rip-up is in the route log (check_routability reads it)".to_string(),
                        Err(error) => format!("the route log could not be written ({error:#})"),
                    },
                }),
            ));
        }
        Err(failure) => Err(failure),
    };
    match result {
        Ok((nets, selected, kept_locked, walks, deleted, after_sha, checkpoint, accepted)) => {
            // The route log records what was actually ripped (Pass 27 review
            // P2): check_routability reads it.
            let mut log_note = None;
            if deleted {
                let ripped: BTreeSet<String> = selected.iter().map(|item| item.net.clone()).collect();
                if let Err(error) = crate::tools::route_log::append(&board, crate::tools::route_log::Event {
                        kind: "rip_up".into(),
                        nets: ripped.into_iter().collect(),
                        board_sha256: after_sha,
                        undo_entries: Some(1),
                        undo_last_entry: Some("Rip up nets".into()),
                        checkpoint: checkpoint.clone(),
                        ..Default::default()
                    }) {
                    log_note = Some(format!("the route log could not be written ({error:#})"));
                }
            }
            Ok(CallToolResult::json(&json!({
            "next_step": if deleted {
                "Export the nets as a group (export_specctra_dsn with nets) and route them again; refill zones if the board has any; then call check_routability (it reads this rip-up from the route log)."
            } else if dry_run {
                "Dry run: call again with dry_run false to delete."
            } else {
                "Nothing matched."
            },
            "dry_run": dry_run,
            "deleted": deleted,
            "nets": nets,
            "footprint_walk": walks,
            "region": region.map(|r| json!({ "x0": r.x0, "y0": r.y0, "x1": r.x1, "y1": r.y1 })),
            "count": selected.len(),
            "by_net": rip_up_summary(&selected),
            "locked_kept": {
                "count": kept_locked.len(),
                "by_net": rip_up_summary(&kept_locked),
                "note": "locked copper (hand routes, fan-out) is kept unless include_locked is true"
            },
            "items": if verbose { json!(selected) } else { json!(format!("{} item(s); verbosity 'full' lists each with its KIID", selected.len())) },
            "undo": if deleted { "one KiCad undo step ('Rip up nets')" } else { "nothing changed" },
            "checkpoint_before": checkpoint,
            "route_log_note": log_note,
            "accepted_copper": if accepted.is_empty() { serde_json::Value::Null } else { json!({
                "nets": accepted,
                "note": format!("{} the accepted copper of {} net(s) replayed from the route lock (the replay in effect); {}", if deleted { "This rip-up took" } else { "This rip-up would take" }, accepted.len(), if deleted { "they are no longer the lock's: route them again, then save a new lock if the result is accepted" } else { "call with dry_run false only if that is meant" }),
            }) },
        })))
        }
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("rip_up_nets", "refused", &failure)),
    }
}

/// Apply thickness/size/visibility to a footprint field. Pure, for tests.
fn restyle_field(
    field: &mut konnect_ipc::gen::kiapi::board::types::Field,
    thickness_mm: Option<f64>,
    size_mm: Option<f64>,
    visible: Option<bool>,
) {
    if let Some(v) = visible {
        field.visible = v;
    }
    let attributes = field
        .text
        .get_or_insert_with(Default::default)
        .text
        .get_or_insert_with(Default::default)
        .attributes
        .get_or_insert_with(Default::default);
    if let Some(t) = thickness_mm {
        attributes.stroke_width = Some(konnect_ipc::builders::distance(t));
    }
    if let Some(s) = size_mm {
        let nm = (s * 1_000_000.0).round() as i64;
        attributes.size = Some(konnect_ipc::gen::kiapi::common::types::Vector2 { x_nm: nm, y_nm: nm });
    }
}

pub(crate) async fn handle_set_footprint_text(args: &serde_json::Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    use konnect_ipc::gen::kiapi::board::types::{BoardLayer, FootprintInstance};
    use konnect_ipc::gen::kiapi::common::types::KiCadObjectType;
    let board = get_path(args, "board")?;
    let wanted: Option<Vec<String>> =
        args["references"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
    let side = args["side"].as_str().map(str::to_string);
    let value_field = args["field"].as_str() == Some("value");
    let thickness = args["thickness_mm"].as_f64();
    let size = args["size_mm"].as_f64();
    let visible = args["visible"].as_bool();
    if thickness.is_none() && size.is_none() && visible.is_none() {
        return Ok(CallToolResult::error("set_footprint_text needs thickness_mm, size_mm and/or visible"));
    }
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let mut changed = Vec::new();
        let mut items = Vec::new();
        for item in client.get_items_in(document.clone(), KiCadObjectType::KotPcbFootprint)? {
            let Ok(mut fp) = FootprintInstance::decode(item.value.as_slice()) else { continue };
            let reference = fp
                .reference_field
                .as_ref()
                .and_then(|f| f.text.as_ref())
                .and_then(|t| t.text.as_ref())
                .map(|t| t.text.clone())
                .unwrap_or_default();
            if wanted.as_ref().is_some_and(|w| !w.contains(&reference)) {
                continue;
            }
            let bottom = fp.layer == BoardLayer::BlBCu as i32;
            if side.as_deref() == Some("top") && bottom || side.as_deref() == Some("bottom") && !bottom {
                continue;
            }
            let field = if value_field { fp.value_field.as_mut() } else { fp.reference_field.as_mut() };
            let Some(field) = field else { continue };
            restyle_field(field, thickness, size, visible);
            changed.push(reference);
            // Review G-M1: every field KiCad sent and Konnect did not edit
            // goes back (embedded files, variants, a later KiCad's fields).
            items.push(konnect_ipc::wire::pack_keeping_unknown(&item.value, &fp, "kiapi.board.types.FootprintInstance")?);
        }
        if let Some(w) = &wanted {
            let missing: Vec<&String> = w.iter().filter(|r| !changed.contains(r)).collect();
            if !missing.is_empty() {
                anyhow::bail!("no footprint {missing:?} on this board (or not on the requested side)");
            }
        }
        if !dry_run && !items.is_empty() {
            client.run_commit("Restyle footprint text", |client| client.update_items_in(document.clone(), items.clone()))?;
        }
        Ok(changed)
    })
    .await?;
    match result {
        Ok(changed) => Ok(CallToolResult::json(&json!({
            "dry_run": dry_run,
            "field": if value_field { "value" } else { "reference" },
            "count": changed.len(),
            "references": changed,
            "thickness_mm": thickness, "size_mm": size, "visible": visible,
            "undo": if dry_run || changed.is_empty() { "nothing changed" } else { "one KiCad undo step ('Restyle footprint text')" },
        }))),
        // Review 2b2 L-1: the typed commit outcome.
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("set_footprint_text", "refused", &failure)),
    }
}

/// Review G-M3 (rest): set a placed footprint's board-side attributes. Every
/// field KiCad sent and this edit does not set goes back unchanged.
pub(crate) async fn handle_set_footprint_attributes(args: &serde_json::Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    use konnect_ipc::gen::kiapi::board::types::FootprintInstance;
    use konnect_ipc::gen::kiapi::common::types::KiCadObjectType;
    let board = get_path(args, "board")?;
    let wanted: Vec<String> = args["references"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if wanted.is_empty() {
        return Ok(CallToolResult::error("set_footprint_attributes needs references: the exact references to change"));
    }
    let board_only = args["board_only"].as_bool();
    let no_bom = args["exclude_from_bom"].as_bool();
    let no_pos = args["exclude_from_pos_files"].as_bool();
    if board_only.is_none() && no_bom.is_none() && no_pos.is_none() {
        return Ok(CallToolResult::error("set_footprint_attributes needs board_only, exclude_from_bom and/or exclude_from_pos_files"));
    }
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let mut rows = Vec::new();
        let mut items = Vec::new();
        let mut seen = Vec::new();
        for item in client.get_items_in(document.clone(), KiCadObjectType::KotPcbFootprint)? {
            let Ok(mut fp) = FootprintInstance::decode(item.value.as_slice()) else { continue };
            let reference = fp.reference_field.as_ref().and_then(|f| f.text.as_ref()).and_then(|t| t.text.as_ref()).map(|t| t.text.clone()).unwrap_or_default();
            if !wanted.contains(&reference) {
                continue;
            }
            seen.push(reference.clone());
            let attributes = fp.attributes.get_or_insert_with(Default::default);
            let before = json!({"board_only": attributes.not_in_schematic, "exclude_from_bom": attributes.exclude_from_bill_of_materials, "exclude_from_pos_files": attributes.exclude_from_position_files});
            if let Some(v) = board_only {
                attributes.not_in_schematic = v;
            }
            if let Some(v) = no_bom {
                attributes.exclude_from_bill_of_materials = v;
            }
            if let Some(v) = no_pos {
                attributes.exclude_from_position_files = v;
            }
            let after = json!({"board_only": attributes.not_in_schematic, "exclude_from_bom": attributes.exclude_from_bill_of_materials, "exclude_from_pos_files": attributes.exclude_from_position_files});
            let has_symbol = !fp.symbol_path.as_ref().map(|p| p.path.is_empty()).unwrap_or(true);
            let changed = before != after;
            rows.push(json!({"reference": reference, "before": before, "after": after, "changed": changed, "has_symbol": has_symbol}));
            if changed {
                items.push(konnect_ipc::wire::pack_keeping_unknown(&item.value, &fp, "kiapi.board.types.FootprintInstance")?);
            }
        }
        let missing: Vec<&String> = wanted.iter().filter(|r| !seen.contains(r)).collect();
        if !missing.is_empty() {
            anyhow::bail!("no footprint {missing:?} on this board");
        }
        if !dry_run && !items.is_empty() {
            client.run_commit("Set footprint attributes", |client| client.update_items_in(document.clone(), items.clone()))?;
        }
        Ok(rows)
    })
    .await?;
    match result {
        Ok(rows) => {
            let changed = rows.iter().filter(|r| r["changed"] == true).count();
            let mut notes = Vec::new();
            if board_only == Some(true) && rows.iter().any(|r| r["has_symbol"] == true) {
                notes.push("a footprint marked board_only still has a schematic symbol link; KiCad's parity check then compares it with that symbol as before");
            }
            if (no_bom.is_some() || no_pos.is_some()) && rows.iter().any(|r| r["has_symbol"] == true) {
                notes.push("update_pcb_from_schematic sets exclude_from_bom / exclude_from_pos_files of a footprint with a symbol from the symbol (set_symbol_flags) again");
            }
            Ok(CallToolResult::json(&json!({
                "dry_run": dry_run,
                "count": changed,
                "footprints": rows,
                "notes": notes,
                "undo": if dry_run || changed == 0 { "nothing changed" } else { "one KiCad undo step ('Set footprint attributes')" },
            })))
        }
        Err(failure) => Ok(crate::tools::commit_outcome::live_failure_reply("set_footprint_attributes", "refused", &failure)),
    }
}

#[cfg(test)]
mod via_and_text_tool_tests {
    use super::*;

    fn via(uuid: &str, x: f64, y: f64, net: &str) -> ViaRecord {
        ViaRecord { uuid: uuid.into(), x, y, net: net.into() }
    }

    #[test]
    fn vias_are_selected_by_uuid_or_position_and_net() {
        let vias = [via("a", 1.0, 1.0, "GND"), via("b", 5.0, 5.0, "ETH_TX_EN"), via("c", 5.02, 5.0, "GND")];
        let by_uuid = select_vias(&vias, &["a".into()], &[], 0.05);
        assert_eq!(by_uuid.iter().map(|v| v.uuid.as_str()).collect::<Vec<_>>(), ["a"]);
        let by_pos = select_vias(&vias, &[], &[(5.0, 5.0, None)], 0.05);
        assert_eq!(by_pos.len(), 2);
        let by_pos_net = select_vias(&vias, &[], &[(5.0, 5.0, Some("ETH_TX_EN".into()))], 0.05);
        assert_eq!(by_pos_net.iter().map(|v| v.uuid.as_str()).collect::<Vec<_>>(), ["b"]);
        assert!(select_vias(&vias, &[], &[(9.0, 9.0, None)], 0.05).is_empty());
    }

    #[test]
    fn a_field_takes_thickness_size_and_visibility() {
        let mut field = konnect_ipc::gen::kiapi::board::types::Field::default();
        restyle_field(&mut field, Some(0.15), Some(1.0), Some(false));
        let attributes = field.text.unwrap().text.unwrap().attributes.unwrap();
        assert_eq!(attributes.stroke_width.unwrap().value_nm, 150_000);
        assert_eq!(attributes.size.unwrap().x_nm, 1_000_000);
        assert!(!field.visible);
    }
}

#[cfg(test)]
mod rip_up_tests {
    use super::*;
    use konnect_ipc::gen::kiapi::board::types::{Net, Track, Via};
    use konnect_ipc::gen::kiapi::common::types::{Kiid, LockedState, Vector2};

    fn record(uuid: &str, kind: &'static str, net: &str, locked: bool, points: &[(f64, f64)]) -> CopperRecord {
        CopperRecord {
            uuid: uuid.into(),
            kind,
            net: net.into(),
            layer: None,
            locked,
            points: points.to_vec(),
            length_mm: 1.0,
            width_mm: 0.2,
        }
    }

    fn test_ctx() -> ToolContext {
        ToolContext::new(
            crate::tools::ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        )
    }

    fn names(items: &[CopperRecord]) -> Vec<&str> {
        items.iter().map(|i| i.uuid.as_str()).collect()
    }

    #[test]
    fn nets_are_ripped_up_whole_or_inside_a_region_and_locked_copper_is_kept() {
        let items = [
            record("t1", "track", "SDA", false, &[(0.0, 0.0), (5.0, 0.0)]),
            record("t2", "track", "SDA", false, &[(5.0, 0.0), (20.0, 0.0)]),
            record("v1", "via", "SDA", true, &[(20.0, 0.0)]),
            record("t3", "track", "GND", false, &[(1.0, 1.0), (2.0, 1.0)]),
        ];
        let sda: BTreeSet<String> = ["SDA".to_string()].into();
        let (all, kept) = select_rip_up(&items, &sda, None, false);
        assert_eq!(names(&all), ["t1", "t2"]);
        assert_eq!(names(&kept), ["v1"]);
        let (all, kept) = select_rip_up(&items, &sda, None, true);
        assert_eq!(names(&all), ["t1", "t2", "v1"]);
        assert!(kept.is_empty());
        // A region with its corners in any order; a track with one end inside
        // goes whole.
        let region = Region { x0: 6.0, y0: 1.0, x1: -1.0, y1: -1.0 };
        let (inside, _) = select_rip_up(&items, &sda, Some(region), true);
        assert_eq!(names(&inside), ["t1", "t2"]);
        let far = Region { x0: 50.0, y0: 50.0, x1: 60.0, y1: 60.0 };
        assert!(select_rip_up(&items, &sda, Some(far), true).0.is_empty());
    }

    #[test]
    fn a_track_crossing_the_region_with_both_ends_outside_is_taken() {
        let items = [
            record("cross", "track", "SDA", false, &[(-5.0, 0.5), (5.0, 0.5)]),
            record("beside", "track", "SDA", false, &[(-5.0, 3.0), (5.0, 3.0)]),
            record("via_in", "via", "SDA", false, &[(0.0, 0.0)]),
            record("arc", "arc", "SDA", false, &[(-3.0, -3.0), (0.0, -0.5), (3.0, -3.0)]),
        ];
        let region = Region { x0: -1.0, y0: -1.0, x1: 1.0, y1: 1.0 };
        let (taken, _) = select_rip_up(&items, &["SDA".to_string()].into(), Some(region), false);
        assert_eq!(names(&taken), ["cross", "via_in", "arc"]);
    }

    fn pad(reference: &str, net: &str, (x, y): (f64, f64)) -> WalkPad {
        WalkPad {
            reference: reference.into(),
            net: Some(net.into()),
            outline: vec![(x - 0.3, y - 0.3), (x + 0.3, y - 0.3), (x + 0.3, y + 0.3), (x - 0.3, y + 0.3)],
            layer: Some("F.Cu".into()),
        }
    }

    fn on(layer: &str, mut item: CopperRecord) -> CopperRecord {
        item.layer = (item.kind != "via").then(|| layer.to_string());
        if item.kind == "via" {
            item.width_mm = 0.6;
        }
        item
    }

    /// The user's rule (plane pads get their own via): moving a part must
    /// never take GND copper beyond the part's own fan-out.
    #[test]
    fn a_footprint_takes_only_the_copper_connected_to_its_pads() {
        let pads = [
            pad("U1", "SDA", (0.0, 0.0)),
            pad("U1", "GND", (0.0, 2.0)),
            pad("U1", "GND", (0.0, 4.0)),
            pad("R1", "SDA", (10.0, 0.0)),
            pad("C1", "GND", (20.0, 2.0)),
        ];
        let items = [
            on("F.Cu", record("s1", "track", "SDA", false, &[(0.0, 0.0), (5.0, 0.0)])),
            on("F.Cu", record("s2", "track", "SDA", false, &[(5.0, 0.0), (10.0, 0.0)])),
            on("F.Cu", record("s3", "track", "SDA", false, &[(10.0, 0.0), (15.0, 0.0)])),
            on("F.Cu", record("g1", "track", "GND", true, &[(0.0, 2.0), (1.0, 3.0)])),
            on("F.Cu", record("v1", "via", "GND", true, &[(1.0, 3.0)])),
            on("B.Cu", record("g2", "track", "GND", false, &[(1.0, 3.0), (8.0, 3.0)])),
            on("F.Cu", record("g3", "track", "GND", false, &[(20.0, 2.0), (25.0, 2.0)])),
            on("F.Cu", record("g4", "track", "GND", false, &[(0.0, 4.0), (3.0, 4.0)])),
            on("F.Cu", record("g5", "track", "GND", false, &[(3.0, 4.0), (6.0, 4.0)])),
            on("F.Cu", record("tee", "track", "SDA", false, &[(2.5, 0.0), (2.5, -3.0)])),
        ];
        let fills = [ZoneFill {
            net: "GND".into(),
            layer: "F.Cu".into(),
            polygon: vec![(2.0, 3.5), (7.0, 3.5), (7.0, 4.5), (2.0, 4.5)],
        }];
        let planes: BTreeSet<String> = ["GND".to_string()].into();
        let (found, reports) = walk_from_footprint("U1", &items, &pads, &fills, &planes, &BTreeSet::new());
        assert_eq!(found, ["g1", "g4", "s1", "s2", "tee", "v1"].iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
        let gnd = reports.iter().find(|r| r.net == "GND").unwrap();
        assert!(gnd.plane_net);
        assert_eq!((gnd.stopped_at.get("plane_via"), gnd.stopped_at.get("zone")), (Some(&1), Some(&1)), "{gnd:?}");
        let sda = reports.iter().find(|r| r.net == "SDA").unwrap();
        assert_eq!((sda.items, sda.stopped_at.get("other_pad")), (3, Some(&1)), "{sda:?}");
        // Not a plane net, GND is still a supply net (by name): it goes
        // through the via, which is no branch. Since Pass 26 every net's walk
        // stops where its copper enters its fill (g5 stays).
        let (found, _) = walk_from_footprint("U1", &items, &pads, &fills, &BTreeSet::new(), &BTreeSet::new());
        assert!(found.contains("g2") && !found.contains("g5") && !found.contains("g3"), "{found:?}");
    }

    /// Review A: a traced +3V3 bus from U2 with taps to U1, C5 and U3.
    /// Ripping U1 takes U1's own tap only; the trunk and the other parts'
    /// taps stay, whether the tap meets the trunk mid-segment or at a joint.
    #[test]
    fn a_supply_trunk_and_other_parts_taps_stay() {
        let pads = [
            pad("U2", "+3V3", (0.0, 0.0)),
            pad("U1", "+3V3", (5.0, 3.0)),
            pad("C5", "+3V3", (10.0, 3.0)),
            pad("U3", "+3V3", (15.0, 3.0)),
            pad("U1", "SIG", (5.0, 6.0)),
            pad("R1", "SIG", (5.0, 9.0)),
        ];
        let items = [
            on("F.Cu", record("trunk1", "track", "+3V3", false, &[(0.0, 0.0), (10.0, 0.0)])),
            on("F.Cu", record("trunk2", "track", "+3V3", false, &[(10.0, 0.0), (15.0, 0.0)])),
            // U1's tap lands on the trunk's body.
            on("F.Cu", record("tap_u1", "track", "+3V3", false, &[(5.0, 3.0), (5.0, 0.0)])),
            // C5's tap meets the trunk at a joint (three tracks meet).
            on("F.Cu", record("tap_c5", "track", "+3V3", false, &[(10.0, 3.0), (10.0, 0.0)])),
            on("F.Cu", record("tap_u3", "track", "+3V3", false, &[(15.0, 3.0), (15.0, 0.0)])),
            on("F.Cu", record("sig", "track", "SIG", false, &[(5.0, 6.0), (5.0, 9.0)])),
        ];
        let none = BTreeSet::new();
        let (found, reports) = walk_from_footprint("U1", &items, &pads, &[], &none, &none);
        assert_eq!(found, ["sig", "tap_u1"].iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
        let supply = reports.iter().find(|r| r.net == "+3V3").unwrap();
        assert!(supply.supply_net && !supply.plane_net);
        assert_eq!(supply.stopped_at.get("branch"), Some(&1), "{supply:?}");
        // C5 sits on a joint where three tracks meet.
        let (found, _) = walk_from_footprint("C5", &items, &pads, &[], &none, &none);
        assert_eq!(found, ["tap_c5"].iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
        // Walked from the trunk's own part, the trunk stops at U1's tap.
        let (found, _) = walk_from_footprint("U2", &items, &pads, &[], &none, &none);
        assert_eq!(found, ["trunk1"].iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
        // A signal net (two pads, no role) is walked to the next pad as before.
        assert!(!reports.iter().find(|r| r.net == "SIG").unwrap().supply_net);
        assert!(ground_like("/sheet/AGND") && ground_like("VSSA") && !ground_like("+3V3"));
    }

    #[test]
    fn live_items_become_records_with_lock_state_and_length() {
        let net = Some(Net { name: "SDA".into(), ..Default::default() });
        let track = Track {
            id: Some(Kiid { value: "t".into() }),
            start: Some(Vector2 { x_nm: 0, y_nm: 0 }),
            end: Some(Vector2 { x_nm: 3_000_000, y_nm: 4_000_000 }),
            locked: LockedState::LsLocked as i32,
            net: net.clone(),
            ..Default::default()
        };
        let via = Via {
            id: Some(Kiid { value: "v".into() }),
            position: Some(Vector2 { x_nm: 1_000_000, y_nm: 2_000_000 }),
            net,
            ..Default::default()
        };
        let records = copper_records(&[
            konnect_ipc::builders::pack_any(&track, "kiapi.board.types.Track"),
            konnect_ipc::builders::pack_any(&via, "kiapi.board.types.Via"),
        ])
        .unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!((records[0].kind, records[0].locked, records[0].net.as_str()), ("track", true, "SDA"));
        assert!((records[0].length_mm - 5.0).abs() < 1e-9);
        assert_eq!((records[1].kind, records[1].locked), ("via", false));
        assert_eq!(records[1].points, vec![(1.0, 2.0)]);
        let summary = rip_up_summary(&records);
        assert_eq!(summary[0]["tracks"], 1);
        assert_eq!(summary[0]["vias"], 1);
        assert_eq!(summary[0]["length_mm"], 5.0);
    }

    /// Review C: a project that ignores unconnected items would make every
    /// net read as complete; the DRC copy always reports them.
    #[test]
    fn the_drc_copy_of_the_project_always_reports_unconnected_items() {
        let ignored = r#"{"board": {"design_settings": {"rule_severities": {"unconnected_items": "ignore", "clearance": "warning"}}}, "meta": {"version": 3}}"#;
        let fixed: serde_json::Value = serde_json::from_str(&project_for_drc(ignored)).unwrap();
        assert_eq!(fixed["board"]["design_settings"]["rule_severities"]["unconnected_items"], "error");
        assert_eq!(fixed["board"]["design_settings"]["rule_severities"]["clearance"], "warning", "nothing else changes");
        let warning = ignored.replace("\"ignore\"", "\"warning\"");
        assert_eq!(project_for_drc(&warning), warning, "a warning is still reported");
        let already = ignored.replace("\"ignore\"", "\"error\"");
        assert_eq!(project_for_drc(&already), already, "an error setting is copied verbatim");
        assert_eq!(project_for_drc("{\"meta\": {}}"), "{\"meta\": {}}", "no setting: KiCad's default (error) applies");
        assert_eq!(project_for_drc("not json"), "not json");
        // Review C-L2: an ignored blocking rule is reported in the copy too.
        let hidden = r#"{"board": {"design_settings": {"rule_severities": {"shorting_items": "ignore", "clearance": "ignore", "silk_overlap": "ignore"}}}}"#;
        let fixed: serde_json::Value = serde_json::from_str(&project_for_drc(hidden)).unwrap();
        let s = &fixed["board"]["design_settings"]["rule_severities"];
        assert_eq!((s["shorting_items"].as_str(), s["clearance"].as_str(), s["silk_overlap"].as_str()), (Some("error"), Some("error"), Some("ignore")), "{s}");
    }

    #[test]
    fn only_teardrops_the_import_made_are_tracked() {
        let after = konnect_sexp::parse_sexp(
            "(kicad_pcb (zone (net \"A\") (uuid \"old\") (attr (teardrop (type padvia)))) \
             (zone (net \"B\") (uuid \"new\") (attr (teardrop (type padvia)))) (zone (net \"B\") (uuid \"pour\")))",
        )
        .unwrap();
        let found = new_teardrop_zones("(kicad_pcb (zone (uuid \"old\")))", &after);
        assert_eq!(found, std::collections::HashMap::from([("new".to_string(), "B".to_string())]));
    }

    /// Review finding 2: the outputs are written last and a failure leaves
    /// no partial file (the caller then rolls the import back).
    #[test]
    fn a_failed_report_write_leaves_no_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let candidate = dir.path().join("c.kicad_pcb");
        // The report's directory is a file, so it cannot be created.
        std::fs::write(dir.path().join("blocked"), "x").unwrap();
        let report = dir.path().join("blocked").join("c.drc.json");
        assert!(write_import_outputs(&candidate, "(kicad_pcb)", &report, "{}").is_err());
        assert!(!candidate.exists(), "the candidate is removed again");
        let report = dir.path().join("c.drc.json");
        write_import_outputs(&candidate, "(kicad_pcb)", &report, "{}").unwrap();
        assert!(candidate.exists() && report.exists());
        assert!(write_import_outputs(&candidate, "(kicad_pcb)", &report, "{}").is_err(), "never replaced");
    }

    /// Review finding 7: created items carry their own nets; nothing is
    /// paired with the request by position.
    #[test]
    fn created_items_are_read_with_their_own_nets() {
        let track = |id: &str, net: &str| {
            konnect_ipc::builders::pack_any(
                &Track { id: Some(Kiid { value: id.into() }), net: Some(Net { name: net.into(), ..Default::default() }), ..Default::default() },
                "kiapi.board.types.Track",
            )
        };
        let via = konnect_ipc::builders::pack_any(
            &Via { id: Some(Kiid { value: "v".into() }), net: Some(Net { name: "GND".into(), ..Default::default() }), ..Default::default() },
            "kiapi.board.types.Via",
        );
        let items = created_route_items(&[track("b", "SCL"), via, track("a", "SDA")]).unwrap();
        assert_eq!(items, vec![("b".into(), "SCL".into()), ("v".into(), "GND".into()), ("a".into(), "SDA".into())]);
        assert!(created_route_items(&[track("x", "")]).is_err(), "a created item without a net is refused");
    }

    #[test]
    fn the_ses_net_filter_refuses_empty_and_blank_names() {
        assert_eq!(ses_net_filter(&json!({})).unwrap(), None);
        assert_eq!(ses_net_filter(&json!({ "nets": ["A", "B"] })).unwrap().unwrap().len(), 2);
        assert!(ses_net_filter(&json!({ "nets": [] })).is_err());
        assert!(ses_net_filter(&json!({ "nets": [" "] })).is_err());
        assert!(ses_net_filter(&json!({ "nets": "A" })).is_err());
    }

    #[tokio::test]
    async fn apply_refuses_bad_accept_and_require_complete_without_per_net() {
        let ctx = test_ctx();
        let base = json!({ "board": "/x/b.kicad_pcb", "ses_path": "/x/b.ses", "manifest_path": "/x/m.json", "candidate_output_path": "/x/c.kicad_pcb" });
        let mut bad = base.clone();
        bad["accept"] = json!("some");
        let result = handle_apply_specctra_ses(&bad, &ctx).await.unwrap();
        assert!(result.is_error);
        let mut lonely = base.clone();
        lonely["require_complete"] = json!(true);
        let result = handle_apply_specctra_ses(&lonely, &ctx).await.unwrap();
        assert!(result.is_error);
        let text = serde_json::to_string(&result).unwrap();
        assert!(text.contains("per_net"), "{text}");
        let mut grouped = base.clone();
        grouped["groups"] = json!([["A", "B"]]);
        assert!(handle_apply_specctra_ses(&grouped, &ctx).await.unwrap().is_error, "groups need per_net");
        assert_eq!(groups_argument(&json!({ "groups": [["A", "B"], ["C", "D", "E"]] })).unwrap().len(), 2);
        assert!(groups_argument(&json!({ "groups": [["A"]] })).is_err(), "a group of one");
        assert!(groups_argument(&json!({ "groups": ["A", "B"] })).is_err());
    }

    #[tokio::test]
    async fn rip_up_needs_nets_or_footprints_and_a_whole_region() {
        let ctx = test_ctx();
        let none = handle_rip_up_nets(&json!({ "board": "/x/b.kicad_pcb" }), &ctx).await.unwrap();
        assert!(none.is_error);
        let half = handle_rip_up_nets(&json!({ "board": "/x/b.kicad_pcb", "nets": ["A"], "region": { "x0": 1 } }), &ctx).await.unwrap();
        assert!(half.is_error);
        assert!(serde_json::to_string(&half).unwrap().contains("region"));
    }
}

/// One resolved point of a path: where it is, and the pad it names (if any).
#[derive(Debug, Clone)]
struct PathPoint {
    x: f64,
    y: f64,
    pad: Option<(String, String)>,
}

/// Validate the `paths` / `vias` arguments into plain data before any IPC.
#[allow(clippy::type_complexity)]
fn parse_route_path_args(
    args: &serde_json::Value,
) -> Result<(Vec<(String, Option<f64>, Vec<serde_json::Value>)>, Vec<serde_json::Value>), CallToolResult> {
    let invalid = |field: &str, reason: String| {
        CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: field.to_string(), reason: reason.clone() },
            format!("Invalid '{field}': {reason}"),
        )
    };
    let paths = args["paths"].as_array().cloned().unwrap_or_default();
    let vias = args["vias"].as_array().cloned().unwrap_or_default();
    if paths.is_empty() && vias.is_empty() {
        return Err(invalid("paths", "give at least one path or via".into()));
    }
    // Review F-L2: a width, via size or drill that is given is a positive
    // finite length, and a drill is smaller than its via.
    let positive = |v: &serde_json::Value| v.is_null() || v.as_f64().is_some_and(|x| x.is_finite() && x > 0.0);
    if !positive(&args["width"]) {
        return Err(invalid("width", format!("{} is not a positive width in mm", args["width"])));
    }
    let mut parsed = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        if !positive(&path["width"]) {
            return Err(invalid("paths", format!("path {i}: width {} is not a positive width in mm", path["width"])));
        }
        let layer = path["layer"].as_str().unwrap_or("").to_string();
        if konnect_ipc::builders::try_layer_from_name(&layer).is_err() || !konnect_sexp::layers::is_copper_name(&layer) {
            return Err(invalid("paths", format!("path {i}: '{layer}' is not a copper layer")));
        }
        let points = path["points"].as_array().cloned().unwrap_or_default();
        if points.len() < 2 {
            return Err(invalid("paths", format!("path {i}: needs at least two points")));
        }
        for (j, p) in points.iter().enumerate() {
            let xy = p["x"].is_number() && p["y"].is_number();
            let pad = p["ref"].is_string() && p["pad"].is_string();
            if xy == pad {
                return Err(invalid("paths", format!("path {i} point {j}: give either x and y, or ref and pad")));
            }
        }
        parsed.push((layer, path["width"].as_f64(), points));
    }
    for (i, via) in vias.iter().enumerate() {
        if !(via["x"].is_number() && via["y"].is_number()) {
            return Err(invalid("vias", format!("via {i}: x and y are required")));
        }
        for key in ["size", "drill"] {
            if !positive(&via[key]) {
                return Err(invalid("vias", format!("via {i}: {key} {} is not a positive length in mm", via[key])));
            }
        }
        if let (Some(size), Some(drill)) = (via["size"].as_f64(), via["drill"].as_f64()) {
            if drill >= size {
                return Err(invalid("vias", format!("via {i}: drill {drill} mm is not smaller than its size {size} mm")));
            }
        }
    }
    Ok((parsed, vias))
}

/// A via request: position, optional size and drill, and its layer span.
type ViaRequest = (f64, f64, Option<f64>, Option<f64>, (String, String, Option<String>));

/// One net's share of a `route_path` call, validated before any IPC.
struct RouteSpec {
    paths: Vec<(String, Option<f64>, Vec<serde_json::Value>)>,
    vias: Vec<ViaRequest>,
    net: Option<String>,
    width: Option<f64>,
}

#[allow(clippy::type_complexity)]
fn route_spec(spec: &serde_json::Value, default_width: Option<f64>) -> Result<RouteSpec, CallToolResult> {
    let (paths, vias) = parse_route_path_args(spec)?;
    let mut via_specs = Vec::new();
    for (i, via) in vias.iter().enumerate() {
        let start = via["start_layer"].as_str().unwrap_or("F.Cu").to_string();
        let end = via["end_layer"].as_str().unwrap_or("B.Cu").to_string();
        match via_span(&start, &end, via["via_type"].as_str()) {
            Ok(_) => via_specs.push((
                via["x"].as_f64().unwrap(),
                via["y"].as_f64().unwrap(),
                via["size"].as_f64(),
                via["drill"].as_f64(),
                (start, end, via["via_type"].as_str().map(str::to_string)),
            )),
            Err(reason) => {
                return Err(CallToolResult::error_kind(
                    ToolErrorKind::InvalidArgument { field: "vias".into(), reason: format!("via {i}: {reason}") },
                    format!("Invalid 'vias': via {i}: {reason}"),
                ))
            }
        }
    }
    Ok(RouteSpec { paths, vias: via_specs, net: spec["net"].as_str().map(str::to_string), width: spec["width"].as_f64().or(default_width) })
}

/// A pad as route_path needs it, from KiCad's live pads or the saved file.
#[derive(Debug, Clone)]
pub(crate) struct RoutePad {
    pub number: String,
    pub x: f64,
    pub y: f64,
    pub net: String,
    pub smd: bool,
    pub layers: Vec<String>,
}

/// A via as laid: position, size, drill and span.
#[derive(Debug, Clone)]
pub(crate) struct RouteVia {
    pub x: f64,
    pub y: f64,
    pub size: f64,
    pub drill: f64,
    pub start: String,
    pub end: String,
    pub kind: Option<String>,
}

/// One net's route, resolved to coordinates (Pass 31: shared by the live
/// commit, the offline trial and the offline write).
#[derive(Debug, Clone)]
pub(crate) struct RoutedNet {
    pub net: String,
    pub segments: Vec<(String, f64, (f64, f64), (f64, f64))>,
    pub vias: Vec<RouteVia>,
    pub length: f64,
}

fn resolve_routes(
    specs: &[RouteSpec],
    pads_of: &mut dyn FnMut(&str) -> anyhow::Result<Vec<RoutePad>>,
    classes: &dyn Fn(&str) -> crate::tools::fanout::FanoutOptions,
) -> anyhow::Result<Vec<RoutedNet>> {
    let mut pads_by_ref: BTreeMap<String, Vec<RoutePad>> = BTreeMap::new();
    let mut out = Vec::new();
    for spec in specs {
        let mut resolved: Vec<(String, Option<f64>, Vec<PathPoint>)> = Vec::new();
        for (layer, width, points) in &spec.paths {
            let mut pts = Vec::new();
            for p in points {
                if let (Some(x), Some(y)) = (p["x"].as_f64(), p["y"].as_f64()) {
                    pts.push(PathPoint { x, y, pad: None });
                    continue;
                }
                let reference = p["ref"].as_str().unwrap().to_string();
                let number = p["pad"].as_str().unwrap().to_string();
                if !pads_by_ref.contains_key(&reference) {
                    let pads = pads_of(&reference)?;
                    pads_by_ref.insert(reference.clone(), pads);
                }
                let pad = pads_by_ref[&reference]
                    .iter()
                    .find(|pad| pad.number == number)
                    .with_context(|| format!("{reference} has no pad '{number}'"))?;
                if pad.smd && !pad.layers.iter().any(|l| l == layer) {
                    anyhow::bail!("{reference}.{number} is a surface-mount pad on {:?}, not on {layer}", pad.layers);
                }
                pts.push(PathPoint { x: pad.x, y: pad.y, pad: Some((reference, number)) });
            }
            resolved.push((layer.clone(), *width, pts));
        }
        // The net: named, or the one net every named pad shares.
        let pad_nets: BTreeSet<String> = resolved
            .iter()
            .flat_map(|(_, _, pts)| pts.iter().filter_map(|p| p.pad.clone()))
            .map(|(r, n)| pads_by_ref[&r].iter().find(|pad| pad.number == n).map(|pad| pad.net.clone()).unwrap_or_default())
            .collect();
        let net = match (&spec.net, pad_nets.len()) {
            (Some(net), _) => {
                if let Some(other) = pad_nets.iter().find(|n| *n != net) {
                    anyhow::bail!("a named pad is on net '{other}', not '{net}'");
                }
                net.clone()
            }
            (None, 1) => pad_nets.into_iter().next().unwrap(),
            (None, 0) => anyhow::bail!("no pad is named; pass `net`"),
            (None, _) => anyhow::bail!("the named pads are on different nets: {pad_nets:?}"),
        };
        if net.is_empty() {
            anyhow::bail!("the named pads carry no net; pass `net`");
        }
        let sizes = classes(&net);
        let mut routed = RoutedNet { net: net.clone(), segments: Vec::new(), vias: Vec::new(), length: 0.0 };
        for (layer, width, points) in &resolved {
            let w = width.or(spec.width).unwrap_or(sizes.track_width_mm);
            for pair in points.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                let l = (b.x - a.x).hypot(b.y - a.y);
                if l < 1e-6 {
                    continue;
                }
                routed.segments.push((layer.clone(), w, (a.x, a.y), (b.x, b.y)));
                routed.length += l;
            }
        }
        for (x, y, size, drill, (start, end, kind)) in &spec.vias {
            routed.vias.push(RouteVia {
                x: *x,
                y: *y,
                size: size.unwrap_or(sizes.via_size_mm),
                drill: drill.unwrap_or(sizes.via_drill_mm),
                start: start.clone(),
                end: end.clone(),
                kind: kind.clone(),
            });
        }
        out.push(routed);
    }
    Ok(out)
}

fn route_summary(routes: &[RoutedNet]) -> Vec<serde_json::Value> {
    routes
        .iter()
        .map(|r| json!({"net": r.net, "segments": r.segments.len(), "vias": r.vias.len(), "routed_length_mm": (r.length * 1000.0).round() / 1000.0}))
        .collect()
}

fn sexp_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn mm(v: f64) -> String {
    let r = (v * 1e6).round() / 1e6;
    if r == 0.0 { "0".to_string() } else { format!("{r}") }
}

/// The routes as KiCad 10 board text (the format `pcb_io_kicad_sexpr`
/// writes: net by name, `locked yes`, via type keyword), with fresh KIIDs,
/// inserted before the board's closing parenthesis. Returns the text and the
/// KIIDs created.
pub(crate) fn insert_routes(board: &str, routes: &[RoutedNet], lock: bool) -> anyhow::Result<(String, Vec<String>)> {
    let close = board.rfind(')').context("the board text has no closing parenthesis")?;
    let locked = if lock { "\t\t(locked yes)\n" } else { "" };
    let mut items = String::new();
    let mut ids = Vec::new();
    for route in routes {
        let net = sexp_quote(&route.net);
        for (layer, w, a, b) in &route.segments {
            let id = uuid::Uuid::new_v4().to_string();
            items.push_str(&format!(
                "\t(segment\n\t\t(start {} {})\n\t\t(end {} {})\n\t\t(width {})\n\t\t(layer {})\n{locked}\t\t(net {net})\n\t\t(uuid \"{id}\")\n\t)\n",
                mm(a.0), mm(a.1), mm(b.0), mm(b.1), mm(*w), sexp_quote(layer)
            ));
            ids.push(id);
        }
        for via in &route.vias {
            let (_, _, kind) = via_span(&via.start, &via.end, via.kind.as_deref()).map_err(|e| anyhow::anyhow!(e))?;
            let keyword = match format!("{kind:?}").to_lowercase() {
                k if k.contains("blind") => " blind",
                k if k.contains("buried") => " buried",
                k if k.contains("micro") => " micro",
                _ => "",
            };
            let id = uuid::Uuid::new_v4().to_string();
            items.push_str(&format!(
                "\t(via{keyword}\n\t\t(at {} {})\n\t\t(size {})\n\t\t(drill {})\n\t\t(layers {} {})\n{locked}\t\t(net {net})\n\t\t(uuid \"{id}\")\n\t)\n",
                mm(via.x), mm(via.y), mm(via.size), mm(via.drill), sexp_quote(&via.start), sexp_quote(&via.end)
            ));
            ids.push(id);
        }
    }
    let mut out = String::with_capacity(board.len() + items.len());
    out.push_str(board[..close].trim_end_matches(['\t', ' ']));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&items);
    out.push_str(&board[close..]);
    Ok((out, ids))
}

/// What each KIID on a board is, for naming the items of a DRC violation
/// (Pass 31, board run #7): pads as `REF.PAD` with net and layers, tracks
/// and vias with net and layer, zones with net.
fn board_item_index(text: &str) -> BTreeMap<String, serde_json::Value> {
    let mut index = BTreeMap::new();
    let Ok(tree) = konnect_sexp::parse_sexp(text) else { return index };
    let child = |node: &konnect_sexp::SexpNode, head: &str| node.children().and_then(|c| c.iter().find(|n| n.head() == Some(head)).cloned());
    let value = |node: &konnect_sexp::SexpNode, head: &str| child(node, head).and_then(|n| n.children().and_then(|c| c.get(1)).and_then(|v| v.as_str().map(str::to_string)));
    let layers = |node: &konnect_sexp::SexpNode| -> Vec<String> {
        child(node, "layers").or_else(|| child(node, "layer")).and_then(|n| n.children().map(|c| c[1..].iter().filter_map(|v| v.as_str().map(str::to_string)).collect())).unwrap_or_default()
    };
    for item in tree.children().unwrap_or(&[]) {
        match item.head() {
            Some("footprint") => {
                let reference = item
                    .children()
                    .unwrap_or(&[])
                    .iter()
                    .find(|n| n.head() == Some("property") && n.children().and_then(|c| c.get(1)).and_then(|v| v.as_str()) == Some("Reference"))
                    .and_then(|n| n.children().and_then(|c| c.get(2)).and_then(|v| v.as_str().map(str::to_string)))
                    .unwrap_or_default();
                for pad in item.children().unwrap_or(&[]).iter().filter(|n| n.head() == Some("pad")) {
                    let number = pad.children().and_then(|c| c.get(1)).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if let Some(id) = value(pad, "uuid") {
                        index.insert(id, json!({"kind": "pad", "pad": format!("{reference}.{number}"), "net": value(pad, "net"), "layers": layers(pad)}));
                    }
                }
                if let Some(id) = value(item, "uuid") {
                    index.insert(id, json!({"kind": "footprint", "ref": reference}));
                }
            }
            Some(kind @ ("segment" | "arc" | "via" | "zone")) => {
                if let Some(id) = value(item, "uuid") {
                    let kind = if kind == "segment" { "track" } else { kind };
                    index.insert(id, json!({"kind": kind, "net": value(item, "net"), "layers": layers(item)}));
                }
            }
            _ => {}
        }
    }
    index
}

/// A DRC finding with its location and both items named.
fn located_violation(v: &cli::DrcViolation, index: &BTreeMap<String, serde_json::Value>, created: &BTreeSet<String>) -> serde_json::Value {
    let items: Vec<serde_json::Value> = v
        .items
        .iter()
        .map(|item| {
            let mut out = json!({"description": item.description, "at": item.pos.map(|p| json!({"x": p.x, "y": p.y}))});
            if let Some(id) = &item.uuid {
                out["uuid"] = json!(id);
                out["new"] = json!(created.contains(id));
                if let Some(known) = index.get(id) {
                    for (k, val) in known.as_object().into_iter().flatten() {
                        out[k] = val.clone();
                    }
                }
            }
            // KiCad's own wording when the KIID is not on the board text
            // (KiCad re-issues invalid ones): "Pad 2 [B] of R1 on F.Cu".
            if out.get("kind").is_none() {
                if let Some(rest) = item.description.strip_prefix("Pad ") {
                    if let (Some(open), Some(close), Some(of)) = (rest.find(" ["), rest.find("] of "), rest.find(" of ")) {
                        let number = &rest[..open];
                        let net = &rest[open + 2..close];
                        let reference = rest[of + 4..].split_whitespace().next().unwrap_or("");
                        out["kind"] = json!("pad");
                        out["pad"] = json!(format!("{reference}.{number}"));
                        out["net"] = json!(net);
                    }
                }
            }
            out
        })
        .collect();
    // KiCad gives each item's own position (a track's is its start): the
    // obstacle's (an item the call did not create) marks the place better.
    let obstacle = v.items.iter().find(|i| i.pos.is_some() && i.uuid.as_ref().is_none_or(|id| !created.contains(id))).and_then(|i| i.pos);
    let at = obstacle.or(v.pos).or_else(|| v.items.iter().find_map(|i| i.pos));
    let layer = items.iter().find(|i| i["new"] == true).and_then(|i| i["layers"].as_array().and_then(|l| l.first().cloned()));
    json!({"rule": v.rule, "severity": v.severity, "description": v.description, "at": at.map(|p| json!({"x": p.x, "y": p.y})), "layer": layer, "items": items})
}

/// The offline trial: KiCad DRC (project rules, zones refilled when the board
/// has zones) of the board before and with the routes. Nothing is written.
#[derive(Clone)]
pub(crate) struct RouteTrial {
    pub(crate) baseline: cli::DrcReport,
    /// The DRC of the board with the routes (Pass 33 review M2: per-net
    /// unconnected counts).
    pub(crate) report: cli::DrcReport,
    pub(crate) violations: Vec<serde_json::Value>,
    pub(crate) new_unconnected: Vec<serde_json::Value>,
    pub(crate) unconnected_before: Option<usize>,
    pub(crate) unconnected_after: Option<usize>,
}

impl RouteTrial {
    /// No new DRC error, and no net with more unconnected items than in the
    /// baseline (a net that was complete counts as 0). The total is checked
    /// too, for unconnected items KiCad names no net in. Final check
    /// follow-up: by total alone, a route that completes its own net and
    /// cuts another net's pour (one closes, one opens) passed.
    pub(crate) fn passes(&self) -> bool {
        self.violations.is_empty() && self.nets_with_more_unconnected().is_empty() && !matches!((self.unconnected_before, self.unconnected_after), (Some(b), Some(a)) if a > b)
    }

    /// The nets whose unconnected count rose from the baseline.
    pub(crate) fn nets_with_more_unconnected(&self) -> BTreeSet<String> {
        nets_with_more_unconnected(&self.baseline, &self.report)
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        json!({
            "passes": self.passes(),
            "new_drc_errors": self.violations.len(),
            "violations": self.violations,
            "unconnected_before": self.unconnected_before,
            "unconnected_after": self.unconnected_after,
            "nets_with_more_unconnected": self.nets_with_more_unconnected(),
            "new_unconnected": self.new_unconnected,
            "method": "offline kicad-cli DRC of the board text with and without the routes (project .kicad_pro and .kicad_dru; zones refilled when the board has zones)",
        })
    }
}

pub(crate) async fn route_trial(cli_path: &str, board: &Path, before: &str, candidate: &str, created: &[String]) -> anyhow::Result<RouteTrial> {
    let refill = before.contains("(zone");
    let (baseline, _) = drc_with_project_rules(cli_path, board, before, refill).await?;
    let (report, _) = drc_with_project_rules(cli_path, board, candidate, refill).await?;
    let index = board_item_index(candidate);
    let created: BTreeSet<String> = created.iter().cloned().collect();
    let violations = new_drc_errors(&baseline, &report).into_iter().map(|v| located_violation(v, &index, &created)).collect();
    let keys: BTreeSet<String> = baseline.unconnected_items.iter().flatten().map(violation_key).collect();
    let new_unconnected = report.unconnected_items.iter().flatten().filter(|v| !keys.contains(&violation_key(v))).map(|v| located_violation(v, &index, &created)).collect();
    let count = |r: &cli::DrcReport| r.unconnected_items.as_ref().map(Vec::len);
    Ok(RouteTrial { unconnected_before: count(&baseline), unconnected_after: count(&report), baseline, report, violations, new_unconnected })
}

/// Review M2: the net named in a DRC item's description (`Track [/NRST] on
/// F.Cu …`, `Pad 1 [GND] of U1 …`), KiCad's own wording.
fn item_net(description: &str) -> Option<String> {
    let start = description.find('[')?;
    let end = description[start + 1..].find(']')? + start + 1;
    Some(description[start + 1..end].to_string())
}

/// Per net, the unconnected items of a report (an item pair counts for each
/// net it names, once).
pub(crate) fn unconnected_by_net(report: &cli::DrcReport) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for v in report.unconnected_items.iter().flatten() {
        let nets: BTreeSet<String> = v.items.iter().filter_map(|i| item_net(&i.description)).collect();
        for n in nets {
            *out.entry(n).or_insert(0) += 1;
        }
    }
    out
}

/// Review M2: the nets whose unconnected count rose from the trial's
/// baseline to `after` (a total can hide one net closing and another opening).
pub(crate) fn nets_with_more_unconnected(baseline: &cli::DrcReport, after: &cli::DrcReport) -> BTreeSet<String> {
    let (was, now) = (unconnected_by_net(baseline), unconnected_by_net(after));
    now.into_iter().filter(|(n, c)| *c > was.get(n).copied().unwrap_or(0)).map(|(n, _)| n).collect()
}

/// Why a gate refuses on connectivity: a net with more unconnected items
/// than in the baseline (named), or more in all (items KiCad names no net
/// in). Shared by every DRC gate on KiCad's board (route_path's commit, the
/// fan-out, tidy_routes): by total alone one net closing hid another opening.
pub(crate) fn unconnected_regression(baseline: &cli::DrcReport, report: &cli::DrcReport) -> Option<String> {
    let rose = nets_with_more_unconnected(baseline, report);
    let total = |r: &cli::DrcReport| r.unconnected_items.as_ref().map(Vec::len);
    if !rose.is_empty() {
        let (was, now) = (unconnected_by_net(baseline), unconnected_by_net(report));
        let list: Vec<String> = rose.iter().map(|n| format!("{n} {} -> {}", was.get(n).copied().unwrap_or(0), now.get(n).copied().unwrap_or(0))).collect();
        return Some(format!("the change leaves more unconnected items on {} (zones refilled)", list.join(", ")));
    }
    match (total(baseline), total(report)) {
        (Some(was), Some(now)) if now > was => Some(format!("the change leaves {now} unconnected items where there were {was} (zones refilled)")),
        _ => None,
    }
}

/// Review M2: which routes a batch's violations blame: for each violation,
/// the latest route whose created KIIDs it names (two routes that clash: the
/// later one is refused, the earlier stays). Unconnected items are not blame
/// (a good partial route on a multi-pad net always names one: KiCad redraws
/// the net's remaining airwire from it).
pub(crate) fn blame_routes(violations: &[serde_json::Value], ids_of: &[Vec<String>]) -> BTreeSet<usize> {
    violations
        .iter()
        .filter_map(|v| v["items"].as_array().into_iter().flatten().filter_map(|i| i["uuid"].as_str()).filter_map(|id| ids_of.iter().position(|ids| ids.iter().any(|x| x == id))).max())
        .collect()
}

/// The routes whose created KIIDs a violation names.
fn routes_named(v: &serde_json::Value, ids_of: &[Vec<String>]) -> BTreeSet<usize> {
    v["items"].as_array().into_iter().flatten().filter_map(|i| i["uuid"].as_str()).filter_map(|id| ids_of.iter().position(|ids| ids.iter().any(|x| x == id))).collect()
}

/// Review M2: route indices grouped so the halves of a pair go together (an
/// intent `pair`, or `_P`/`_N`, `+`/`-`, `_DP`/`_DN` names, as tidy_routes'
/// protected nets).
pub(crate) fn pair_groups(nets: &[String], intent: Option<&crate::tools::design_intent::DesignIntent>) -> Vec<usize> {
    let partner = |a: &str, b: &str| -> bool {
        if let Some(i) = intent {
            if i.nets.get(a).and_then(|n| n.pair.as_deref()) == Some(b) || i.nets.get(b).and_then(|n| n.pair.as_deref()) == Some(a) {
                return true;
            }
        }
        ["_P", "_N", "+", "-", "_DP", "_DN"].iter().any(|x| ["_P", "_N", "+", "-", "_DP", "_DN"].iter().any(|y| x != y && a.strip_suffix(x).is_some_and(|base| Some(base) == b.strip_suffix(y))))
    };
    let mut group: Vec<usize> = (0..nets.len()).collect();
    for i in 0..nets.len() {
        for j in 0..i {
            if nets[i] == nets[j] || partner(&nets[i], &nets[j]) {
                let (gi, gj) = (group[i], group[j]);
                for g in group.iter_mut() {
                    if *g == gi {
                        *g = gj;
                    }
                }
            }
        }
    }
    group
}

/// Pass 33 (board run N10), review M2: independent routes in one trial. A
/// violation is blamed on the route whose created items it names (the later
/// of two that clash). A net whose unconnected count rose has its routes
/// trialled alone, and a route whose own net's count rises alone is refused.
/// Refusing a route refuses its pair partner and the other routes of its
/// net in the batch. The rest are trialled again until the trial passes:
/// no violation and no net with more unconnected items.
pub(crate) async fn select_independent(cli_path: &str, board: &Path, before: &str, routes: Vec<RoutedNet>, lock: bool) -> anyhow::Result<(Vec<RoutedNet>, Vec<(String, RouteTrial)>, Option<RouteTrial>)> {
    // Review F-INT1: never a silent "no intent" (route_path refuses).
    let intent = Some(crate::tools::design_intent::intent_checked(board)?.0);
    let mut kept = routes;
    let mut refused: Vec<(String, RouteTrial)> = Vec::new();
    let only = |trial: &RouteTrial, ids: &[String]| -> RouteTrial {
        let names = |v: &serde_json::Value| v["items"].as_array().into_iter().flatten().any(|i| i["uuid"].as_str().is_some_and(|u| ids.iter().any(|x| x == u)));
        RouteTrial {
            baseline: trial.baseline.clone(),
            report: trial.report.clone(),
            violations: trial.violations.iter().filter(|v| names(v)).cloned().collect(),
            new_unconnected: trial.new_unconnected.iter().filter(|v| names(v)).cloned().collect(),
            unconnected_before: trial.unconnected_before,
            unconnected_after: trial.unconnected_after,
        }
    };
    while !kept.is_empty() {
        let mut text = before.to_string();
        let mut ids_of: Vec<Vec<String>> = Vec::new();
        for route in &kept {
            let (next, ids) = insert_routes(&text, std::slice::from_ref(route), lock)?;
            text = next;
            ids_of.push(ids);
        }
        let all: Vec<String> = ids_of.concat();
        let trial = route_trial(cli_path, board, before, &text, &all).await?;
        let rose = nets_with_more_unconnected(&trial.baseline, &trial.report);
        if trial.violations.is_empty() && rose.is_empty() {
            return Ok((kept, refused, Some(trial)));
        }
        // A violation naming one route blames it. One naming two routes (a
        // clash): each of them is trialled alone, and the one that fails
        // alone is blamed (the reviewer's case: a good route crossed by a
        // short); when neither fails alone, the later one.
        let (single, clashes): (Vec<serde_json::Value>, Vec<serde_json::Value>) = trial.violations.iter().cloned().partition(|v| routes_named(v, &ids_of).len() <= 1);
        let mut blamed = blame_routes(&single, &ids_of);
        let mut alone_trials: BTreeMap<usize, RouteTrial> = BTreeMap::new();
        let mut alone_ok: BTreeSet<usize> = BTreeSet::new();
        let in_clash: BTreeSet<usize> = clashes.iter().flat_map(|v| routes_named(v, &ids_of)).collect();
        for &k in in_clash.difference(&blamed.clone()) {
            let (alone_text, ids) = insert_routes(before, std::slice::from_ref(&kept[k]), lock)?;
            let alone = route_trial(cli_path, board, before, &alone_text, &ids).await?;
            if !alone.violations.is_empty() || nets_with_more_unconnected(&alone.baseline, &alone.report).contains(&kept[k].net) {
                blamed.insert(k);
                alone_trials.insert(k, alone);
            } else {
                alone_ok.insert(k);
            }
        }
        for v in &clashes {
            let named = routes_named(v, &ids_of);
            if !named.iter().any(|k| blamed.contains(k)) {
                if let Some(&later) = named.iter().max() {
                    blamed.insert(later);
                }
            }
        }
        for (k, route) in kept.iter().enumerate() {
            if blamed.contains(&k) || alone_ok.contains(&k) || !rose.contains(&route.net) {
                continue;
            }
            let (alone_text, ids) = insert_routes(before, std::slice::from_ref(route), lock)?;
            let alone = route_trial(cli_path, board, before, &alone_text, &ids).await?;
            if !alone.violations.is_empty() || nets_with_more_unconnected(&alone.baseline, &alone.report).contains(&route.net) {
                blamed.insert(k);
                alone_trials.insert(k, alone);
            }
        }
        if blamed.is_empty() {
            // Final check N8: nothing is blamed yet (the batch raised the
            // unconnected count of a net none of them routes, e.g. by
            // cutting a pour, or a clash resolved nowhere): each route not
            // already tried alone is trialled alone, and one that adds an
            // error or raises any net's unconnected count on its own is the
            // culprit.
            for (k, route) in kept.iter().enumerate() {
                if alone_ok.contains(&k) || alone_trials.contains_key(&k) {
                    continue;
                }
                let (alone_text, ids) = insert_routes(before, std::slice::from_ref(route), lock)?;
                let alone = route_trial(cli_path, board, before, &alone_text, &ids).await?;
                if !alone.violations.is_empty() || !nets_with_more_unconnected(&alone.baseline, &alone.report).is_empty() {
                    blamed.insert(k);
                    alone_trials.insert(k, alone);
                }
            }
        }
        if blamed.is_empty() {
            // Only their combination fails: refuse them all, as one.
            let nets: Vec<String> = kept.iter().map(|r| r.net.clone()).collect();
            refused.push((nets.join(" + "), trial));
            return Ok((Vec::new(), refused, None));
        }
        // A refused route takes its pair partner (and its own net's other
        // routes) with it: a half-routed pair fails its own skew rule.
        let groups = pair_groups(&kept.iter().map(|r| r.net.clone()).collect::<Vec<_>>(), intent.as_ref());
        let refused_groups: BTreeSet<usize> = blamed.iter().map(|k| groups[*k]).collect();
        let all_blamed: BTreeSet<usize> = (0..kept.len()).filter(|k| refused_groups.contains(&groups[*k])).collect();
        for &k in &all_blamed {
            let t = alone_trials.remove(&k).unwrap_or_else(|| only(&trial, &ids_of[k]));
            let name = if blamed.contains(&k) { kept[k].net.clone() } else { format!("{} (with its pair or net, refused together)", kept[k].net) };
            refused.push((name, t));
        }
        kept = kept.into_iter().enumerate().filter(|(k, _)| !all_blamed.contains(k)).map(|(_, r)| r).collect();
    }
    Ok((kept, refused, None))
}

/// The refused routes of an independent batch, for the response.
fn refused_routes_json(refused: &[(String, RouteTrial)]) -> serde_json::Value {
    json!(refused
        .iter()
        .map(|(net, trial)| {
            let first = trial.violations.first().or(trial.new_unconnected.first());
            json!({
                "net": net,
                "why": first.map(|v| format!("{} at ({}, {}) on {}", v["rule"].as_str().unwrap_or("unconnected"), v["at"]["x"], v["at"]["y"], v["layer"].as_str().unwrap_or("?"))).unwrap_or_else(|| "more unconnected items".to_string()),
                "violations": trial.violations,
                "new_unconnected": trial.new_unconnected,
            })
        })
        .collect::<Vec<_>>())
}

fn trial_refusal(trial: &RouteTrial, basis: &str) -> CallToolResult {
    let rules: BTreeMap<String, usize> = trial.violations.iter().fold(BTreeMap::new(), |mut m, v| {
        *m.entry(v["rule"].as_str().unwrap_or("?").to_string()).or_insert(0) += 1;
        m
    });
    let first = trial.violations.first().or(trial.new_unconnected.first());
    let where_ = first
        .map(|v| {
            let names: Vec<String> = v["items"].as_array().into_iter().flatten().map(|i| i["pad"].as_str().map(str::to_string).unwrap_or_else(|| format!("{} {}", i["kind"].as_str().unwrap_or("item"), i["net"].as_str().unwrap_or("")))).collect();
            format!(" First: {} at ({}, {}) on {} between {}.", v["rule"].as_str().unwrap_or("?"), v["at"]["x"], v["at"]["y"], v["layer"].as_str().unwrap_or("?"), names.join(" and "))
        })
        .unwrap_or_default();
    let rose = trial.nets_with_more_unconnected();
    let message = if trial.violations.is_empty() && !rose.is_empty() {
        format!(
            "route_path refused: the route leaves more unconnected items on {} than before (zones refilled; {} in all where there were {}).{where_} Nothing was committed (no undo entry).",
            rose.iter().cloned().collect::<Vec<_>>().join(", "),
            trial.unconnected_after.unwrap_or(0),
            trial.unconnected_before.unwrap_or(0)
        )
    } else if trial.violations.is_empty() {
        format!(
            "route_path refused: the route leaves {} unconnected items where there were {} (zones refilled).{where_} Nothing was committed (no undo entry).",
            trial.unconnected_after.unwrap_or(0),
            trial.unconnected_before.unwrap_or(0)
        )
    } else {
        format!(
            "route_path refused: the route adds DRC errors ({}).{where_} Nothing was committed (no undo entry); every finding is in violations with its position, layer and both items.",
            rules.iter().map(|(r, n)| format!("{n} {r}")).collect::<Vec<_>>().join(", ")
        )
    };
    let mut body = json!({
        "message": message,
        "error": ToolErrorKind::HandlerError { reason: message.clone() },
        "basis": basis,
        "drc_trial": trial.json(),
        "violations": trial.violations,
        "undo": "nothing was committed: no undo entry",
    });
    if !trial.new_unconnected.is_empty() {
        body["new_unconnected"] = json!(trial.new_unconnected);
    }
    CallToolResult::error(body.to_string())
}

enum RouteOutcome {
    Refused(RouteTrial),
    /// Pass 33: every route of an independent batch was refused.
    BatchRefused(Vec<(String, RouteTrial)>),
    /// Pass 33: part of an independent batch went in (or would, dry run).
    Partial(Box<RouteOutcome>, Vec<(String, RouteTrial)>),
    DryRun(Vec<serde_json::Value>, RouteTrial),
    Committed(Vec<serde_json::Value>, Option<GateEvidence>, Option<serde_json::Value>),
    /// Review F-COMMIT1 / C-M1: the routes were committed in KiCad, then a
    /// later step (count check, gate read-back or DRC, rollback) failed.
    /// Never a refusal, never the saved-file fallback.
    FailedAfterCommit(konnect_ipc::AfterCommitFailure),
}

async fn handle_route_path(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    use konnect_ipc::gen::kiapi::common::types::LockedState;
    let board = get_path(args, "board")?;
    // `routes` routes several nets in one undo step and one DRC gate — a
    // differential pair must go in together, or the half-routed pair fails
    // its own skew rule. Without it, the call is one route.
    let raw: Vec<serde_json::Value> = match args["routes"].as_array() {
        Some(routes) if !routes.is_empty() => routes.clone(),
        _ => vec![args.clone()],
    };
    let mut specs = Vec::new();
    for spec in &raw {
        match route_spec(spec, args["width"].as_f64()) {
            Ok(s) => specs.push(s),
            Err(e) => return Ok(e),
        }
    }
    let lock = args["lock"].as_bool().unwrap_or(false);
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let independent = args["independent"].as_bool().unwrap_or(false);
    let source = match crate::tools::board_source::BoardSource::from_args(args) {
        Ok(source) => source,
        Err(refusal) => return Ok(refusal),
    };
    let drc_gate = args["drc_gate"].as_bool().unwrap_or(true) || dry_run;
    // Review F-INT1: an independent batch is judged by the design intent's
    // checks as well; an intent file that cannot be used refuses it before
    // any trial (a single route's gate does not read the intent).
    if drc_gate && independent && specs.len() > 1 {
        if let Err(refusal) = crate::tools::design_intent::intent_or_refusal(&board, "route_path") {
            return Ok(crate::tools::commit_outcome::with_outcome(invalid_specctra_argument("board", &refusal), konnect_ipc::CommitOutcome::NotCommitted));
        }
    }
    let cli_path = ctx.config.kicad_cli.clone();
    let board_for_gate = board.canonicalize().unwrap_or_else(|_| board.clone());
    if source != crate::tools::board_source::BoardSource::Saved {
        let classes = netclass_fanout_options(&board);
        let runtime = tokio::runtime::Handle::current();
        let specs_live = std::mem::take(&mut specs);
        let (board_live, cli_live) = (board_for_gate.clone(), cli_path.clone());
        let bound = with_bound_board_ipc_classified(ctx, &board, move |client, document| -> anyhow::Result<RouteOutcome> {
            let before = client.save_document_to_string_in(document.clone())?;
            let mut pads_of = |reference: &str| -> anyhow::Result<Vec<RoutePad>> {
                let pads = client.get_footprint_pads_in(document.clone(), reference)?.with_context(|| format!("no footprint '{reference}' on the board"))?;
                Ok(pads.into_iter().map(|p| RoutePad { number: p.number.clone(), x: p.x, y: p.y, net: p.net.clone(), smd: p.pad_type.as_deref() == Some("smd"), layers: p.layers.clone() }).collect())
            };
            let mut routes = resolve_routes(&specs_live, &mut pads_of, &classes)?;
            let mut refused_batch = Vec::new();
            let trial = if drc_gate && independent && routes.len() > 1 {
                let (kept, refused, trial) = runtime.block_on(select_independent(&cli_live, &board_live, &before, routes, lock))?;
                routes = kept;
                refused_batch = refused;
                match trial {
                    Some(trial) => Some(trial),
                    None => return Ok(RouteOutcome::BatchRefused(refused_batch)),
                }
            } else if drc_gate {
                let (candidate, created) = insert_routes(&before, &routes, lock)?;
                let trial = runtime.block_on(route_trial(&cli_live, &board_live, &before, &candidate, &created))?;
                if !trial.passes() {
                    return Ok(RouteOutcome::Refused(trial));
                }
                Some(trial)
            } else {
                None
            };
            let summary = route_summary(&routes);
            let wrap = |o: RouteOutcome| if refused_batch.is_empty() { o } else { RouteOutcome::Partial(Box::new(o), refused_batch.clone()) };
            if dry_run {
                return Ok(wrap(RouteOutcome::DryRun(summary, trial.expect("a dry run always runs the trial"))));
            }
            let locked = if lock { LockedState::LsLocked } else { LockedState::LsUnlocked } as i32;
            let mut items = Vec::new();
            for route in &routes {
                let code = client.resolve_net_code_in(document.clone(), &route.net)?;
                for (layer, w, a, b) in &route.segments {
                    let mut track = konnect_ipc::builders::build_track(&route.net, code, layer, *w, a.0, a.1, b.0, b.1);
                    track.locked = locked;
                    items.push(konnect_ipc::builders::pack_any(&track, "kiapi.board.types.Track"));
                }
                for via in &route.vias {
                    let (start, end, kind) = via_span(&via.start, &via.end, via.kind.as_deref()).map_err(|e| anyhow::anyhow!(e))?;
                    let mut v = konnect_ipc::builders::build_via_span(&route.net, code, via.x, via.y, via.drill, via.size, start, end, kind);
                    v.locked = locked;
                    items.push(konnect_ipc::builders::pack_any(&v, "kiapi.board.types.Via"));
                }
            }
            let trial_json = trial.as_ref().map(RouteTrial::json);
            if let Some(trial) = trial {
                return Ok(match gated_commit_with_baseline(client, document, &before, "Route path", items, &board_live, &cli_live, &runtime, Some(trial.baseline))? {
                    Ok(evidence) => wrap(RouteOutcome::Committed(summary, Some(evidence), trial_json)),
                    Err(after) => RouteOutcome::FailedAfterCommit(after),
                });
            }
            let expected = items.len();
            let created = client.run_commit("Route path", |client| client.create_items_in_returning(document.clone(), items))?;
            // Review F-COMMIT1: the created items are on the board.
            if created.len() != expected {
                return Ok(RouteOutcome::FailedAfterCommit(konnect_ipc::AfterCommitFailure::new(
                    "count_check",
                    format!("KiCad created {} of {} route items", created.len(), expected),
                )));
            }
            Ok(wrap(RouteOutcome::Committed(summary, None, None)))
        })
        .await?;
        match bound {
            Ok(BoardBinding::Bound(outcome)) => return Ok(route_outcome_result(outcome, lock, "live")),
            // KiCad holds no editor for this board, or none is reachable:
            // the saved file is the board (Pass 31, board run #14).
            Ok(BoardBinding::Unserved { .. }) | Err(konnect_ipc::IpcFailure::Unreachable(_)) => {}
            Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => {}
            Err(konnect_ipc::IpcFailure::Target { error, .. }) => return Ok(crate::tools::ipc_target_error_result(&error)),
            Err(failure) => return Ok(crate::tools::commit_outcome::live_failure_reply("route_path", "refused", &failure)),
        }
        if source == crate::tools::board_source::BoardSource::Live {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason: "the board is not open in a reachable KiCad".into() },
                "route_path refused: board_source 'live' needs the board open in a reachable KiCad; it is not",
            ));
        }
        // The live closure took the specs; parse them again for the file.
        for spec in &raw {
            match route_spec(spec, args["width"].as_f64()) {
                Ok(s) => specs.push(s),
                Err(e) => return Ok(e),
            }
        }
    }
    route_path_offline(ctx, &board, &board_for_gate, &specs, lock, dry_run, drc_gate, independent).await
}

/// route_path against the saved file (Pass 31, board run #14): a dry run
/// whenever KiCad does not hold the board (or board_source 'saved'); a write
/// only when no KiCad holds it (no editor lock), after a checkpoint and the
/// same DRC trial, and only if the file is unchanged since it was read.
#[allow(clippy::too_many_arguments)]
async fn route_path_offline(
    ctx: &ToolContext,
    board: &Path,
    file: &Path,
    specs: &[RouteSpec],
    lock: bool,
    dry_run: bool,
    drc_gate: bool,
    independent: bool,
) -> anyhow::Result<CallToolResult> {
    let text = match konnect_sexp::writer::read_consistent(file) {
        Ok(text) => text,
        Err(e) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::FileNotFound { path: file.display().to_string() },
                format!("route_path: the board file {} cannot be read ({e})", file.display()),
            ))
        }
    };
    // Review M4 / user decision 6: a write to the saved file always runs
    // the DRC trial (kicad-cli parses and checks the board before it lands).
    if !dry_run && !drc_gate {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: "drc_gate".into(), reason: "a write to the saved board file always runs the DRC trial".into() },
            "route_path refused: drc_gate false is not allowed when writing the saved board file (KiCad does not hold it); omit drc_gate, or use dry_run",
        ));
    }
    // A write KiCad already holds (or is starting with) is refused before
    // the DRC trial, which can take tens of seconds.
    let held = if dry_run { None } else { crate::tools::pcb_board::saved_file_hold(ctx, file, "route").await? };
    if let Some(hold) = held {
        return Ok(saved_file_held_refusal("route_path", file, hold));
    }
    let tree = konnect_sexp::parse_sexp(&text).context("parse the saved board")?;
    let pads = crate::tools::fanout::copper_pads(&tree);
    let mut pads_of = |reference: &str| -> anyhow::Result<Vec<RoutePad>> {
        let mine: Vec<RoutePad> = pads
            .iter()
            .filter(|p| p.reference == reference)
            .map(|p| RoutePad {
                number: p.number.clone(),
                x: p.center.0,
                y: p.center.1,
                net: p.net.clone().unwrap_or_default(),
                smd: p.smd,
                layers: if p.smd { vec![p.layer.to_string()] } else { vec!["*.Cu".to_string()] },
            })
            .collect();
        if mine.is_empty() {
            anyhow::bail!("no footprint '{reference}' with copper pads on the board");
        }
        Ok(mine)
    };
    let classes = netclass_fanout_options(board);
    let routes = match resolve_routes(specs, &mut pads_of, &classes) {
        Ok(routes) => routes,
        Err(e) => {
            return Ok(CallToolResult::error_kind(ToolErrorKind::HandlerError { reason: format!("{e:#}") }, format!("route_path refused: {e:#}")))
        }
    };
    let mut routes = routes;
    let mut refused_batch = Vec::new();
    let mut batch_trial = None;
    if drc_gate && independent && routes.len() > 1 {
        let (kept, refused, trial) = select_independent(&ctx.config.kicad_cli, file, &text, routes, lock).await?;
        if trial.is_none() {
            return Ok(route_outcome_result(RouteOutcome::BatchRefused(refused), lock, "saved_file"));
        }
        routes = kept;
        refused_batch = refused;
        batch_trial = trial;
    }
    let wrap = |o: RouteOutcome| if refused_batch.is_empty() { o } else { RouteOutcome::Partial(Box::new(o), refused_batch.clone()) };
    let summary = route_summary(&routes);
    let (candidate, created) = insert_routes(&text, &routes, lock)?;
    let trial = match batch_trial {
        Some(t) => Some(t),
        None if drc_gate => Some(route_trial(&ctx.config.kicad_cli, file, &text, &candidate, &created).await?),
        None => None,
    };
    if let Some(trial) = &trial {
        if !trial.passes() {
            return Ok(trial_refusal(trial, "saved_file"));
        }
    }
    if dry_run {
        return Ok(route_outcome_result(wrap(RouteOutcome::DryRun(summary, trial.expect("a dry run always runs the trial"))), lock, "saved_file"));
    }
    // Final check N6: the race guard again right before the write, as
    // tidy_routes does: KiCad may have started with this board during the
    // trial (the live check measured 16 s for one batch trial).
    if let Some(hold) = crate::tools::pcb_board::saved_file_hold(ctx, file, "route").await? {
        return Ok(saved_file_held_refusal("route_path", file, hold));
    }
    let checkpoint = crate::tools::board_history::write_checkpoint(board, &text, "before-route-path", "saved file")?;
    match konnect_sexp::writer::write_atomic_if_unchanged(file, &text, &candidate) {
        Ok(()) => {}
        Err(konnect_sexp::SexpError::Conflict { .. }) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::Conflict { paths: vec![file.display().to_string()] },
                "route_path refused: the board file changed while the route was checked; nothing was written",
            ))
        }
        Err(e) => return Err(e.into()),
    }
    let mut result = route_outcome_result(wrap(RouteOutcome::Committed(summary, None, trial.as_ref().map(RouteTrial::json))), lock, "saved_file");
    if let Some(crate::mcp::protocol::ToolContent::Text { text }) = result.content.first_mut() {
        if let Ok(mut body) = serde_json::from_str::<serde_json::Value>(text) {
            body["written"] = json!(file);
            body["checkpoint_before"] = json!(checkpoint);
            body["undo"] = json!(format!("written to the saved file (KiCad does not hold it): restore_checkpoint '{checkpoint}' puts the file back"));
            body["next_step"] = json!("the saved board file holds the route; open it in KiCad, or keep working offline");
            // Review C-L5: the gate refilled a copy; the written file keeps
            // the zone fills from before the route.
            body["zones_stale"] = json!(true);
            body["zones_note"] = json!("the written file's zone fills are from before this route (the DRC gate refilled a copy): refill the zones (refill_zones with KiCad open, or a DRC run with refill) before exporting");
            *text = body.to_string();
        }
    }
    Ok(result)
}

/// Review L3: a saved-file write refused because KiCad holds the board (or
/// its lock is there) names the live path, not "no IPC path".
/// Pass 33 (P31 final check N2): the remedy follows the check that fired.
/// KiCad answering over IPC that it holds the board is the usual case (its
/// editor lock is always there then): drop `board_source: "saved"`.
pub(crate) fn saved_file_held_refusal(tool: &str, file: &Path, hold: crate::tools::pcb_board::SavedFileHold) -> CallToolResult {
    use crate::tools::pcb_board::SavedFileHold;
    let message = match hold {
        SavedFileHold::KiCad => format!("{tool} refused: KiCad holds this board (it answered over IPC), so the saved file is not written; call {tool} again without board_source 'saved' (or with 'live') to work on KiCad's board live"),
        SavedFileHold::LockOnly => format!("{tool} refused: KiCad's editor lock for this board is present but no KiCad answered over IPC, so the saved file is not written. If KiCad is still starting, retry once it answers ({tool} then works on KiCad's board live); if no KiCad runs, the lock is left from a crash: delete it and retry"),
        SavedFileHold::Other(result) => return result,
    };
    CallToolResult::error_kind(ToolErrorKind::Conflict { paths: vec![file.display().to_string()] }, message)
}

fn route_outcome_result(outcome: RouteOutcome, lock: bool, basis: &str) -> CallToolResult {
    let (summary, mut body) = match outcome {
        RouteOutcome::Refused(trial) => return trial_refusal(&trial, basis),
        RouteOutcome::FailedAfterCommit(after) => {
            return crate::tools::commit_outcome::after_commit_reply("route_path", "one KiCad undo step ('Route path')", &after, json!({"basis": basis}))
        }
        RouteOutcome::BatchRefused(refused) => {
            let message = format!(
                "route_path refused every route of the independent batch ({}): each adds a DRC error or an unconnected item, located in refused_routes. Nothing was committed (no undo entry).",
                refused.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
            );
            return CallToolResult::error(json!({"message": message, "error": ToolErrorKind::HandlerError { reason: message.clone() }, "basis": basis, "refused_routes": refused_routes_json(&refused), "undo": "nothing was committed: no undo entry"}).to_string());
        }
        RouteOutcome::Partial(inner, refused) => {
            let mut result = route_outcome_result(*inner, lock, basis);
            if let Some(crate::mcp::protocol::ToolContent::Text { text }) = result.content.first_mut() {
                if let Ok(mut body) = serde_json::from_str::<serde_json::Value>(text) {
                    body["refused_routes"] = refused_routes_json(&refused);
                    body["partial"] = json!(format!("{} route(s) of the independent batch were refused and left out (refused_routes, each with its located violations); the others went through the gate together", refused.len()));
                    *text = body.to_string();
                }
            }
            return result;
        }
        RouteOutcome::DryRun(summary, trial) => (
            summary.clone(),
            json!({
                "dry_run": true,
                "basis": basis,
                "would_commit": trial.passes(),
                "drc_trial": trial.json(),
                "routes": summary,
                "locked": lock,
                "undo": "nothing changed",
                "next_step": if basis == "saved_file" { "call again with dry_run false: with KiCad closed the route is written to the saved file (checkpointed); with KiCad open, committed live" } else { "call again with dry_run false to commit" },
            }),
        ),
        RouteOutcome::Committed(summary, gate, trial) => (
            summary.clone(),
            json!({
                "basis": basis,
                "drc_gate": gate,
                "drc_trial": trial,
                "routes": summary,
                "locked": lock,
                "undo": "one KiCad undo step ('Route path')",
                "next_step": if gate.is_some() || trial.is_some() { "KiCad DRC found no new errors" } else { "run_drc to check clearances" }
            }),
        ),
    };
    // One route keeps the flat fields callers already read.
    if summary.len() == 1 {
        for key in ["net", "segments", "vias", "routed_length_mm"] {
            body[key] = summary[0][key].clone();
        }
    }
    CallToolResult::json(&body)
}

async fn handle_add_via(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let net_name = match require_str(args, "net_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let x = match require_f64(args, "x") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y = match require_f64(args, "y") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let drill = args["drill"].as_f64().unwrap_or(0.4);
    let pad_size = args["pad_size"].as_f64().unwrap_or(0.8);
    let start_layer = args["start_layer"].as_str().unwrap_or("F.Cu").to_string();
    let end_layer = args["end_layer"].as_str().unwrap_or("B.Cu").to_string();
    let (start, end, via_type) =
        match via_span(&start_layer, &end_layer, args["via_type"].as_str()) {
            Ok(span) => span,
            Err(reason) => {
                return Ok(CallToolResult::error_kind(
                    ToolErrorKind::InvalidArgument {
                        field: "via_type".to_string(),
                        reason: reason.clone(),
                    },
                    reason,
                ))
            }
        };

    let net_ipc = net_name.clone();
    ipc!(ctx, args, |c| c.add_via_span(
        &net_ipc, x, y, drill, pad_size, start, end, via_type
    ));
    Ok(CallToolResult::json(&json!({
        "net": net_name, "x": x, "y": y, "drill": drill, "pad_size": pad_size,
        "start_layer": start_layer, "end_layer": end_layer,
        "via_type": via_type.as_str_name()
    })))
}

/// Resolve and check a via span. Blind touches exactly one outer layer,
/// buried none, through both; a micro via must touch an outer layer. A type
/// that contradicts the span is refused rather than sent, because KiCad would
/// store a via whose type and layers disagree.
pub(crate) fn via_span(
    start: &str,
    end: &str,
    requested: Option<&str>,
) -> Result<
    (
        konnect_ipc::gen::kiapi::board::types::BoardLayer,
        konnect_ipc::gen::kiapi::board::types::BoardLayer,
        konnect_ipc::gen::kiapi::board::types::ViaType,
    ),
    String,
> {
    use konnect_ipc::gen::kiapi::board::types::ViaType;
    for name in [start, end] {
        if !konnect_sexp::layers::is_copper_name(name) {
            return Err(format!("'{name}' is not a copper layer"));
        }
    }
    if start == end {
        return Err("start_layer and end_layer must differ".to_string());
    }
    let layer = |name: &str| {
        konnect_ipc::builders::try_layer_from_name(name).map_err(|error| error.to_string())
    };
    let outer = |name: &str| name == "F.Cu" || name == "B.Cu";
    let span_type = match (outer(start), outer(end)) {
        (true, true) => ViaType::VtThrough,
        (false, false) => ViaType::VtBuried,
        _ => ViaType::VtBlind,
    };
    let via_type = match requested {
        None => span_type,
        Some("micro") if span_type == ViaType::VtBlind => ViaType::VtMicro,
        Some("through") if span_type == ViaType::VtThrough => span_type,
        Some("blind") if span_type == ViaType::VtBlind => span_type,
        Some("buried") if span_type == ViaType::VtBuried => span_type,
        Some(other) => {
            return Err(format!(
                "via_type '{other}' does not match a {start} → {end} span (that span is {})",
                span_type.as_str_name()
            ))
        }
    };
    Ok((layer(start)?, layer(end)?, via_type))
}

#[cfg(test)]
mod via_span_tests {
    use super::via_span;
    use konnect_ipc::gen::kiapi::board::types::{BoardLayer, ViaType};

    #[test]
    fn spans_infer_their_type() {
        assert_eq!(
            via_span("F.Cu", "B.Cu", None).unwrap(),
            (BoardLayer::BlFCu, BoardLayer::BlBCu, ViaType::VtThrough)
        );
        assert_eq!(via_span("F.Cu", "In1.Cu", None).unwrap().2, ViaType::VtBlind);
        assert_eq!(via_span("In1.Cu", "In2.Cu", None).unwrap().2, ViaType::VtBuried);
        assert_eq!(via_span("B.Cu", "In2.Cu", Some("micro")).unwrap().2, ViaType::VtMicro);
    }

    #[test]
    fn contradictions_are_refused() {
        assert!(via_span("F.Cu", "B.Cu", Some("blind")).is_err());
        assert!(via_span("In1.Cu", "In2.Cu", Some("micro")).is_err());
        assert!(via_span("F.Cu", "F.Cu", None).is_err());
        assert!(via_span("F.Cu", "F.SilkS", None).is_err());
    }
}

fn extension_is(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

fn invalid_specctra_argument(name: &str, reason: &str) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::InvalidArgument {
            field: name.to_string(),
            reason: reason.to_string(),
        },
        format!("Invalid '{name}': {reason}"),
    )
}

async fn read_specctra_inputs(
    args: &serde_json::Value,
) -> anyhow::Result<Result<(std::path::PathBuf, String, String), CallToolResult>> {
    let ses_path = get_path(args, "ses_path")?;
    let manifest_path = get_path(args, "manifest_path")?;
    if !extension_is(&ses_path, "ses") {
        return Ok(Err(invalid_specctra_argument(
            "ses_path",
            "must have the .ses extension",
        )));
    }
    if !manifest_path.is_file() {
        return Ok(Err(invalid_specctra_argument(
            "manifest_path",
            "must name an existing reverse-manifest JSON file",
        )));
    }
    let ses_source = tokio::fs::read_to_string(&ses_path).await?;
    let manifest_source = tokio::fs::read_to_string(&manifest_path).await?;
    Ok(Ok((ses_path, ses_source, manifest_source)))
}

async fn handle_plan_specctra_ses_import(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    if !extension_is(&board, "kicad_pcb") {
        return Ok(invalid_specctra_argument(
            "board",
            "must have the .kicad_pcb extension",
        ));
    }
    let net_filter = match ses_net_filter(args) {
        Ok(filter) => filter,
        Err(refusal) => return Ok(refusal),
    };
    let (_ses_path, ses_source, manifest_source) = match read_specctra_inputs(args).await? {
        Ok(inputs) => inputs,
        Err(error) => return Ok(error),
    };
    let board = board
        .canonicalize()
        .with_context(|| format!("resolve board {}", board.display()))?;
    let board_for_ipc = board.clone();
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let before = client.save_document_to_string_in(document.clone())?;
        let mut plan = crate::specctra_ses::parse_import_plan(
            &board_for_ipc,
            &before,
            &manifest_source,
            &ses_source,
        )?;
        // Pass 37 fix F4: only the job's nets are imported.
        let replayed = crate::tools::route_log::since_replay(crate::tools::route_log::read(&board_for_ipc), &crate::tools::route_log::sha256_hex(&before)).1;
        plan.restrict_to_job(&before, net_filter.as_ref(), &replayed)?;
        if let Some(filter) = &net_filter {
            plan.retain_nets(filter)?;
        }
        let after = client.save_document_to_string_in(document)?;
        if before != after {
            anyhow::bail!("KiCad board changed while the SES import was planned; retry from a stable editor revision");
        }
        Ok(plan)
    })
    .await?;
    match result {
        Ok(plan) => Ok(CallToolResult::json(&json!({
            "success": true,
            "method": "strict_dry_run",
            "board": board,
            "source_sha256": plan.source_sha256,
            "session_id": plan.session_id,
            "track_count": plan.tracks.len(),
            "arc_count": plan.arcs.len(),
            "via_count": plan.vias.len(),
            "preserved_locked_routing": {
                "tracks": plan.locked_track_count,
                "vias": plan.locked_via_count,
                "all_existing_fixed": plan.existing_routing_fixed
            },
            "routing_group": plan.routing_group,
            "outside_job": plan.outside_job,
            "warning": (plan.tracks.is_empty() && plan.arcs.is_empty() && plan.vias.is_empty())
                .then_some("The session has no routes (for the requested nets): the router routed nothing. apply_specctra_ses with accept 'per_net' reports each net as no_routes; 'all' refuses it."),
            "nets": plan.per_net().into_iter().map(|mut routes| {
                routes.length_mm = (routes.length_mm * 1000.0).round() / 1000.0;
                routes
            }).collect::<Vec<_>>(),
            "tracks": plan.tracks,
            "arcs": plan.arcs,
            "vias": plan.vias,
            "mutated": false
        }))),
        Err(failure) => {
            let reason = failure.message().to_string();
            Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError {
                    reason: reason.clone(),
                },
                format!("Specctra SES import refused: {reason}"),
            ))
        }
    }
}

/// How `apply_specctra_ses` decides what to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accept {
    /// Every route or none (the original behaviour).
    All,
    /// Each net on its own evidence: kept when it adds no DRC error and joins
    /// something; the rest are left out and reported.
    PerNet,
}

/// Rounds of "import, check, drop the failing nets" before giving up. Each
/// round costs one DRC; nets interacting so that dropping one exposes an error
/// in another are rare.
const MAX_IMPORT_ROUNDS: usize = 4;

/// Trial DRCs bisection may spend isolating a fault no net can be blamed
/// for. Two per halving find one culprit among n units in about 2·log₂ n;
/// when many units bring the fault (routes on an outer pour each starving a
/// thermal) it needs up to 2·n, so the budget is 2·n + 8, capped here.
const MAX_BISECTION_TRIALS: usize = 64;

fn bisection_budget(units: usize) -> usize {
    (2 * units + 8).min(MAX_BISECTION_TRIALS)
}

/// One net's result in an SES import.
/// Pass 32 review M2 (unit-tested in Pass 34, review L-c5): the nets an
/// import event records as still open: every net with unconnected items
/// after it, and every job net KiCad still reports open (a rejected net, a
/// net the router gave no route), sorted.
/// The import reply's next step. `still_open`: every job net still open
/// (`import_still_open`, what the route log records), so the reply never
/// says less than `check_routability` will read (Pass 35).
fn import_next_step(created_count: usize, still_open: &[String], refill_zones: bool) -> String {
    if created_count == 0 {
        "Nothing was imported; see nets[].reason. Call check_routability for what to do next (it reads this import from the route log).".to_string()
    } else if !still_open.is_empty() {
        format!(
            "{} net(s) are still open ({}{}): call check_routability for what to do next (it reads this round from the route log){}.",
            still_open.len(),
            still_open.iter().take(8).map(String::as_str).collect::<Vec<_>>().join(", "),
            if still_open.len() > 8 { ", …" } else { "" },
            if refill_zones { "; then refill_zones and save" } else { "; then save" }
        )
    } else if refill_zones {
        "The live board's zones were not refilled; call refill_zones, then save.".to_string()
    } else {
        "Save the board.".to_string()
    }
}

fn import_still_open(nets: &[NetOutcome], unconnected_by_net: &BTreeMap<String, usize>, job_nets: &BTreeSet<String>) -> Vec<String> {
    nets.iter()
        .filter(|o| o.unconnected_after.unwrap_or(0) > 0)
        .map(|o| o.net.clone())
        .chain(unconnected_by_net.iter().filter(|(n, c)| **c > 0 && job_nets.contains(*n)).map(|(n, _)| n.clone()))
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod import_reply_tests {
    use super::*;

    /// Pass 35 review L5 (MUT_IMPORT_SEED0, MUT_IMPORT_GROUP): the import
    /// event apply_specctra_ses logs carries the job's seed and scope from
    /// its manifest, and keeps the evidence's fields.
    #[test]
    fn the_import_event_carries_the_jobs_seed_and_scope() {
        use crate::tools::route_log::Event;
        let base = || Event { nets: vec!["/A".into()], open_nets: vec!["/B".into()], before_sha256: Some("S".into()), board_sha256: Some("T".into()), ..Event::default() };
        let cases = [
            (r#"{"schema": 1, "order_seed": 3, "routing_group": ["/A", "/B"]}"#, 3, "group"),
            (r#"{"schema": 1, "order_seed": 5}"#, 5, "board"),
            (r#"{"schema": 1, "routing_group": ["/A"]}"#, 0, "group"),
            (r#"{"schema": 1}"#, 0, "board"),
        ];
        for (manifest, seed, scope) in cases {
            let e = import_event(job_sample(manifest), base());
            assert_eq!((e.kind.as_str(), e.order_seed, e.job.as_deref()), ("import", Some(seed), Some(scope)), "{manifest}");
            assert_eq!((e.nets, e.open_nets, e.before_sha256, e.board_sha256), (vec!["/A".to_string()], vec!["/B".to_string()], Some("S".to_string()), Some("T".to_string())));
        }
    }

    fn row(net: &str, after: usize) -> NetOutcome {
        NetOutcome { net: net.into(), status: "imported", reason: None, tracks: 1, arcs: 0, vias: 0, session_length_mm: 1.0, unconnected_before: Some(1), unconnected_after: Some(after), complete: Some(after == 0), decided_by: None, new_drc_errors: Vec::new(), board_length_mm: None, board_vias: None }
    }

    /// Pass 35, eth board run 2026-12-03 (seed 0): the session had no wire
    /// for /PROBE_RST and /PROBE_SWDIO, so no row named them; the reply said
    /// only "refill zones" while the route log recorded both open. The reply
    /// now names every job net still open, as the route log does; a net
    /// outside the job (not routed by it) is not named.
    #[test]
    fn the_import_reply_names_job_nets_the_session_had_no_wire_for() {
        let rows = vec![row("/A", 0), row("/B", 1)];
        let unconnected: BTreeMap<String, usize> = [("/PROBE_RST", 1), ("/PROBE_SWDIO", 1), ("/OUTSIDE", 2), ("/A", 0)].into_iter().map(|(n, c)| (n.to_string(), c)).collect();
        let job: BTreeSet<String> = ["/A", "/B", "/PROBE_RST", "/PROBE_SWDIO"].into_iter().map(str::to_string).collect();
        let open = import_still_open(&rows, &unconnected, &job);
        assert_eq!(open, vec!["/B", "/PROBE_RST", "/PROBE_SWDIO"]);
        let text = import_next_step(4, &open, true);
        assert!(text.starts_with("3 net(s) are still open (/B, /PROBE_RST, /PROBE_SWDIO)"), "{text}");
        assert!(text.contains("refill_zones and save"));
        assert_eq!(import_next_step(4, &[], true), "The live board's zones were not refilled; call refill_zones, then save.");
        assert_eq!(import_next_step(4, &[], false), "Save the board.");
        assert!(import_next_step(0, &open, true).starts_with("Nothing was imported"));
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct NetOutcome {
    net: String,
    /// `imported`, `rejected`, or `no_routes` (the session has nothing for it).
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    tracks: usize,
    arcs: usize,
    vias: usize,
    /// Length of the session's tracks and arcs for the net (imported or
    /// not), mm.
    session_length_mm: f64,
    /// KiCad's unconnected items on the net before the import and after it
    /// (for a rejected net: with its routes, in the round that rejected it).
    unconnected_before: Option<usize>,
    unconnected_after: Option<usize>,
    /// No unconnected item left on the net, judged by KiCad's DRC of the
    /// board, never by the router's log.
    complete: Option<bool>,
    /// For a rejected net: `judged` (its own evidence), `group` (its pair or
    /// skew group failed) or `bisection`.
    #[serde(skip_serializing_if = "Option::is_none")]
    decided_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    new_drc_errors: Vec<crate::tools::route_verdict::ErrorBrief>,
    /// All copper of the net on the board after the import.
    #[serde(skip_serializing_if = "Option::is_none")]
    board_length_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    board_vias: Option<usize>,
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[derive(Debug)]
struct ApplyEvidence {
    source_sha256: String,
    session_id: String,
    track_count: usize,
    arc_count: usize,
    via_count: usize,
    created_count: usize,
    preserved_locked_track_count: usize,
    preserved_locked_via_count: usize,
    existing_routing_fixed: bool,
    drc_errors: usize,
    drc_warnings: usize,
    baseline_drc_errors: usize,
    unconnected_items: usize,
    schematic_parity_violations: usize,
    refill_zones: bool,
    nets: Vec<NetOutcome>,
    /// Every net still open on the board after the import, from KiCad's DRC.
    unconnected_by_net: BTreeMap<String, usize>,
    /// Pass 32 review M2: the job's nets (the DSN manifest's), for the route
    /// log's "job nets still open" (also those the router gave no route).
    job_nets: BTreeSet<String>,
    rounds: usize,
    trials: usize,
    undo: crate::tools::route_verdict::UndoPlan,
    groups: Vec<serde_json::Value>,
    /// The board's hash after the import, for the route log (re-review R2).
    board_after_sha256: Option<String>,
    /// Pass 33 (P32 L-a): the board's hash before the import, so a restore
    /// to it reads as the pre-import stage again.
    board_before_sha256: Option<String>,
    /// Pass 31 (#18): jogs, acute joints and back-tracks of the imported nets.
    routing_quality: serde_json::Value,
    /// The checkpoint of the board before the import, when it changed it.
    checkpoint: Option<String>,
    /// Session wires dropped as pad snaps (shorter than 10 µm, or no width).
    degenerate_wires_dropped: usize,
    /// Pass 37 fix F4: session items outside the job (never imported).
    outside_job: crate::specctra_ses::OutsideJob,
    /// Pass 34 final check N1: per rung offered since the previous import,
    /// its basis on the board the import left (`ladder::import_end_bases`).
    rung_end_bases: BTreeMap<String, String>,
    /// Re-check RN1: per known rung, its basis less the step's rip-set
    /// copper on the board before the import (`ladder::import_before_bases`).
    rung_before_bases: BTreeMap<String, String>,
    /// Re-check 2 (RN3): the step's rip nets' copper items before the import.
    rip_copper: BTreeMap<String, Vec<String>>,
    /// Pass 35 review M2: per rung offered since the previous import, the
    /// rest of its job on the board before the import.
    rung_rest_bases: BTreeMap<String, String>,
}

/// DRC of `source` with the project's own rules: KiCad reads the
/// `.kicad_pro` and `.kicad_dru` beside a board, so a bare copy elsewhere is
/// checked against defaults. Returns the report and the JSON KiCad wrote.
pub(crate) async fn drc_with_project_rules(
    cli_path: &str,
    board: &Path,
    source: &str,
    refill_zones: bool,
) -> anyhow::Result<(cli::DrcReport, String)> {
    let dir = tempfile::tempdir().context("create DRC directory")?;
    let stem = board.file_stem().context("board has no file name")?;
    let copy = dir.path().join(stem).with_extension("kicad_pcb");
    let dru = board.with_extension("kicad_dru");
    let rules = if dru.is_file() { Some(std::fs::read_to_string(&dru).with_context(|| format!("read {} for DRC", dru.display()))?) } else { None };
    let project = board.with_extension("kicad_pro");
    let project_text = if project.is_file() {
        let text = std::fs::read_to_string(&project).with_context(|| format!("read {} for DRC", project.display()))?;
        Some(project_for_drc(&text))
    } else {
        None
    };
    // Pass 33 (board run N10): the same input gives the same report, so a
    // DRC already run on exactly this board text, rules, project, kicad-cli
    // and refill flag is not run again. route_path's gate DRC of KiCad's
    // board after one commit is the next call's trial baseline.
    let key = drc_cache_key(cli_path, &stem.to_string_lossy(), source, rules.as_deref(), project_text.as_deref(), refill_zones);
    if let Some(hit) = drc_cache_get(&key) {
        return Ok(hit);
    }
    std::fs::write(&copy, source).context("write board for DRC")?;
    if let Some(rules) = &rules {
        std::fs::write(copy.with_extension("kicad_dru"), rules).with_context(|| format!("copy {} for DRC", dru.display()))?;
    }
    if let Some(text) = &project_text {
        std::fs::write(copy.with_extension("kicad_pro"), text).context("write project for DRC")?;
    }
    let mut report = cli::run_drc(cli_path, &copy, refill_zones).await?;
    // KiCad merges the nets of touching copper when one item reaches no pad,
    // and then reports no short.
    if let Ok(tree) = konnect_sexp::parse_sexp(source) {
        report.violations.extend(crate::tools::hidden_shorts::hidden_shorts(&tree, &report));
    }
    // `run_drc` deletes KiCad's own JSON once it has parsed it (the file this
    // used to read, so `apply_specctra_ses` wrote an empty `.drc.json`); the
    // parsed report is what is kept.
    let json = serde_json::to_string_pretty(&report).context("serialize DRC report")?;
    drc_cache_put(key, (report.clone(), json.clone()));
    Ok((report, json))
}

/// Pass 33: DRC reports kept in this process, newest last.
const DRC_CACHE_SIZE: usize = 16;
type DrcCache = std::collections::VecDeque<(String, (cli::DrcReport, String))>;
static DRC_CACHE: std::sync::Mutex<DrcCache> = std::sync::Mutex::new(std::collections::VecDeque::new());
/// Cache hits since the process started (read by the tests).
pub(crate) static DRC_CACHE_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn drc_cache_key(cli_path: &str, stem: &str, source: &str, rules: Option<&str>, project: Option<&str>, refill: bool) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [cli_path, stem, source, rules.unwrap_or("\u{0}none"), project.unwrap_or("\u{0}none"), if refill { "refill" } else { "no-refill" }] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    format!("{:x}", h.finalize())
}

fn drc_cache_get(key: &str) -> Option<(cli::DrcReport, String)> {
    let cache = DRC_CACHE.lock().ok()?;
    let hit = cache.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    if hit.is_some() {
        DRC_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    hit
}

fn drc_cache_put(key: String, value: (cli::DrcReport, String)) {
    if let Ok(mut cache) = DRC_CACHE.lock() {
        cache.retain(|(k, _)| *k != key);
        cache.push_back((key, value));
        while cache.len() > DRC_CACHE_SIZE {
            cache.pop_front();
        }
    }
}

/// The project as the gates' DRC reads it: the user's rules, except that
/// unconnected items are always reported. A project that ignores them makes
/// KiCad write `unconnected_items: []`, which would read as every net
/// connected and let a per-net import or a gate accept anything. The copy is
/// ours; the user's project is not changed. Text that is not JSON is kept.
fn project_for_drc(text: &str) -> String {
    let Ok(mut project) = serde_json::from_str::<serde_json::Value>(text) else {
        return text.to_string();
    };
    // Review C-L2: the rules the gate always blocks on are reported too; a
    // project that ignores them would hide a short or a clearance error from
    // the gate (KiCad does not report an ignored rule at all).
    let mut changed = false;
    for rule in std::iter::once("unconnected_items").chain(ALWAYS_BLOCKING) {
        let severity = &mut project["board"]["design_settings"]["rule_severities"][rule];
        if severity.as_str() == Some("ignore") {
            *severity = serde_json::Value::String("error".into());
            changed = true;
        }
    }
    if changed {
        return serde_json::to_string_pretty(&project).unwrap_or_else(|_| text.to_string());
    }
    text.to_string()
}

/// What identifies one DRC violation across two runs: its rule and the KIIDs
/// of the items it involves. KIIDs survive save and zone refill. A violation
/// naming no item falls back to its rule and positions at 10 µm (not its
/// description, which embeds measured values that move with a refill).
fn violation_key(violation: &cli::DrcViolation) -> String {
    let mut ids: Vec<&str> = violation.items.iter().filter_map(|i| i.uuid.as_deref()).collect();
    if !ids.is_empty() {
        ids.sort_unstable();
        return format!("{}|{}", violation.rule, ids.join(","));
    }
    let positions: Vec<String> = violation
        .items
        .iter()
        .filter_map(|i| i.pos.as_ref())
        .chain(violation.pos.as_ref())
        .map(|p| format!("{:.2},{:.2}", p.x, p.y))
        .collect();
    format!("{}|{}", violation.rule, positions.join(";"))
}

/// Error violations in `after` that `before` did not have, by identity: a
/// new short does not hide behind an unrelated error the change removed.
/// Copper faults that block a change whatever severity the project gives
/// them: a project that downgrades clearance to a warning must not let a
/// short through the gate.
pub(crate) const ALWAYS_BLOCKING: [&str; 4] = ["shorting_items", "tracks_crossing", "clearance", "hole_clearance"];

pub(crate) fn blocks(violation: &cli::DrcViolation) -> bool {
    violation.severity == "error" || ALWAYS_BLOCKING.contains(&violation.rule.as_str())
}

pub(crate) fn new_drc_errors<'a>(before: &cli::DrcReport, after: &'a cli::DrcReport) -> Vec<&'a cli::DrcViolation> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for violation in before.violations.iter().filter(|v| blocks(v)) {
        *seen.entry(violation_key(violation)).or_insert(0) += 1;
    }
    let mut added = Vec::new();
    for violation in after.violations.iter().filter(|v| blocks(v)) {
        match seen.get_mut(&violation_key(violation)) {
            Some(count) if *count > 0 => *count -= 1,
            _ => added.push(violation),
        }
    }
    added
}

fn describe_new_errors(added: &[&cli::DrcViolation]) -> String {
    let mut by_rule: BTreeMap<&str, usize> = BTreeMap::new();
    for v in added {
        *by_rule.entry(v.rule.as_str()).or_insert(0) += 1;
    }
    let counts = by_rule.iter().map(|(r, n)| format!("{n} {r}")).collect::<Vec<_>>().join(", ");
    let examples = added.iter().take(3).map(|v| v.description.clone()).collect::<Vec<_>>().join("; ");
    format!("{counts}; e.g. {examples}")
}

/// Evidence from a DRC-gated commit.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct GateEvidence {
    pub created: usize,
    pub baseline_drc_errors: usize,
    pub drc_errors: usize,
    pub new_drc_errors: usize,
    pub unconnected_before: Option<usize>,
    pub unconnected_after: Option<usize>,
    pub refill_zones: bool,
    /// The DRC ran on a refilled copy; the live board's fills are as they
    /// were. Refill (or export with refill) before manufacturing.
    pub zones_stale: bool,
    /// Fan-out only: pads whose items the gate deleted because new DRC
    /// errors name them (Pass 26, review M2); the rest of the fan-out stays.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rejected_pads: Vec<RejectedPad>,
    /// Undo entries this call left (1, or 2 when some pads were refused).
    #[serde(skip_serializing_if = "is_one")]
    pub undo_entries: usize,
}

fn is_one(n: &usize) -> bool {
    *n == 1
}

/// Take the caller's `exclude_pads` out of a plan: their fan-outs go, and
/// their decision says so.
fn exclude_from_plan(plan: &mut crate::tools::fanout::FanoutPlan, exclude: &BTreeSet<String>) {
    if exclude.is_empty() {
        return;
    }
    // A name that matches no pad of the plan is reported, not ignored: a
    // typo would fan the pad out (re-review Low 3).
    plan.exclude_pads_unknown = exclude
        .iter()
        .filter(|e| !plan.pads.iter().any(|d| d.pad == **e || unit_key(&d.pad, d.at[0], d.at[1]) == **e))
        .cloned()
        .collect();
    let hit = |pad: &str, x: f64, y: f64| exclude.contains(pad) || exclude.contains(&unit_key(pad, x, y));
    plan.fanouts.retain(|f| !hit(&format!("{}.{}", f.reference, f.pad), f.pad_x, f.pad_y));
    for d in plan.pads.iter_mut().filter(|d| hit(&d.pad, d.at[0], d.at[1])) {
        if !matches!(d.action, "kept" | "through_hole" | "exception") {
            d.action = "excluded";
            d.reason = format!("excluded by the caller (exclude_pads); planned: {}", d.reason);
            d.via = None;
            d.placement = None;
        }
    }
}

/// The pad (`REF.PAD`) each IPC item of [`fanout_ipc_items`] belongs to, in
/// the same order.
fn fanout_item_units(fanout: &crate::tools::fanout::FanoutPlan) -> Vec<String> {
    let mut units = Vec::new();
    for item in &fanout.fanouts {
        // Pad and centre: stacked pads share a number (USB-C's twin
        // contacts, SW1.2 ×2), so the name alone would blame both
        // (review Low 4).
        let pad = unit_key(&format!("{}.{}", item.reference, item.pad), item.pad_x, item.pad_y);
        if item.via {
            units.push(pad.clone());
        }
        if !item.in_pad {
            for _ in 1..item.stub_points().len() {
                units.push(pad.clone());
            }
        }
    }
    units
}

fn unit_key(pad: &str, x: f64, y: f64) -> String {
    format!("{pad}@{x:.3},{y:.3}")
}

/// `REF.PAD` and centre of a [`unit_key`].
fn split_unit_key(key: &str) -> (String, Option<[f64; 2]>) {
    match key.rsplit_once('@') {
        Some((pad, at)) => {
            let xy: Vec<f64> = at.split(',').filter_map(|v| v.parse().ok()).collect();
            (pad.to_string(), (xy.len() == 2).then(|| [xy[0], xy[1]]))
        }
        None => (key.to_string(), None),
    }
}

/// Pads whose fan-out depends on a refused pad's: a capacitor's stub to the
/// IC pin via it shares (`shares_via_of`) goes with that via (review M-B).
/// `shares` maps a unit key to the `REF.PAD` whose via it shares.
fn with_dependents(
    mut blamed: BTreeMap<String, Vec<crate::tools::route_verdict::ErrorBrief>>,
    shares: &[(String, String)],
) -> BTreeMap<String, Vec<crate::tools::route_verdict::ErrorBrief>> {
    loop {
        let names: BTreeSet<String> = blamed.keys().map(|k| split_unit_key(k).0).collect();
        let more: Vec<(String, String)> = shares
            .iter()
            .filter(|(unit, owner)| !blamed.contains_key(unit) && names.contains(owner))
            .cloned()
            .collect();
        if more.is_empty() {
            return blamed;
        }
        for (unit, owner) in more {
            let brief = crate::tools::route_verdict::ErrorBrief { rule: "shared_via_removed".into(), description: format!("its stub ends on {owner}'s via, which the gate removed") };
            blamed.insert(unit, vec![brief]);
        }
    }
}

/// New DRC errors blamed on the pads whose created items (by KIID) they
/// name; `Err` with the first error that names none of them (it cannot be
/// pinned on one pad's fan-out).
fn blame_fanout_pads(
    added: &[&cli::DrcViolation],
    created_ids: &[String],
    units: &[String],
) -> Result<BTreeMap<String, Vec<crate::tools::route_verdict::ErrorBrief>>, String> {
    let unit_of: std::collections::HashMap<&str, &str> = created_ids.iter().map(String::as_str).zip(units.iter().map(String::as_str)).collect();
    let mut out: BTreeMap<String, Vec<crate::tools::route_verdict::ErrorBrief>> = BTreeMap::new();
    for violation in added {
        let pads: BTreeSet<&str> = violation.items.iter().filter_map(|i| i.uuid.as_deref()).filter_map(|id| unit_of.get(id).copied()).collect();
        if pads.is_empty() {
            return Err(format!("{} ({})", violation.description, violation.rule));
        }
        for pad in pads {
            out.entry(pad.to_string()).or_default().push(crate::tools::route_verdict::ErrorBrief::from(*violation));
        }
    }
    Ok(out)
}

/// The fan-out's DRC gate with per-pad blame (Tier 2 review M2): create
/// every item in one commit and DRC before and after (project rules, zones
/// refilled). New errors are blamed by created KIID on the pads whose
/// fan-out they name, as `apply_specctra_ses accept: "per_net"` blames nets;
/// only those pads' items are deleted, and the board is checked again. An
/// error that names no created item, more unconnected items, or a failed
/// re-check rolls the whole fan-out back.
#[allow(clippy::too_many_arguments)]
fn gated_fanout_commit(
    client: &konnect_ipc::client::KiCadIpcClient,
    document: konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
    before: &str,
    items: Vec<prost_types::Any>,
    units: &[String],
    shares: &[(String, String)],
    board: &Path,
    cli_path: &str,
    runtime: &tokio::runtime::Handle,
) -> anyhow::Result<konnect_ipc::AfterCommit<GateEvidence>> {
    let label = "Fan out to plane";
    let expected = items.len();
    if units.len() != expected {
        anyhow::bail!("fan-out items and pads disagree ({} items, {} owners)", expected, units.len());
    }
    let created_ids = client.run_commit(label, |client| {
        let created = client.create_items_in_returning(document.clone(), items)?;
        if created.len() != expected {
            anyhow::bail!("KiCad created {} of {} items", created.len(), expected);
        }
        created_route_item_ids(&created)
    })?;
    let refill = before.contains("(zone");
    let unconnected = |r: &cli::DrcReport| r.unconnected_items.as_ref().map(Vec::len);
    let errors = |r: &cli::DrcReport| r.violations.iter().filter(|v| v.severity == "error").count();
    let mut entries = 1;
    let deleted: std::cell::RefCell<HashSet<String>> = Default::default();
    let step = std::cell::Cell::new("read_back");
    let checked = (|| -> anyhow::Result<GateEvidence> {
        let after = client.save_document_to_string_in(document.clone())?;
        step.set("drc_gate");
        let (baseline, _) = runtime.block_on(drc_with_project_rules(cli_path, board, before, refill))?;
        let (report, _) = runtime.block_on(drc_with_project_rules(cli_path, board, &after, refill))?;
        let worse = |r: &cli::DrcReport| unconnected_regression(&baseline, r);
        let added = new_drc_errors(&baseline, &report);
        let mut rejected: BTreeMap<String, Vec<crate::tools::route_verdict::ErrorBrief>> = BTreeMap::new();
        let mut final_report = report.clone();
        if !added.is_empty() {
            let blamed = blame_fanout_pads(&added, &created_ids, units).map_err(|unblamed| {
                anyhow::anyhow!("the change adds DRC errors ({}); one names no fan-out item ({unblamed}), so it cannot be pinned on a pad", describe_new_errors(&added))
            })?;
            let blamed = with_dependents(blamed, shares);
            // A project rule refusing the whole fan-out shows on many pads; a
            // small fan-out (fewer than 4 pads, the usual second call) is
            // always judged pad by pad (re-review Low 2).
            let pads_in_plan = units.iter().collect::<BTreeSet<_>>().len();
            if pads_in_plan >= 4 && blamed.len() * 2 > pads_in_plan {
                anyhow::bail!("the change adds DRC errors on most of the fan-out's pads ({}); a project rule refuses it as a whole", describe_new_errors(&added));
            }
            let drop: Vec<String> = created_ids.iter().zip(units).filter(|(_, pad)| blamed.contains_key(*pad)).map(|(id, _)| id.clone()).collect();
            step.set("partial_undo");
            client.run_commit(&format!("Undo the fan-out of {} pad(s) DRC refused", blamed.len()), |client| client.delete_items_in(document.clone(), drop.clone()))?;
            deleted.borrow_mut().extend(drop.iter().cloned());
            entries += 1;
            step.set("drc_gate");
            let now = client.save_document_to_string_in(document.clone())?;
            let (recheck, _) = runtime.block_on(drc_with_project_rules(cli_path, board, &now, refill))?;
            let still = new_drc_errors(&baseline, &recheck);
            if !still.is_empty() {
                anyhow::bail!("after removing the refused pads' fan-out, DRC errors remain ({})", describe_new_errors(&still));
            }
            rejected = blamed;
            final_report = recheck;
        }
        if let Some(why) = worse(&final_report) {
            anyhow::bail!("{why}");
        }
        let kept = created_ids.iter().zip(units).filter(|(_, pad)| !rejected.contains_key(*pad)).count();
        Ok(GateEvidence {
            created: kept,
            baseline_drc_errors: errors(&baseline),
            drc_errors: errors(&final_report),
            new_drc_errors: 0,
            unconnected_before: unconnected(&baseline),
            unconnected_after: unconnected(&final_report),
            refill_zones: refill,
            zones_stale: refill,
            rejected_pads: rejected
                .iter()
                .map(|(key, errors)| {
                    let (pad, at) = split_unit_key(key);
                    RejectedPad { pad, at, errors: errors.iter().take(3).cloned().collect() }
                })
                .collect(),
            undo_entries: entries,
        })
    })();
    match checked {
        Ok(evidence) => Ok(Ok(evidence)),
        Err(error) => {
            // Delete whatever of the fan-out is still on the board.
            let gone = deleted.borrow();
            let remaining: Vec<String> = created_ids.iter().filter(|id| !gone.contains(*id)).cloned().collect();
            let extra = if gone.is_empty() { String::new() } else { " (and a third, the partial undo of the refused pads)".to_string() };
            if let Err(after) = compensate(client, &document, &format!("Undo {label}"), &remaining, before, step.get(), &error, &format!("{}{extra}", gate_rollback_undo_warning(label))) {
                return Ok(Err(after));
            }
            let error = if gone.is_empty() { error } else { error.context("the partial undo of the refused pads left a third undo entry") };
            Err(gate_rollback_error(error, label))
        }
    }
}

/// The rollback of a gated commit whose check failed (`step`, `error`):
/// delete exactly the created KIIDs in a compensating commit and prove the
/// board serialises as `before`. `Ok` = the board is as before (the caller
/// reports the refusal). `Err` = the rollback or its proof failed, typed
/// (review F-COMMIT1, F-SES2): the change is still committed when KiCad
/// refused the deletion or could not be reached, unknown when the
/// deletion's own outcome is unknown or the board could not be proven as
/// before. Never an `anyhow` error that could read as "nothing was done" or
/// be classified as an unreachable KiCad (which route_path used to take as
/// leave to write the saved file, C-M1).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compensate(
    client: &konnect_ipc::client::KiCadIpcClient,
    document: &konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
    undo_label: &str,
    ids: &[String],
    before: &str,
    step: &str,
    error: &anyhow::Error,
    undo_note: &str,
) -> konnect_ipc::AfterCommit<()> {
    use konnect_ipc::{AfterCommitFailure, CommitOutcome};
    let failed = || AfterCommitFailure::new(step, format!("{error:#}"));
    if let Err(deletion) = client.run_commit(undo_label, |client| client.delete_items_in(document.clone(), ids.to_vec())) {
        let outcome = CommitOutcome::of_failed_rollback(&deletion);
        // Review 2b2 L-2: a KiCad that cannot be reached holds no board
        // anyone can see: where the items are now is unknown (outcome
        // `unknown`, CommitOutcome::of_failed_rollback).
        let state = if konnect_ipc::client::is_transport_unreachable(&deletion) {
            "KiCad could not be reached: the created items were on KiCad's board when it stopped answering, and the saved file has them only if KiCad saved; where they are now is unknown, so reopen the board and check before anything else"
        } else {
            match outcome {
                CommitOutcome::Unknown => "whether it ran is unknown",
                _ => "the created items are still on the board",
            }
        };
        return Err(failed().with_outcome(outcome).with_rollback(format!("the compensating deletion failed ({deletion:#}); {state}")));
    }
    match client.save_document_to_string_in(document.clone()) {
        Err(read) => Err(failed().with_outcome(CommitOutcome::Unknown).with_rollback(format!(
            "the created items were deleted ('{undo_label}'), but the board could not be read to prove it is as before ({read:#}).{undo_note}"
        ))),
        Ok(restored) if restored != before => Err(failed().with_outcome(CommitOutcome::Unknown).with_rollback(format!(
            "the created items were deleted ('{undo_label}') but the board does not serialise exactly as before.{undo_note}"
        ))),
        Ok(_) => Ok(()),
    }
}

/// A pad whose fan-out the DRC gate refused, with up to 3 of its errors.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct RejectedPad {
    pub pad: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<[f64; 2]>,
    pub errors: Vec<crate::tools::route_verdict::ErrorBrief>,
}

/// Create `items` in one commit, then DRC the board before and after with
/// the project's rules (zones refilled when the board has any). Any new
/// error by identity deletes exactly the created KIIDs in a compensating
/// commit and proves the board serialises as it did before; the error says
/// what was added. Runs inside a blocking IPC closure.
#[allow(clippy::too_many_arguments)]
/// Commit `items` in one KiCad commit and DRC the board after it against
/// `baseline` (the DRC of `before`, run here when not given; route_path's
/// offline trial passes its own, Pass 31). Any new error, or more
/// unconnected items, deletes the created items again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gated_commit_with_baseline(
    client: &konnect_ipc::client::KiCadIpcClient,
    document: konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
    before: &str,
    label: &str,
    items: Vec<prost_types::Any>,
    board: &Path,
    cli_path: &str,
    runtime: &tokio::runtime::Handle,
    baseline: Option<cli::DrcReport>,
) -> anyhow::Result<konnect_ipc::AfterCommit<GateEvidence>> {
    let expected = items.len();
    let created_ids = client.run_commit(label, |client| {
        let created = client.create_items_in_returning(document.clone(), items)?;
        if created.len() != expected {
            anyhow::bail!("KiCad created {} of {} items", created.len(), expected);
        }
        created_route_item_ids(&created)
    })?;
    let refill = before.contains("(zone");
    let step = std::cell::Cell::new("read_back");
    let checked = (|| -> anyhow::Result<GateEvidence> {
        let after = client.save_document_to_string_in(document.clone())?;
        step.set("drc_gate");
        let baseline = match baseline {
            Some(baseline) => baseline,
            None => runtime.block_on(drc_with_project_rules(cli_path, board, before, refill))?.0,
        };
        let (report, _) = runtime.block_on(drc_with_project_rules(cli_path, board, &after, refill))?;
        let added = new_drc_errors(&baseline, &report);
        if !added.is_empty() {
            anyhow::bail!("the change adds DRC errors ({})", describe_new_errors(&added));
        }
        // A via or track can cut a plane neck once zones refill; item pairs
        // change, so counts are compared, per net (one net closing must not
        // hide another opening) and in all.
        if let Some(why) = unconnected_regression(&baseline, &report) {
            anyhow::bail!("{why}");
        }
        let errors = |r: &cli::DrcReport| r.violations.iter().filter(|v| v.severity == "error").count();
        Ok(GateEvidence {
            created: created_ids.len(),
            baseline_drc_errors: errors(&baseline),
            drc_errors: errors(&report),
            new_drc_errors: 0,
            unconnected_before: baseline.unconnected_items.as_ref().map(Vec::len),
            unconnected_after: report.unconnected_items.as_ref().map(Vec::len),
            refill_zones: refill,
            zones_stale: refill,
            rejected_pads: Vec::new(),
            undo_entries: 1,
        })
    })();
    match checked {
        Ok(evidence) => Ok(Ok(evidence)),
        Err(error) => {
            if let Err(after) = compensate(client, &document, &format!("Undo {label}"), &created_ids, before, step.get(), &error, &gate_rollback_undo_warning(label)) {
                return Ok(Err(after));
            }
            Err(gate_rollback_error(error, label))
        }
    }
}

/// A gated commit that was rolled back: the board is as before, but its undo
/// history holds the commit and the compensating deletion (Pass 25, found
/// live: one Ctrl-Z in pcbnew re-created a fan-out the DRC gate had refused).
/// The error is rebuilt from its text: its cause may have been a lost
/// transport, and a proven rollback must not be classified as an
/// unreachable KiCad (review C-M1).
fn gate_rollback_error(error: anyhow::Error, label: &str) -> anyhow::Error {
    anyhow::anyhow!("{:#}", error.context(format!("rolled back: the board is exactly as before.{}", gate_rollback_undo_warning(label))))
}

fn gate_rollback_undo_warning(label: &str) -> String {
    format!(
        " The undo history now holds 2 entries from this call ('{label}' and 'Undo {label}'): \
         one Ctrl-Z re-creates the refused items, so do not undo past the state before this call"
    )
}

#[cfg(test)]
mod gate_rollback_tests {
    use super::*;

    #[test]
    fn a_rolled_back_gate_warns_that_ctrl_z_re_creates_the_items() {
        let error = gate_rollback_error(anyhow::anyhow!("the change adds DRC errors (27 items_not_allowed)"), "Fan out to plane");
        let text = format!("{error:#}");
        assert!(text.starts_with("rolled back: the board is exactly as before."), "{text}");
        assert!(text.contains("'Fan out to plane' and 'Undo Fan out to plane'"), "{text}");
        assert!(text.contains("one Ctrl-Z re-creates the refused items"), "{text}");
        assert!(text.ends_with("the change adds DRC errors (27 items_not_allowed)"), "the cause is kept: {text}");
    }

    /// Review C-M1: a proven rollback after a step that lost KiCad for one
    /// request is not "KiCad is unreachable" (that would send route_path to
    /// its saved-file fallback); the cause text is kept.
    #[test]
    fn a_proven_rollback_is_never_classified_as_an_unreachable_kicad() {
        let lost = anyhow::Error::new(konnect_ipc::TransportUnreachable).context("the DRC trial could not read KiCad's board");
        assert!(matches!(konnect_ipc::IpcFailure::from_error(anyhow::anyhow!("{lost:#}").context("x")), konnect_ipc::IpcFailure::Rejected(_)));
        let lost = anyhow::Error::new(konnect_ipc::TransportUnreachable).context("the DRC trial could not read KiCad's board");
        let error = gate_rollback_error(lost, "Route path");
        assert!(!matches!(konnect_ipc::IpcFailure::from_error(error), konnect_ipc::IpcFailure::Unreachable(_)));
        let lost = anyhow::Error::new(konnect_ipc::TransportUnreachable).context("the DRC trial could not read KiCad's board");
        assert!(format!("{:#}", gate_rollback_error(lost, "Route path")).contains("could not read KiCad's board"));
    }
}

/// Error-severity violations, counted by rule.
fn drc_errors_by_rule(report: &cli::DrcReport) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for violation in report.violations.iter().filter(|v| v.severity == "error") {
        *counts.entry(violation.rule.clone()).or_insert(0) += 1;
    }
    counts
}

pub(crate) fn created_route_item_ids(items: &[prost_types::Any]) -> anyhow::Result<Vec<String>> {
    use konnect_ipc::gen::kiapi::board::types::{Arc, Track, Via};

    let mut ids = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let id = if item.type_url.ends_with("kiapi.board.types.Track") {
            Track::decode(item.value.as_slice())?.id
        } else if item.type_url.ends_with("kiapi.board.types.Arc") {
            Arc::decode(item.value.as_slice())?.id
        } else if item.type_url.ends_with("kiapi.board.types.Via") {
            Via::decode(item.value.as_slice())?.id
        } else {
            anyhow::bail!(
                "KiCad returned unexpected created item type '{}' at index {index}",
                item.type_url
            );
        }
        .with_context(|| format!("KiCad returned created route item {index} without a KIID"))?
        .value;
        if id.is_empty() {
            anyhow::bail!("KiCad returned created route item {index} with an empty KIID");
        }
        ids.push(id);
    }
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        anyhow::bail!("KiCad returned duplicate KIIDs for created route items");
    }
    Ok(ids)
}

/// The optional `nets` filter of the SES tools: `None` when absent.
fn ses_net_filter(args: &serde_json::Value) -> Result<Option<BTreeSet<String>>, CallToolResult> {
    let value = &args["nets"];
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(invalid_specctra_argument("nets", "must be an array of net names"));
    };
    let mut nets = BTreeSet::new();
    for item in items {
        match item.as_str() {
            Some(name) if !name.trim().is_empty() => {
                nets.insert(name.to_string());
            }
            _ => return Err(invalid_specctra_argument("nets", "every entry must be a non-empty net name")),
        }
    }
    if nets.is_empty() {
        return Err(invalid_specctra_argument("nets", "must name at least one net; omit it to import every net"));
    }
    Ok(Some(nets))
}

/// The IDs and nets of the route items KiCad created, decoded from each
/// returned item (not paired with the request by position).
fn created_route_items(items: &[prost_types::Any]) -> anyhow::Result<Vec<(String, String)>> {
    use konnect_ipc::gen::kiapi::board::types::{Arc, Track, Via};
    let ids = created_route_item_ids(items)?;
    let mut out = Vec::with_capacity(items.len());
    for (item, id) in items.iter().zip(ids) {
        let net = if item.type_url.ends_with("kiapi.board.types.Track") {
            Track::decode(item.value.as_slice())?.net
        } else if item.type_url.ends_with("kiapi.board.types.Arc") {
            Arc::decode(item.value.as_slice())?.net
        } else {
            Via::decode(item.value.as_slice())?.net
        }
        .map(|net| net.name)
        .filter(|name| !name.is_empty())
        .with_context(|| format!("KiCad returned created route item {id} without a net"))?;
        out.push((id, net));
    }
    Ok(out)
}

/// Create the candidate board and its DRC report, each atomically; when the
/// second fails the first is removed, so a failure leaves neither file.
fn write_import_outputs(candidate: &Path, board_text: &str, drc_output: &Path, drc_json: &str) -> anyhow::Result<()> {
    konnect_sexp::write_new_atomic(candidate, board_text)
        .with_context(|| format!("create candidate {}", candidate.display()))?;
    if let Err(error) = konnect_sexp::write_new_atomic(drc_output, drc_json) {
        let _ = std::fs::remove_file(candidate);
        return Err(anyhow::Error::from(error).context(format!("create {}", drc_output.display())));
    }
    Ok(())
}

/// Units of nets kept or dropped together: the caller's `groups`, the pairs
/// of the design intent, the pair and skew rules of the `.kicad_dru`, and
/// `_P`/`_N`, `+`/`-` name pairs.
pub(crate) fn import_groups(board: &Path, explicit: &[BTreeSet<String>], nets: &BTreeSet<String>) -> Vec<(BTreeSet<String>, &'static str)> {
    use crate::tools::route_verdict as verdict;
    let mut groups: Vec<(BTreeSet<String>, &'static str)> = explicit.iter().map(|g| (g.clone(), "groups argument")).collect();
    let stem = board.with_extension("");
    if let Ok(text) = std::fs::read_to_string(format!("{}.intent.json", stem.display())) {
        if let Ok(intent) = serde_json::from_str::<serde_json::Value>(&text) {
            groups.extend(verdict::intent_pairs(&intent).into_iter().map(|g| (g, "design intent pair")));
        }
    }
    if let Ok(dru) = std::fs::read_to_string(board.with_extension("kicad_dru")) {
        groups.extend(verdict::dru_groups(&dru).into_iter().map(|g| (g, ".kicad_dru pair or skew rule")));
    }
    groups.extend(verdict::name_pairs(nets).into_iter().map(|g| (g, "net names (_P/_N, +/-)")));
    groups
}

/// The optional `groups` argument: arrays of net names kept together.
fn groups_argument(args: &serde_json::Value) -> Result<Vec<BTreeSet<String>>, CallToolResult> {
    let value = &args["groups"];
    if value.is_null() {
        return Ok(Vec::new());
    }
    let refuse = || invalid_specctra_argument("groups", "must be an array of arrays of at least two net names");
    let groups = value.as_array().ok_or_else(refuse)?;
    groups
        .iter()
        .map(|group| {
            let names: Option<BTreeSet<String>> = group.as_array().and_then(|names| {
                names.iter().map(|n| n.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string)).collect()
            });
            names.filter(|names| names.len() >= 2).ok_or_else(refuse)
        })
        .collect()
}

/// Trials of the import on the imported board's text: the other nets'
/// created items are left out by KIID and the board is checked with
/// kicad-cli, so no trial touches the live board or its undo history.
struct LiveTrial<'a> {
    full_text: &'a str,
    created: &'a std::collections::HashMap<String, String>,
    baseline: &'a cli::DrcReport,
    before_nets: &'a std::collections::HashMap<String, String>,
    board: &'a Path,
    cli_path: &'a str,
    refill: bool,
    runtime: &'a tokio::runtime::Handle,
    /// The last trial: its nets, report and the report's JSON.
    last: Option<(BTreeSet<String>, cli::DrcReport, String)>,
    /// Teardrop zones the import made (KIID → net): a trial without a net
    /// leaves its teardrops out with its tracks.
    new_teardrops: &'a std::collections::HashMap<String, String>,
    /// The intent, the plane nets and every plane pad's `plane_connection`
    /// status before the import: a trial that makes a pad of an imported
    /// plane net fail rejects that net (Pass 26).
    intent: &'a crate::tools::design_intent::DesignIntent,
    plane_nets: &'a BTreeSet<String>,
    plane_before: &'a BTreeMap<String, (String, &'static str)>,
}

/// `plane_connection` status and pad state per plane pad (keyed by pad
/// identity and net).
fn plane_verdict_states(tree: &konnect_sexp::SexpNode, intent: &crate::tools::design_intent::DesignIntent) -> BTreeMap<String, (String, &'static str)> {
    crate::tools::design_intent::plane_verdicts(tree, intent)
        .into_iter()
        .map(|v| {
            let state = crate::tools::plane_status::pad_state(&v.status, v.measured["connection"].as_str().unwrap_or(""));
            (plane_verdict_key(&v), (v.status, state))
        })
        .collect()
}

fn plane_verdict_key(v: &crate::tools::design_intent::PlaneVerdict) -> String {
    let at = &v.measured["at"];
    let centre = (at[0].as_f64().unwrap_or(0.0), at[1].as_f64().unwrap_or(0.0));
    format!("{}|{}", crate::tools::fanout::pad_identity(&v.pad, v.measured["pad_uuid"].as_str(), centre), v.net)
}

/// [`plane_judgement`] of `after` against `before`, for the chained Tier 2 test.
#[cfg(test)]
pub(crate) fn plane_judgement_for_tests(
    before: &konnect_sexp::SexpNode,
    after: &konnect_sexp::SexpNode,
    intent: &crate::tools::design_intent::DesignIntent,
    nets: &BTreeSet<String>,
) -> BTreeMap<String, Vec<String>> {
    plane_judgement(after, intent, &plane_verdict_states(before, intent), nets)
}

/// Pads of `nets` that fail `plane_connection` on `tree` but did not before:
/// net → `REF.PAD (connection)`. Imported copper that daisy-chains a plane
/// net's pads, or leaves a long stub, is not a plane connection (the user's
/// own-via rule; UG483 p.30), on every plane net, kept ones included (Pass 26
/// re-review Q1). A documented intent exception reaches the judge as
/// `excepted_*`, never `fail`, so it is never rejected here.
pub(crate) fn plane_judgement(
    tree: &konnect_sexp::SexpNode,
    intent: &crate::tools::design_intent::DesignIntent,
    before: &BTreeMap<String, (String, &'static str)>,
    nets: &BTreeSet<String>,
) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for v in crate::tools::design_intent::plane_verdicts(tree, intent) {
        let was = before.get(&plane_verdict_key(&v));
        if v.status != "fail" || !nets.contains(&v.net) || was.is_some_and(|(status, _)| status == "fail") {
            continue;
        }
        out.entry(v.net.clone()).or_default().push(format!("{} ({})", v.pad, v.measured["connection"].as_str().unwrap_or("")));
    }
    out
}

/// Teardrop zones in `after` that `before` does not have, with their nets.
/// KiCad 10 keeps teardrops as zones with `(attr (teardrop …))`; when the
/// board generates them they appear with the imported tracks.
fn new_teardrop_zones(before: &str, after: &konnect_sexp::SexpNode) -> std::collections::HashMap<String, String> {
    after
        .find_all("zone")
        .into_iter()
        .filter(|zone| zone.find("attr").and_then(|attr| attr.find("teardrop")).is_some())
        .filter_map(|zone| {
            let uuid = zone.find_str("uuid")?;
            let net = zone.find("net").and_then(konnect_sexp::net::net_name)?;
            (!before.contains(uuid)).then(|| (uuid.to_string(), net.to_string()))
        })
        .collect()
}

impl crate::tools::route_verdict::Trial for LiveTrial<'_> {
    fn run(&mut self, nets: &BTreeSet<String>) -> anyhow::Result<crate::tools::route_verdict::TrialResult> {
        use crate::tools::route_verdict as verdict;
        let drop: HashSet<String> = self
            .created
            .iter()
            .chain(self.new_teardrops.iter())
            .filter(|(_, net)| !nets.contains(*net))
            .map(|(id, _)| id.clone())
            .collect();
        let text = verdict::without_items(self.full_text, &drop)?;
        let (report, json) = self.runtime.block_on(drc_with_project_rules(self.cli_path, self.board, &text, self.refill))?;
        let tree = konnect_sexp::parse_sexp(&text).context("parse the trial board")?;
        let mut item_nets = self.before_nets.clone();
        item_nets.extend(verdict::item_nets(&tree));
        let added = new_drc_errors(self.baseline, &report);
        let kept: std::collections::HashMap<String, String> =
            self.created.iter().filter(|(_, net)| nets.contains(*net)).map(|(k, v)| (k.clone(), v.clone())).collect();
        let blame = verdict::attribute_errors(&added, &kept, nets, &item_nets);
        let unconnected = verdict::unconnected_by_net(&report, &item_nets).context(
            "the trial DRC reports no unconnected items, so no net's routing can be verified",
        )?;
        self.last = Some((nets.clone(), report, json));
        let plane_fails = if nets.iter().any(|n| self.plane_nets.contains(n)) {
            plane_judgement(&tree, self.intent, self.plane_before, nets)
        } else {
            BTreeMap::new()
        };
        Ok(verdict::TrialResult { blame, unconnected, plane_fails })
    }
}

/// Pass 35: a job manifest's routing-order sample (`order_seed`, 0 when
/// absent: canonical) and scope (`group` when it names a `routing_group`,
/// else `board`).
pub(crate) fn job_sample(manifest: &str) -> (u64, &'static str) {
    let value: serde_json::Value = serde_json::from_str(manifest).unwrap_or_default();
    let scope = if value["routing_group"].is_array() { "group" } else { "board" };
    (value["order_seed"].as_u64().unwrap_or(0), scope)
}

/// Pass 35 review L5: the route-log event of an import: `base` (the
/// evidence's fields) as an `import` with the job's routing-order sample
/// and scope ([`job_sample`] of its manifest). The ladder tells whole-board
/// samples apart by these two: logged as seed 0 always, every sample would
/// read as the canonical one and `next_seed` would offer seed 1 forever.
pub(crate) fn import_event((job_seed, job_scope): (u64, &'static str), base: crate::tools::route_log::Event) -> crate::tools::route_log::Event {
    crate::tools::route_log::Event { kind: "import".into(), order_seed: Some(job_seed), job: Some(job_scope.to_string()), ..base }
}

async fn handle_apply_specctra_ses(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    use crate::tools::route_verdict as verdict;
    let board = get_path(args, "board")?;
    // Review F-INT1: an intent file that cannot be used refuses the import.
    let intent = match crate::tools::design_intent::intent_or_refusal(&board, "apply_specctra_ses") {
        Ok((intent, _)) => intent,
        Err(refusal) => return Ok(crate::tools::commit_outcome::with_outcome(invalid_specctra_argument("board", &refusal), konnect_ipc::CommitOutcome::NotCommitted)),
    };
    let candidate = get_path(args, "candidate_output_path")?;
    if !extension_is(&board, "kicad_pcb") {
        return Ok(invalid_specctra_argument(
            "board",
            "must have the .kicad_pcb extension",
        ));
    }
    if !extension_is(&candidate, "kicad_pcb") {
        return Ok(invalid_specctra_argument(
            "candidate_output_path",
            "must have the .kicad_pcb extension",
        ));
    }
    let accept = match args["accept"].as_str() {
        None | Some("all") => Accept::All,
        Some("per_net") => Accept::PerNet,
        Some(_) => return Ok(invalid_specctra_argument("accept", "must be 'all' or 'per_net'")),
    };
    let require_complete = args["require_complete"].as_bool().unwrap_or(false);
    if require_complete && accept == Accept::All {
        return Ok(invalid_specctra_argument(
            "require_complete",
            "applies only with accept 'per_net'",
        ));
    }
    let net_filter = match ses_net_filter(args) {
        Ok(filter) => filter,
        Err(refusal) => return Ok(refusal),
    };
    let explicit_groups = match groups_argument(args) {
        Ok(groups) => groups,
        Err(refusal) => return Ok(refusal),
    };
    if !explicit_groups.is_empty() && accept == Accept::All {
        return Ok(invalid_specctra_argument("groups", "applies only with accept 'per_net'"));
    }
    let drc_output = candidate.with_extension("drc.json");
    let conflicts = [&candidate, &drc_output]
        .into_iter()
        .filter(|path| path.exists())
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();
    if !conflicts.is_empty() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: conflicts.clone(),
            },
            format!(
                "Specctra import is non-destructive; candidate or DRC output already exists: {}",
                conflicts.join(", ")
            ),
        ));
    }
    if let Some(parent) = candidate
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    let (_ses_path, ses_source, manifest_source) = match read_specctra_inputs(args).await? {
        Ok(inputs) => inputs,
        Err(error) => return Ok(error),
    };
    // Pass 35: the job's routing-order sample and scope, for the route log
    // (the ladder tells samples apart by them).
    let (job_seed, job_scope) = job_sample(&manifest_source);
    let board = board
        .canonicalize()
        .with_context(|| format!("resolve board {}", board.display()))?;
    let board_for_ipc = board.clone();
    let candidate_for_ipc = candidate.clone();
    let drc_output_for_ipc = drc_output.clone();
    let cli_path = ctx.config.kicad_cli.clone();
    let runtime = tokio::runtime::Handle::current();
    // Imported plane-net copper is judged by plane_connection too (Pass 26,
    // review H1): a routed daisy chain is not a plane connection.
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        // Review F-COMMIT1 / F-SES2: the KIIDs of this call's routes now on
        // KiCad's board, and a rollback that failed. An error with routes
        // still on the board, or a failed rollback, is an after-commit
        // failure, never "refused or rolled back".
        let on_board: std::cell::RefCell<Vec<String>> = Default::default();
        let rollback_failed: std::cell::RefCell<Option<konnect_ipc::AfterCommitFailure>> = Default::default();
        let step: std::cell::Cell<&str> = std::cell::Cell::new("import_check");
        let run = || -> anyhow::Result<ApplyEvidence> {
        let open_boards = client.get_open_board_paths()?;
        if open_boards.len() != 1 {
            anyhow::bail!(
                "atomic SES import requires exactly one PCB open in KiCad, got {} ({})",
                open_boards.len(),
                open_boards
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let before = client.save_document_to_string_in(document.clone())?;
        let mut plan = crate::specctra_ses::parse_import_plan(
            &board_for_ipc,
            &before,
            &manifest_source,
            &ses_source,
        )?;
        // Pass 37 fix F4: only the job's nets are imported.
        let replayed = crate::tools::route_log::since_replay(crate::tools::route_log::read(&board_for_ipc), &crate::tools::route_log::sha256_hex(&before)).1;
        plan.restrict_to_job(&before, net_filter.as_ref(), &replayed)?;
        if let Some(filter) = &net_filter {
            plan.retain_nets(filter)?;
        }
        if accept == Accept::All && plan.tracks.is_empty() && plan.arcs.is_empty() && plan.vias.is_empty() {
            anyhow::bail!("the session has no routes for the requested nets");
        }

        use konnect_ipc::gen::kiapi::common::types::KiCadObjectType as ObjectType;
        let existing_tracks = client.get_items_in(document.clone(), ObjectType::KotPcbTrace)?;
        let existing_arcs = client.get_items_in(document.clone(), ObjectType::KotPcbArc)?;
        let existing_vias = client.get_items_in(document.clone(), ObjectType::KotPcbVia)?;
        if existing_tracks.len() != plan.locked_track_count
            || !existing_arcs.is_empty()
            || existing_vias.len() != plan.locked_via_count
        {
            anyhow::bail!(
                "live {}routing inventory changed: manifest has {} track(s)/{} via(s), IPC read {} track(s)/{} arc(s)/{} via(s)",
                if plan.existing_routing_fixed { "" } else { "locked-" },
                plan.locked_track_count,
                plan.locked_via_count,
                existing_tracks.len(),
                existing_arcs.len(),
                existing_vias.len()
            );
        }
        let net_codes = client
            .get_nets_in(document.clone())?
            .into_iter()
            .map(|net| (net.name, net.netcode))
            .collect::<BTreeMap<_, _>>();
        // Every planned primitive with its net, in plan order.
        let mut items: Vec<(String, prost_types::Any)> =
            Vec::with_capacity(plan.tracks.len() + plan.arcs.len() + plan.vias.len());
        for track in &plan.tracks {
            konnect_ipc::builders::try_layer_from_name(&track.layer)?;
            let net_code = *net_codes
                .get(&track.net_name)
                .with_context(|| format!("live board has no net '{}'", track.net_name))?;
            let item = konnect_ipc::builders::build_track(
                &track.net_name,
                net_code,
                &track.layer,
                track.width_mm,
                track.x1_mm,
                track.y1_mm,
                track.x2_mm,
                track.y2_mm,
            );
            items.push((track.net_name.clone(), konnect_ipc::builders::pack_any(&item, "kiapi.board.types.Track")));
        }
        for arc in &plan.arcs {
            konnect_ipc::builders::try_layer_from_name(&arc.layer)?;
            let net_code = *net_codes
                .get(&arc.net_name)
                .with_context(|| format!("live board has no net '{}'", arc.net_name))?;
            let item = konnect_ipc::builders::build_track_arc(
                &arc.net_name, net_code, &arc.layer, arc.width_mm,
                arc.start_x_mm, arc.start_y_mm, arc.mid_x_mm, arc.mid_y_mm,
                arc.end_x_mm, arc.end_y_mm,
            );
            items.push((arc.net_name.clone(), konnect_ipc::builders::pack_any(&item, "kiapi.board.types.Arc")));
        }
        for via in &plan.vias {
            let net_code = *net_codes
                .get(&via.net_name)
                .with_context(|| format!("live board has no net '{}'", via.net_name))?;
            let item = konnect_ipc::builders::build_via(
                &via.net_name,
                net_code,
                via.x_mm,
                via.y_mm,
                via.drill_mm,
                via.size_mm,
            );
            items.push((via.net_name.clone(), konnect_ipc::builders::pack_any(&item, "kiapi.board.types.Via")));
        }

        // The baseline: the board as it is, with the project's rules and
        // zones refilled when it has any.
        let (baseline, baseline_json) = runtime.block_on(drc_with_project_rules(
            &cli_path,
            &board_for_ipc,
            &before,
            plan.refill_zones,
        ))?;
        let before_tree = konnect_sexp::parse_sexp(&before).context("parse the board before the import")?;
        let before_nets = verdict::item_nets(&before_tree);
        let plane_nets: BTreeSet<String> = crate::tools::plane_status::PlaneNets::read(&before_tree, &intent).nets.into_keys().collect();
        let plane_before = plane_verdict_states(&before_tree, &intent);
        let unconnected_before = verdict::unconnected_by_net(&baseline, &before_nets);
        if accept == Accept::PerNet && unconnected_before.is_none() {
            anyhow::bail!("this kicad-cli reports no unconnected items, so no net's routing can be verified; use accept 'all'");
        }
        let unconnected_before = unconnected_before.unwrap_or_default();
        let routes = plan.per_net();
        let routes_of = |net: &str| routes.iter().find(|r| r.net == net);
        let with_routes: BTreeSet<String> = items.iter().map(|(net, _)| net.clone()).collect();
        // Groups over the job's nets, so a pair half whose partner the router
        // left unrouted is seen as half a pair.
        let job_nets: BTreeSet<String> = plan.job_nets.iter().cloned().collect();
        let groups = import_groups(&board_for_ipc, &explicit_groups, &job_nets);
        let group_sets: Vec<BTreeSet<String>> = groups.iter().map(|(g, _)| g.clone()).collect();
        let units = verdict::units(&with_routes, &group_sets);
        let (units, orphaned) = verdict::drop_orphaned_halves(units, &group_sets, &with_routes, &unconnected_before);
        let units = if accept == Accept::PerNet { units } else { verdict::units(&with_routes, &group_sets) };

        let count_of = |nets: &BTreeSet<String>, kind: &str| {
            items.iter().filter(|(net, item)| nets.contains(net) && item.type_url.ends_with(kind)).count()
        };
        // Create the items of `nets` in one commit, after proving the board
        // is still exactly `before`, and read the counts back.
        let import = |nets: &BTreeSet<String>, label: &str| -> anyhow::Result<Vec<(String, String)>> {
            let stable = client.save_document_to_string_in(document.clone())?;
            if stable != before {
                anyhow::bail!("KiCad board changed while the import was checked; retry from a stable editor revision");
            }
            let subset: Vec<prost_types::Any> =
                items.iter().filter(|(net, _)| nets.contains(net)).map(|(_, item)| item.clone()).collect();
            let expected = subset.len();
            let created = client.run_commit(label, |client| {
                let created = client.create_items_in_returning(document.clone(), subset)?;
                if created.len() != expected {
                    anyhow::bail!("KiCad returned {} created items for {} planned route primitives", created.len(), expected);
                }
                created_route_items(&created)
            })?;
            on_board.borrow_mut().extend(created.iter().map(|(id, _)| id.clone()));
            Ok(created)
        };
        let read_back = |nets: &BTreeSet<String>| -> anyhow::Result<()> {
            let (tracks, arcs, vias) = (count_of(nets, ".Track"), count_of(nets, ".Arc"), count_of(nets, ".Via"));
            let read_tracks = client.get_items_in(document.clone(), ObjectType::KotPcbTrace)?.len();
            let read_arcs = client.get_items_in(document.clone(), ObjectType::KotPcbArc)?.len();
            let read_vias = client.get_items_in(document.clone(), ObjectType::KotPcbVia)?.len();
            if read_tracks != plan.locked_track_count + tracks || read_arcs != arcs || read_vias != plan.locked_via_count + vias {
                anyhow::bail!(
                    "post-commit IPC read-back mismatch: expected {} tracks/{} arcs/{} vias, read {read_tracks} tracks/{read_arcs} arcs/{read_vias} vias",
                    plan.locked_track_count + tracks,
                    arcs,
                    plan.locked_via_count + vias
                );
            }
            Ok(())
        };
        // Delete exactly the created KIIDs and prove the board serialises as
        // it did before the import.
        let rollback = |ids: &[String], why: &str| -> anyhow::Result<()> {
            match compensate(client, &document, "Rollback failed Freerouting SES import", ids, &before, step.get(), &anyhow::anyhow!("{why}"), ROLLBACK_UNDO_WARNING) {
                Ok(()) => {
                    on_board.borrow_mut().retain(|id| !ids.contains(id));
                    Ok(())
                }
                Err(after) => {
                    let message = after.to_string();
                    *rollback_failed.borrow_mut() = Some(after);
                    Err(anyhow::anyhow!(message))
                }
            }
        };

        // 1. The whole session in one commit; every trial runs on its text.
        let mut kept_ids: Vec<String> = Vec::new();
        let mut decision = verdict::Decision::default();
        let mut final_text = before.clone();
        let mut final_report = baseline.clone();
        let mut final_json = baseline_json.clone();
        if !with_routes.is_empty() {
            let created = import(&with_routes, "Import Freerouting SES")?;
            let ids: Vec<String> = created.iter().map(|(id, _)| id.clone()).collect();
            let checked = (|| -> anyhow::Result<(String, verdict::Decision, Option<(BTreeSet<String>, cli::DrcReport, String)>)> {
                read_back(&with_routes)?;
                let full_text = client.save_document_to_string_in(document.clone())?;
                let created_map: std::collections::HashMap<String, String> = created.iter().cloned().collect();
                let full_tree = konnect_sexp::parse_sexp(&full_text).context("parse the imported board")?;
                let new_teardrops = new_teardrop_zones(&before, &full_tree);
                let mut trial = LiveTrial {
                    full_text: &full_text,
                    created: &created_map,
                    baseline: &baseline,
                    before_nets: &before_nets,
                    board: &board_for_ipc,
                    cli_path: &cli_path,
                    refill: plan.refill_zones,
                    runtime: &runtime,
                    last: None,
                    new_teardrops: &new_teardrops,
                    intent: &intent,
                    plane_nets: &plane_nets,
                    plane_before: &plane_before,
                };
                let decision = match accept {
                    Accept::All => {
                        let (report, json) = runtime.block_on(drc_with_project_rules(&cli_path, &board_for_ipc, &full_text, plan.refill_zones))?;
                        let added = new_drc_errors(&baseline, &report);
                        if !added.is_empty() {
                            let tree = konnect_sexp::parse_sexp(&full_text).context("parse the imported board")?;
                            let mut item_nets = before_nets.clone();
                            item_nets.extend(verdict::item_nets(&tree));
                            let blame = verdict::attribute_errors(&added, &created_map, &with_routes, &item_nets);
                            let by_net = blame.by_net.iter().map(|(net, errors)| format!("{net}: {}", errors.len())).collect::<Vec<_>>().join(", ");
                            anyhow::bail!(
                                "the routes add DRC errors ({}); the import was rolled back. Errors by net: {}. \
                                 accept 'per_net' keeps the nets that add none",
                                describe_new_errors(&added),
                                if by_net.is_empty() { "none attributable".to_string() } else { by_net }
                            );
                        }
                        let unconnected = verdict::unconnected_by_net(&report, &before_nets).unwrap_or_default();
                        if with_routes.iter().any(|n| plane_nets.contains(n)) {
                            let tree = konnect_sexp::parse_sexp(&full_text).context("parse the imported board")?;
                            let fails = plane_judgement(&tree, &intent, &plane_before, &with_routes);
                            if !fails.is_empty() {
                                anyhow::bail!(
                                    "the routes join plane pads against the own-via rule ({}); the import was rolled back. \
                                     Fan those pads out to their plane (fanout_to_plane), or use accept 'per_net', which drops these nets and keeps the rest",
                                    fails.iter().map(|(net, pads)| format!("{net}: {}", pads.join(", "))).collect::<Vec<_>>().join("; ")
                                );
                            }
                        }
                        trial.last = Some((with_routes.clone(), report, json));
                        verdict::Decision {
                            accepted: with_routes.clone(),
                            rounds: 1,
                            trials: 1,
                            accepted_trial: Some(verdict::TrialResult { blame: Default::default(), unconnected, plane_fails: BTreeMap::new() }),
                            ..Default::default()
                        }
                    }
                    Accept::PerNet => {
                        let mut decided = verdict::decide(
                            &units,
                            &unconnected_before,
                            verdict::DecideOptions { require_complete, max_rounds: MAX_IMPORT_ROUNDS, max_bisection_trials: bisection_budget(units.len()) },
                            &mut trial,
                        )?;
                        decided.rejected.extend(orphaned.clone());
                        decided
                    }
                };
                let last = trial.last.take();
                Ok((full_text, decision, last))
            })();
            let (full_text, decided, last) = match checked {
                Ok(checked) => checked,
                Err(error) => {
                    rollback(&ids, &format!("SES import failed ({error:#})"))?;
                    return Err(error.context("rolled back: the board is exactly as before"));
                }
            };
            decision = decided;
            if decision.accepted == with_routes {
                // Everything kept: the trial import stays as it is.
                let (nets, report, json) = last.context("no trial of the accepted nets")?;
                debug_assert_eq!(nets, decision.accepted);
                final_text = full_text;
                final_report = report;
                final_json = json;
                kept_ids = ids;
            } else {
                // 2. Drop the trial import, 3. re-import only the kept nets.
                step.set("drop_rejected_nets");
                rollback(&ids, "dropping the rejected nets")?;
                step.set("reimport_check");
                if !decision.accepted.is_empty() {
                    let label = verdict::undo_plan(decision.accepted.len(), with_routes.len()).last_entry;
                    let created = import(&decision.accepted, &label)?;
                    let ids: Vec<String> = created.iter().map(|(id, _)| id.clone()).collect();
                    let confirmed = (|| -> anyhow::Result<(String, cli::DrcReport, String)> {
                        read_back(&decision.accepted)?;
                        let text = client.save_document_to_string_in(document.clone())?;
                        let (report, json) = runtime.block_on(drc_with_project_rules(&cli_path, &board_for_ipc, &text, plan.refill_zones))?;
                        // The re-import must reproduce its trial: no new
                        // error the kept nets' trial did not have.
                        let tree = konnect_sexp::parse_sexp(&text).context("parse the re-imported board")?;
                        let mut item_nets = before_nets.clone();
                        item_nets.extend(verdict::item_nets(&tree));
                        let added = new_drc_errors(&baseline, &report);
                        let created_map: std::collections::HashMap<String, String> = created.iter().cloned().collect();
                        let blame = verdict::attribute_errors(&added, &created_map, &decision.accepted, &item_nets);
                        let trial_blame = decision.accepted_trial.as_ref().map(|t| t.blame.clone()).unwrap_or_default();
                        if blame.unattributed.len() > trial_blame.unattributed.len()
                            || blame.by_net.values().map(Vec::len).sum::<usize>() > trial_blame.by_net.values().map(Vec::len).sum::<usize>()
                        {
                            anyhow::bail!(
                                "the re-import of the kept nets has DRC errors its trial did not have ({})",
                                describe_new_errors(&added)
                            );
                        }
                        // Nor more open connections, on a kept net or elsewhere.
                        let unconnected = verdict::unconnected_by_net(&report, &item_nets)
                            .context("the re-import's DRC reports no unconnected items")?;
                        let trial_unconnected = decision.accepted_trial.as_ref().map(|t| t.unconnected.clone()).unwrap_or_default();
                        if let Some(regression) = verdict::reimport_regression(&unconnected, &trial_unconnected, &unconnected_before, &decision.accepted) {
                            anyhow::bail!("the re-import of the kept nets does not match its trial: {regression}");
                        }
                        Ok((text, report, json))
                    })();
                    match confirmed {
                        Ok((text, report, json)) => {
                            final_text = text;
                            final_report = report;
                            final_json = json;
                            kept_ids = ids;
                        }
                        Err(error) => {
                            rollback(&ids, &format!("SES import failed ({error:#})"))?;
                            return Err(error.context("rolled back: the board is exactly as before"));
                        }
                    }
                }
            }
        }
        step.set("final_check");
        let final_tree = konnect_sexp::parse_sexp(&final_text).context("parse the final board")?;
        let mut final_nets = before_nets.clone();
        final_nets.extend(verdict::item_nets(&final_tree));
        let final_unconnected = match verdict::unconnected_by_net(&final_report, &final_nets) {
            Some(counts) => counts,
            None if accept == Accept::All => BTreeMap::new(),
            None => {
                if !kept_ids.is_empty() {
                    rollback(&kept_ids, "the final DRC reports no unconnected items")?;
                }
                anyhow::bail!("the final DRC reports no unconnected items, so the kept nets cannot be verified; nothing was imported");
            }
        };

        let mut outcomes: BTreeMap<String, NetOutcome> = BTreeMap::new();
        let copper = verdict::copper_by_net(&final_tree);

        for net in &with_routes {
            let r = routes_of(net);
            let was = unconnected_before.get(net).copied().unwrap_or(0);
            let base = NetOutcome {
                net: net.clone(),
                status: "imported",
                reason: None,
                tracks: r.map_or(0, |r| r.tracks),
                arcs: r.map_or(0, |r| r.arcs),
                vias: r.map_or(0, |r| r.vias),
                session_length_mm: round3(r.map_or(0.0, |r| r.length_mm)),
                unconnected_before: Some(was),
                unconnected_after: None,
                complete: None,
                decided_by: None,
                new_drc_errors: Vec::new(),
                board_length_mm: None,
                board_vias: None,
            };
            let outcome = match decision.rejected.get(net) {
                Some(rejection) => NetOutcome {
                    status: "rejected",
                    reason: Some(rejection.reason.clone()),
                    unconnected_after: rejection.unconnected_after,
                    complete: rejection.unconnected_after.map(|n| n == 0),
                    decided_by: Some(rejection.by),
                    new_drc_errors: rejection.errors.clone(),
                    ..base
                },
                None => {
                    let now = final_unconnected.get(net).copied().unwrap_or(0);
                    let (length, vias) = copper.get(net).copied().unwrap_or((0.0, 0));
                    NetOutcome {
                        unconnected_after: Some(now),
                        complete: Some(now == 0),
                        board_length_mm: Some(round3(length)),
                        board_vias: Some(vias),
                        ..base
                    }
                }
            };
            outcomes.insert(net.clone(), outcome);
        }
        // Nets the group or the filter asked for that the session left empty.
        let asked: BTreeSet<String> = net_filter
            .clone()
            .or_else(|| plan.routing_group.clone().map(|nets| nets.into_iter().collect()))
            .unwrap_or_default();
        let missing: Vec<&String> = asked.iter().filter(|net| !outcomes.contains_key(*net)).collect();
        for net in missing {
            let was = unconnected_before.get(net).copied().unwrap_or(0);
            let now = final_unconnected.get(net).copied().unwrap_or(0);
            outcomes.insert(net.clone(), NetOutcome {
                net: net.clone(),
                status: "no_routes",
                reason: Some(if now == 0 {
                    "the session has no new copper for it; it is already connected".to_string()
                } else {
                    "the session has no new copper for it: the router did not route it".to_string()
                }),
                tracks: 0,
                arcs: 0,
                vias: 0,
                session_length_mm: 0.0,
                unconnected_before: Some(was),
                unconnected_after: Some(now),
                complete: Some(now == 0),
                decided_by: None,
                new_drc_errors: Vec::new(),
                board_length_mm: None,
                board_vias: None,
            });
        }

        // The files last, each created atomically; a failure removes what was
        // written and takes the import back off the board.
        step.set("write_outputs");
        let written = write_import_outputs(&candidate_for_ipc, &final_text, &drc_output_for_ipc, &final_json);
        if let Err(error) = written {
            if !kept_ids.is_empty() {
                rollback(&kept_ids, &format!("writing the result failed ({error:#})"))?;
            }
            return Err(error.context("rolled back: the board is exactly as before"));
        }
        let imported: Vec<&NetOutcome> = outcomes.values().filter(|o| o.status == "imported").collect();
        let groups_used: Vec<serde_json::Value> = units
            .iter()
            .filter(|unit| unit.len() > 1)
            .map(|unit| {
                let sources: BTreeSet<&str> =
                    groups.iter().filter(|(g, _)| g.iter().any(|n| unit.contains(n))).map(|(_, s)| *s).collect();
                json!({ "nets": unit, "from": sources })
            })
            .collect();
        let after_text = client.save_document_to_string_in(document.clone()).ok();
        Ok(ApplyEvidence {
            source_sha256: plan.source_sha256.clone(),
            session_id: plan.session_id.clone(),
            track_count: imported.iter().map(|o| o.tracks).sum(),
            arc_count: imported.iter().map(|o| o.arcs).sum(),
            via_count: imported.iter().map(|o| o.vias).sum(),
            created_count: kept_ids.len(),
            preserved_locked_track_count: plan.locked_track_count,
            preserved_locked_via_count: plan.locked_via_count,
            existing_routing_fixed: plan.existing_routing_fixed,
            drc_errors: drc_errors_by_rule(&final_report).values().sum(),
            drc_warnings: final_report.violations.iter().filter(|v| v.severity != "error").count(),
            baseline_drc_errors: drc_errors_by_rule(&baseline).values().sum(),
            unconnected_items: final_report.unconnected_items.as_ref().map_or(0, Vec::len),
            schematic_parity_violations: final_report.schematic_parity.as_ref().map_or(0, Vec::len),
            refill_zones: plan.refill_zones,
            nets: outcomes.into_values().collect(),
            unconnected_by_net: final_unconnected,
            job_nets: plan.job_nets.iter().cloned().collect(),
            rounds: decision.rounds,
            trials: decision.trials,
            undo: verdict::undo_plan(decision.accepted.len(), with_routes.len()),
            groups: groups_used,
            board_after_sha256: after_text.as_ref().map(|t| crate::tools::route_log::sha256_hex(t)),
            board_before_sha256: Some(crate::tools::route_log::sha256_hex(&before)),
            routing_quality: after_text.as_deref().and_then(|t| konnect_sexp::parse_sexp(t).ok()).map(|tree| {
                let mut q = crate::tools::route_quality::route_quality(&tree, 1000);
                let imported: BTreeSet<&String> = decision.accepted.iter().collect();
                let nets: Vec<serde_json::Value> = q["nets"].as_array().into_iter().flatten().filter(|n| n["net"].as_str().is_some_and(|name| imported.iter().any(|i| i.as_str() == name))).take(12).cloned().collect();
                q["nets"] = json!(nets);
                q["note"] = json!("whole-board counts; nets lists the imported nets with jogs, acute joints or back-tracks: tidy_routes (dry run first) straightens unlocked copper under the DRC gate");
                q
            }).unwrap_or(serde_json::Value::Null),
            degenerate_wires_dropped: plan.degenerate_wires_dropped,
            outside_job: plan.outside_job.clone(),
            // The board before the import, as a checkpoint (Pass 28, F2).
            checkpoint: if kept_ids.is_empty() { None } else { crate::tools::board_history::write_checkpoint(&board_for_ipc, &before, "before-import", "live").ok() },
            // Pass 34 final check N1: each offered rung's basis on the board
            // this import left, for the ladder's end basis.
            rung_end_bases: after_text.as_deref().map(|t| crate::tools::routability::ladder::import_end_bases(&crate::tools::route_log::read(&board_for_ipc), t)).unwrap_or_default(),
            // Re-check RN1: the same rungs on the board before the import.
            rung_before_bases: crate::tools::routability::ladder::import_before_bases(&crate::tools::route_log::read(&board_for_ipc), &before),
            // Re-check 2 (RN3): the step's rip nets' copper before the import.
            rip_copper: crate::tools::routability::ladder::import_rip_copper(&crate::tools::route_log::read(&board_for_ipc), &before),
            // Review M2: the rest of each offered rung's job.
            rung_rest_bases: crate::tools::routability::ladder::import_rest_bases(&crate::tools::route_log::read(&board_for_ipc), &before),
        })
        };
        match run() {
            Ok(evidence) => Ok(Ok(evidence)),
            Err(error) => {
                if let Some(after) = rollback_failed.borrow_mut().take() {
                    return Ok(Err(after));
                }
                if !on_board.borrow().is_empty() {
                    return Ok(Err(konnect_ipc::AfterCommitFailure::from_error(step.get(), &error)));
                }
                Err(error)
            }
        }
    })
    .await?;

    match result {
        Ok(Err(after)) => Ok(crate::tools::commit_outcome::after_commit_reply(
            "apply_specctra_ses",
            "the import's KiCad commits (1 to 4 undo entries)",
            &after,
            json!({}),
        )),
        Err(failure @ (konnect_ipc::IpcFailure::Uncertain(_) | konnect_ipc::IpcFailure::Recovered(_))) => {
            Ok(crate::tools::commit_outcome::live_failure_reply("apply_specctra_ses", "refused", &failure))
        }
        Ok(Ok(evidence)) => {
            let count = |status: &str| evidence.nets.iter().filter(|o| o.status == status).count();
            let complete = evidence.nets.iter().filter(|o| o.status == "imported" && o.complete == Some(true)).count();
            // Pass 35 (eth board run 2026-12-03): every job net still open,
            // as the route log records it (`import_still_open`), also one the
            // session had no wire for (/PROBE_RST, /PROBE_SWDIO were in no
            // row, and the reply said nothing was open).
            let still_open = import_still_open(&evidence.nets, &evidence.unconnected_by_net, &evidence.job_nets);
            let mut next_step = import_next_step(evidence.created_count, &still_open, evidence.refill_zones);
            if let Some(warning) = &evidence.undo.warning {
                next_step.push(' ');
                next_step.push_str(warning);
            }
            if evidence.degenerate_wires_dropped > 0 {
                next_step.push_str(&format!(
                    " {} session wire(s) shorter than 10 µm (the router's pad snaps, not routes) were dropped.",
                    evidence.degenerate_wires_dropped
                ));
            }
            if !evidence.outside_job.anomalies.is_empty() {
                let nets: BTreeSet<&str> = evidence.outside_job.anomalies.iter().filter_map(|a| a["net"].as_str()).collect();
                next_step.push_str(&format!(
                    " The session held {} item(s) on net(s) outside the job ({}) that match no copper on the board: they were not imported (outside_job.anomalies).",
                    evidence.outside_job.anomalies.len(),
                    nets.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
            // Pass 28, Low 4: nets the session had nothing for and that were
            // already connected are a count and their names, not a row each.
            let (already, rows): (Vec<&NetOutcome>, Vec<&NetOutcome>) =
                evidence.nets.iter().partition(|o| o.status == "no_routes" && o.unconnected_before.unwrap_or(1) == 0 && o.unconnected_after.unwrap_or(0) == 0);
            let already_names: Vec<&str> = already.iter().map(|o| o.net.as_str()).collect();
            // The route log records what was actually routed and what is
            // still open (Pass 27 review P2): check_routability reads it.
            let imported: Vec<String> = evidence.nets.iter().filter(|o| o.status == "imported").map(|o| o.net.clone()).collect();
            // Pass 32 review M2: every job net still open on the board, also a
            // rejected one or one the router gave no route (/CC2 and a USB
            // half on the module), not only the imported-but-incomplete.
            let log_note = crate::tools::route_log::append(
                &board,
                import_event((job_seed, job_scope), crate::tools::route_log::Event {
                    nets: imported,
                    open_nets: still_open.clone(),
                    board_sha256: evidence.board_after_sha256.clone(),
                    before_sha256: evidence.board_before_sha256.clone(),
                    undo_entries: Some(evidence.undo.entries_added),
                    undo_last_entry: Some(evidence.undo.last_entry.clone()),
                    checkpoint: evidence.checkpoint.clone(),
                    // Pass 34 final check N1.
                    rung_end_bases: evidence.rung_end_bases.clone(),
                    rung_before_bases: evidence.rung_before_bases.clone(),
                    rip_copper: evidence.rip_copper.clone(),
                    // Pass 35 review M2.
                    rung_rest_bases: evidence.rung_rest_bases.clone(),
                    ..Default::default()
                }),
            )
            .err()
            .map(|error| format!("the route log could not be written ({error:#})"));
            Ok(CallToolResult::json(&json!({
            "success": true,
            "next_step": next_step,
            "route_log_note": log_note,
            "checkpoint_before": evidence.checkpoint,
            "method": "strict_atomic_kicad_ipc_import",
            "accept": if accept == Accept::PerNet { "per_net" } else { "all" },
            "board": board,
            "candidate_output_path": candidate,
            "source_overwritten": false,
            "undo_description": evidence.undo.last_entry,
            "undo": evidence.undo,
            "source_sha256": evidence.source_sha256,
            "session_id": evidence.session_id,
            "track_count": evidence.track_count,
            "arc_count": evidence.arc_count,
            "via_count": evidence.via_count,
            "created_count": evidence.created_count,
            "preserved_locked_routing": {
                "tracks": evidence.preserved_locked_track_count,
                "vias": evidence.preserved_locked_via_count,
                "all_existing_fixed": evidence.existing_routing_fixed
            },
            "ipc_readback": "exact_count_match",
            "summary": {
                "nets_imported": count("imported"),
                "nets_complete": complete,
                "nets_incomplete": count("imported") - complete,
                "nets_rejected": count("rejected"),
                "nets_without_routes": count("no_routes"),
                "rounds": evidence.rounds,
                "trial_drcs": evidence.trials,
                "degenerate_wires_dropped": evidence.degenerate_wires_dropped,
                "outside_job": evidence.outside_job,
                "verified_by": "KiCad DRC of the board with the routes (unconnected items per net), not the router's log"
            },
            "groups": evidence.groups,
            // Pass 35: the job nets still open after the import (what the
            // route log records), and the job's routing-order sample.
            "still_open": still_open,
            "job": { "scope": job_scope, "order_seed": job_seed },
            "nets": rows,
            "already_connected_without_routes": {"count": already_names.len(), "nets": already_names},
            "unconnected_by_net": evidence.unconnected_by_net,
            "routing_quality": evidence.routing_quality,
            "drc": {
                // Errors and unconnected items only: warnings (silkscreen,
                // library drift) and schematic parity never made this true.
                "clean": evidence.drc_errors == 0 && evidence.unconnected_items == 0,
                "errors": evidence.drc_errors,
                "errors_before_import": evidence.baseline_drc_errors,
                "warnings": evidence.drc_warnings,
                "rules": "project .kicad_pro / .kicad_dru",
                "unconnected_items": evidence.unconnected_items,
                "schematic_parity_violations": evidence.schematic_parity_violations,
                "zones_refilled": evidence.refill_zones
            }
        })))
        }
        Err(failure) => {
            // Refused before any route reached the board, or rolled back
            // with proof: the board does not hold the import.
            let mut reason = failure.message().to_string();
            if reason.contains("rolled back") {
                reason.push_str(ROLLBACK_UNDO_WARNING);
            }
            Ok(crate::tools::commit_outcome::with_outcome(
                CallToolResult::error_kind(
                    ToolErrorKind::HandlerError {
                        reason: reason.clone(),
                    },
                    format!("Specctra SES import refused or rolled back: {reason}"),
                ),
                konnect_ipc::CommitOutcome::NotCommitted,
            ))
        }
    }
}

/// Appended to a rolled-back import's error: the board is as before, but its
/// undo history is not.
const ROLLBACK_UNDO_WARNING: &str = " The undo history now holds this call's import and rollback commits \
     (2 to 4 entries): one Ctrl-Z re-creates rolled-back routes, so do not undo past the state before this call.";

/// `add_copper_pour` is an alias of `add_zone`; both build the same zone
/// through [`crate::tools::pcb_board::add_zone_impl`]. They were two
/// near-identical copies that had already drifted (different `min_width`
/// defaults, and the #192 net-lookup bug had to be fixed twice).
async fn handle_add_copper_pour(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    crate::tools::pcb_board::add_zone_impl(args, ctx).await
}

async fn handle_delete_trace(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let uuid = match require_str(args, "uuid") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };

    let board_ipc = board.clone();
    let uuid_ipc = uuid.clone();
    let deleted = match with_board_ipc_classified(ctx, &board, move |client, _| {
        client.delete_trace_segment_verified(&board_ipc, &uuid_ipc)
    })
    .await?
    {
        Ok(Ok(deleted)) => deleted,
        // Review 2b2 L-1: the typed commit outcome.
        Ok(Err(after)) => {
            return Ok(crate::tools::commit_outcome::after_commit_reply(
                "delete_trace",
                &format!("trace segment {uuid} deleted, one KiCad undo step"),
                &after,
                json!({"uuid": uuid}),
            ))
        }
        Err(failure) => return Ok(crate::tools::commit_outcome::live_failure_reply("delete_trace", "failed", &failure)),
    };

    let Some(trace) = deleted else {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::StaleTarget {
                target: uuid,
                reason: "the UUID is not an observed trace segment on the requested board"
                    .to_string(),
            },
            "The requested UUID is not a trace segment on the requested board. No board item was deleted.",
        ));
    };

    Ok(CallToolResult::json(&json!({
        "deleted_uuid": trace.uuid,
        "deleted_type": "trace_segment",
        "preimage": {
            "uuid": trace.uuid,
            "net": trace.net_name,
            "layer": trace.layer,
            "width": trace.width,
            "from": { "x": trace.start.x, "y": trace.start.y },
            "to": { "x": trace.end.x, "y": trace.end.y }
        },
        "postcondition": "absent_from_trace_readback"
    })))
}

#[cfg(test)]
mod delete_trace_tests {
    use super::*;
    use crate::tools::pcb_board::board_mock::{ctx_talking_to, spawn_kicad_holding_board};
    use konnect_ipc::gen::kiapi;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn non_trace_and_missing_uuids_refuse_before_delete_items() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("target.kicad_pcb");
        let original = b"(kicad_pcb (version 20260206))";
        std::fs::write(&board, original).unwrap();
        let delete_count = Arc::new(Mutex::new(0usize));
        let delete_count_in_mock = delete_count.clone();
        let server = spawn_kicad_holding_board(&board, move |command| {
            if command.type_url.ends_with("GetItems") {
                return Some(konnect_ipc::builders::pack_any(
                    &kiapi::common::commands::GetItemsResponse {
                        header: None,
                        status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                        items: vec![],
                    },
                    "kiapi.common.commands.GetItemsResponse",
                ));
            }
            if command.type_url.ends_with("DeleteItems") {
                *delete_count_in_mock.lock().unwrap() += 1;
                return Some(konnect_ipc::builders::pack_any(
                    &kiapi::common::commands::DeleteItemsResponse {
                        header: None,
                        status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                        deleted_items: vec![],
                    },
                    "kiapi.common.commands.DeleteItemsResponse",
                ));
            }
            None
        });

        let ctx = ctx_talking_to(server.address().to_string());
        for uuid in ["via-1", "zone-1", "graphic-1", "footprint-1", "missing-1"] {
            let result = handle_delete_trace(
                &json!({ "board": board.to_string_lossy(), "uuid": uuid }),
                &ctx,
            )
            .await
            .unwrap();

            assert!(result.is_error, "{uuid} unexpectedly succeeded");
            assert_eq!(
                crate::mcp::error::extract_error_kind(&result).as_deref(),
                Some("stale_target"),
                "wrong error for {uuid}"
            );
        }
        assert_eq!(*delete_count.lock().unwrap(), 0);
        assert_eq!(std::fs::read(&board).unwrap(), original);
    }

    #[tokio::test]
    async fn success_reports_the_observed_trace_and_verified_postcondition() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("target.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb (version 20260206))").unwrap();
        let deleted = Arc::new(Mutex::new(false));
        let deleted_in_mock = deleted.clone();
        let mut track =
            konnect_ipc::builders::build_track("GND", 7, "F.Cu", 0.4, 1.0, 2.0, 3.0, 4.0);
        track.id = Some(kiapi::common::types::Kiid {
            value: "segment-1".to_string(),
        });
        let packed_track = konnect_ipc::builders::pack_any(&track, "kiapi.board.types.Track");
        let server = spawn_kicad_holding_board(&board, move |command| {
            if command.type_url.ends_with("GetItems") {
                let items = if *deleted_in_mock.lock().unwrap() {
                    vec![]
                } else {
                    vec![packed_track.clone()]
                };
                return Some(konnect_ipc::builders::pack_any(
                    &kiapi::common::commands::GetItemsResponse {
                        header: None,
                        status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                        items,
                    },
                    "kiapi.common.commands.GetItemsResponse",
                ));
            }
            if command.type_url.ends_with("DeleteItems") {
                *deleted_in_mock.lock().unwrap() = true;
                return Some(konnect_ipc::builders::pack_any(
                    &kiapi::common::commands::DeleteItemsResponse {
                        header: None,
                        status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                        deleted_items: vec![],
                    },
                    "kiapi.common.commands.DeleteItemsResponse",
                ));
            }
            None
        });

        let result = handle_delete_trace(
            &json!({ "board": board.to_string_lossy(), "uuid": "segment-1" }),
            &ctx_talking_to(server.address().to_string()),
        )
        .await
        .unwrap();

        assert!(!result.is_error);
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text result, got {other:?}"),
        };
        let body: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["deleted_uuid"], json!("segment-1"));
        assert_eq!(body["deleted_type"], json!("trace_segment"));
        assert_eq!(body["preimage"]["net"], json!("GND"));
        assert_eq!(body["preimage"]["layer"], json!("F.Cu"));
        assert_eq!(body["preimage"]["width"], json!(0.4));
        assert_eq!(body["preimage"]["from"], json!({ "x": 1.0, "y": 2.0 }));
        assert_eq!(body["preimage"]["to"], json!({ "x": 3.0, "y": 4.0 }));
        assert_eq!(body["postcondition"], json!("absent_from_trace_readback"));
    }
}

async fn handle_query_traces(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let net = args["net_name"].as_str().map(String::from);
    let layer = args["layer"].as_str().map(String::from);

    let tracks = ipc!(ctx, args, |c| {
        c.get_tracks(net.as_deref(), layer.as_deref())
    });

    let items: Vec<serde_json::Value> = tracks
        .iter()
        .map(|t| {
            json!({
                "uuid": t.uuid,
                "net": t.net_name, "layer": t.layer, "width": t.width,
                "x1": t.start.x, "y1": t.start.y,
                "x2": t.end.x,   "y2": t.end.y
            })
        })
        .collect();

    Ok(CallToolResult::json(
        &json!({ "count": items.len(), "traces": items }),
    ))
}

async fn handle_get_nets_list(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let nets = ipc!(ctx, args, |c| c.get_nets());
    let items: Vec<serde_json::Value> = nets
        .iter()
        .map(|n| json!({ "name": n.name, "netcode": n.netcode }))
        .collect();
    Ok(CallToolResult::json(
        &json!({ "count": items.len(), "nets": items }),
    ))
}

async fn handle_modify_trace(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let uuid = match require_str(args, "uuid") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let net_name = match require_str(args, "net_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let layer = match require_str(args, "layer") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let x1 = match require_f64(args, "x1") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y1 = match require_f64(args, "y1") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let x2 = match require_f64(args, "x2") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y2 = match require_f64(args, "y2") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let width = args["width"].as_f64().unwrap_or(0.25);

    let uuid_ipc = uuid.clone();
    let net_ipc = net_name.clone();
    let layer_ipc = layer.clone();
    // Review F-COMMIT1 sweep (round 3): the delete and the add are one
    // commit (one undo step), so a failed add drops the delete with it
    // instead of leaving the board without the track.
    ipc!(ctx, args, |c| c.run_commit("Modify trace", |c| {
        c.delete_track(&uuid_ipc)?;
        c.add_track(&net_ipc, &layer_ipc, width, x1, y1, x2, y2)
    }));
    Ok(CallToolResult::json(&json!({
        "modified_uuid": uuid,
        "net": net_name, "layer": layer, "width": width,
        "from": { "x": x1, "y": y1 }, "to": { "x": x2, "y": y2 }
    })))
}

/// The sibling `<project>.kicad_pro`, which is where KiCad ≥ 7 keeps net
/// classes. The board file has no netclass container at all — the pre-#190
/// code inserted `(netclass …)` as a direct child of `(kicad_pcb`, a token
/// pcbnew's parser rejects, so the board no longer loaded.
fn project_settings_path(board_path: &std::path::Path) -> std::path::PathBuf {
    board_path.with_extension("kicad_pro")
}

/// Load the project JSON, refusing (rather than inventing a file KiCad never
/// reads) when it is absent. Also returns the exact text it was parsed from,
/// the `expected` for a revision-checked save (#964).
#[allow(clippy::type_complexity)]
fn load_project_settings(
    board_path: &std::path::Path,
) -> anyhow::Result<Result<(std::path::PathBuf, serde_json::Value, String), CallToolResult>> {
    let pro = project_settings_path(board_path);
    if !pro.exists() {
        return Ok(Err(CallToolResult::error(format!(
            "No project file at {} — net classes live in the .kicad_pro since KiCad 7, \
             and a class written anywhere else is never read. Create the project \
             (KiCad: File > Save a Copy, or place the board inside a project) and retry.",
            pro.display()
        ))));
    }
    let text = std::fs::read_to_string(&pro)?;
    let settings: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", pro.display()))?;
    Ok(Ok((pro, settings, text)))
}

/// The netclass writers' guard. Saving the board in KiCad also rewrites the
/// project file from KiCad's own copy, so a netclass edit made here while it
/// holds the board is reported and then silently reverted (#791). Eeschema
/// rewrites it on save too and holds no board, so a project lock refuses as
/// well (#804). It runs before the read as well as the write: while KiCad
/// holds the project, the file can be older than what KiCad holds, so even an
/// answer that changes nothing would come from a stale copy.
async fn refuse_while_kicad_holds_the_project(
    ctx: &ToolContext,
    board_path: &std::path::Path,
) -> anyhow::Result<Option<CallToolResult>> {
    if let Some(refusal) =
        crate::tools::pcb_board::refuse_if_board_open_in_kicad(ctx, board_path, "netclass change")
            .await?
    {
        return Ok(Some(refusal));
    }
    Ok(crate::tools::pcb_board::refuse_if_project_locked_by_kicad(
        &project_settings_path(board_path),
        "netclass change",
    ))
}

/// Save the project JSON only while the file still holds `expected`, the
/// text `settings` was loaded from (#964). Returns a `conflict` result, with
/// the file left untouched, when something rewrote it in between.
fn save_project_settings(
    pro: &std::path::Path,
    operation: &str,
    expected: String,
    settings: &serde_json::Value,
) -> anyhow::Result<Option<CallToolResult>> {
    // KiCad's own writer emits 2-space-indented JSON with alphabetical keys;
    // serde_json's pretty printer matches both, so the diff stays minimal.
    crate::tools::pcb_board::write_project_if_unchanged(
        pro,
        operation,
        expected,
        format!("{}\n", serde_json::to_string_pretty(settings)?),
    )
}

/// The class every other class inherits from. `SetName` marks it on an exact
/// match (`netclass.h:96`), so casing matters.
const DEFAULT_CLASS_NAME: &str = "Default";

/// KiCad's own Default, field for field (`netclass.cpp:36-50`). Schematic
/// fields are mils, PCB fields mm.
///
/// A written Default replaces the one KiCad seeds rather than merging with it,
/// and nothing backfills it, so every key omitted here resolves from nothing.
/// Without `wire_width` that means no junction dots anywhere in the project,
/// silently (#326). See `docs/KICAD_NETCLASS_DEFAULTS.md`.
fn kicad_default_class() -> serde_json::Value {
    json!({
        // Ranks the Default last. A C++ int (`net_settings.cpp:69`), so not
        // widened past i32.
        "priority": i32::MAX,
        "schematic_color": "rgba(0, 0, 0, 0.000)",
        "pcb_color": "rgba(0, 0, 0, 0.000)",
        "tuning_profile": "",
        "wire_width": 6,
        "bus_width": 12,
        "line_style": 0,
        "clearance": 0.2,
        "track_width": 0.2,
        "via_diameter": 0.6,
        "via_drill": 0.3,
        "microvia_diameter": 0.3,
        "microvia_drill": 0.1,
        "diff_pair_width": 0.2,
        "diff_pair_gap": 0.25,
        "diff_pair_via_gap": 0.25
    })
}

async fn handle_create_netclass(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let name = match require_str(args, "name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    if let Some(refusal) = refuse_while_kicad_holds_the_project(ctx, &board_path).await? {
        return Ok(refusal);
    }
    // KiCad's key, this tool's argument name, and the value a *new* class
    // takes when the caller says nothing. The defaults belong to creation
    // only: folding them in before an update turned "widen HV's track" into a
    // silent reset of the clearance, drill and via size the caller had tuned.
    const FIELDS: [(&str, &str, f64); 4] = [
        ("clearance", "clearance", 0.2),
        ("track_width", "trace_width", 0.25),
        ("via_drill", "via_drill", 0.4),
        ("via_diameter", "via_diameter", 0.8),
    ];
    // Only the Default must be complete. Every other class may stay sparse.
    let is_default = name == DEFAULT_CLASS_NAME;

    let (pro, mut settings, project_text) = match load_project_settings(&board_path)? {
        Ok(v) => v,
        Err(refusal) => return Ok(refusal),
    };

    let net_settings = settings
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{}: top level is not a JSON object", pro.display()))?
        .entry("net_settings")
        .or_insert_with(
            || json!({ "classes": [], "meta": { "version": 5 }, "netclass_patterns": [] }),
        );
    let classes = net_settings
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{}: net_settings is not an object", pro.display()))?
        .entry("classes")
        .or_insert_with(|| json!([]));
    let classes = classes.as_array_mut().ok_or_else(|| {
        anyhow::anyhow!("{}: net_settings.classes is not an array", pro.display())
    })?;

    // KiCad keys classes by name; a second entry with the same name is
    // undefined in its dialog, so an existing class is updated in place.
    let mut changed = true;
    let mut backfilled: Vec<String> = Vec::new();
    let updated = if let Some(class) = classes.iter_mut().find(|c| c["name"] == json!(name)) {
        let before = class.clone();
        for (key, arg, _) in FIELDS {
            if let Some(value) = opt_f64(args, arg) {
                class[key] = json!(value);
            }
        }
        // KiCad backfills from the Default, never into it, so a Default left
        // incomplete by an older Konnect can only be repaired here. Absent
        // keys only: overwriting one already set is #220.
        if is_default {
            let complete = kicad_default_class();
            let seeded = complete
                .as_object()
                .expect("kicad_default_class builds an object");
            let class = class.as_object_mut().ok_or_else(|| {
                anyhow::anyhow!("{}: netclass '{name}' is not an object", pro.display())
            })?;
            for (key, value) in seeded {
                if class.get(key).is_none_or(|v| v.is_null()) {
                    class.insert(key.clone(), value.clone());
                    backfilled.push(key.clone());
                }
            }
        }
        changed = *class != before;
        true
    } else if is_default {
        // A partial write here erases KiCad's values rather than falling back
        // to them, so start from the full set.
        let mut class = kicad_default_class();
        class["name"] = json!(name);
        for (key, arg, _) in FIELDS {
            if let Some(value) = opt_f64(args, arg) {
                class[key] = json!(value);
            }
        }
        classes.push(class);
        false
    } else {
        // Sparse on purpose: a key omitted here resolves from the Default, so
        // writing the full set would sever that inheritance. -1 is what
        // KiCad's constructor gives every non-default class.
        let mut class = json!({ "name": name, "priority": -1 });
        for (key, arg, default) in FIELDS {
            class[key] = json!(opt_f64(args, arg).unwrap_or(default));
        }
        classes.push(class);
        false
    };
    // Report the class as it now stands rather than the arguments that came
    // in: on an update most of it was never named by the caller.
    let stored = classes
        .iter()
        .find(|c| c["name"] == json!(name))
        .cloned()
        .unwrap_or_else(|| json!({}));
    // Naming no value at all leaves the class exactly as it was, and so does
    // passing the values it already holds. Saving anyway would rewrite the
    // whole project file — the serialiser re-emits the document rather than
    // patching it — for a call that decided nothing.
    if changed {
        if let Some(conflict) =
            save_project_settings(&pro, "create_netclass", project_text, &settings)?
        {
            return Ok(conflict);
        }
    }

    let note = if backfilled.is_empty() {
        "Netclasses live in the project file; assign nets with assign_net_to_class. \
         KiCad reads the change on next project open."
            .to_string()
    } else {
        format!(
            "Repaired an incomplete Default netclass by adding {}. A Default missing \
             wire_width stops Eeschema placing junctions anywhere in the project; \
             reopen the project in KiCad to pick the change up. Netclasses live in the \
             project file; assign nets with assign_net_to_class.",
            backfilled.join(", ")
        )
    };
    Ok(CallToolResult::json(&json!({
        "created_netclass": name,
        "updated_existing": updated,
        "is_default": is_default,
        "clearance": stored["clearance"], "trace_width": stored["track_width"],
        "via_drill": stored["via_drill"], "via_diameter": stored["via_diameter"],
        "file": pro.display().to_string(),
        "note": note
    })))
}

/// KiCad's netclass patterns are wildcard expressions: `*` stands for any run
/// of characters including none, `?` for exactly one. A pattern carrying
/// neither is an exact name — which is the shape `assign_net_to_class` writes.
///
/// Iterative rather than recursive: a pattern is user data, and `*`-heavy input
/// makes the naive recursion blow the stack on names a real board can carry.
fn wildcard_matches(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = name.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    // Where to resume if the current `*` turns out to have consumed too little.
    let (mut star, mut retry) = (None, 0usize);

    while t < txt.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == txt[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = Some(p);
            retry = t;
            p += 1;
        } else if let Some(s) = star {
            // Backtrack: let the last `*` swallow one more character.
            p = s + 1;
            retry += 1;
            t = retry;
        } else {
            return false;
        }
    }
    // Trailing `*`s may still match the empty rest.
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

/// The four settings `create_netclass` writes, as (KiCad's key, this API's
/// name). Reported per class so a caller can see what a class holds before
/// overwriting it — the gap that made #220 hard to review.
///
/// A key absent from a named class means inheritance, not an unset value, so
/// these are reported resolved with `inherits` naming what came from the
/// Default (#326).
const NETCLASS_FIELDS: [(&str, &str); 4] = [
    ("clearance", "clearance"),
    ("track_width", "trace_width"),
    ("via_drill", "via_drill"),
    ("via_diameter", "via_diameter"),
];

/// Every distinct net the saved board names, sorted.
///
/// Read with `collect_net_keys`, not `find_all("net")` — KiCad 10 writes no
/// top-level net table at all, so a direct-children scan finds zero nets on
/// every current board and every pattern would match nothing.
fn saved_net_names(board_path: &std::path::Path) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(board_path)
        .map_err(|e| format!("board could not be read ({e})"))?;
    let tree =
        konnect_sexp::parse_sexp(&text).map_err(|e| format!("board could not be parsed ({e})"))?;
    let mut names: Vec<String> = konnect_sexp::net::collect_net_keys(&tree)
        .into_iter()
        .collect();
    names.sort();
    Ok(names)
}

async fn handle_get_netclasses(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let source = match BoardSource::from_args(args) {
        Ok(source) => source,
        Err(refusal) => return Ok(refusal),
    };
    let (pro, settings, _) = match load_project_settings(&board_path)? {
        Ok(v) => v,
        Err(refusal) => return Ok(refusal),
    };

    let classes = settings["net_settings"]["classes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let patterns = settings["net_settings"]["netclass_patterns"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    // Only the board nets have two possible sources. Definitions and patterns
    // are project-file facts KiCad's IPC API has no complete equivalent for, so
    // they are read from `.kicad_pro` either way and reported as such.
    let observation =
        board_source::read_board(ctx, &board_path, source, "net list", |client, document| {
            client.get_nets_in(document)
        })
        .await?;
    let (net_names, nets_source, nets_note, evidence) = match observation {
        board_source::BoardRead::Refused(refusal) => return Ok(refusal),
        board_source::BoardRead::Live(nets) => {
            // KiCad reports the unconnected pseudo-net as an empty name. It is
            // not a net a user has, and the saved-file reader drops it too.
            let mut names: Vec<String> = nets
                .into_iter()
                .map(|net| net.name)
                .filter(|name| !name.is_empty())
                .collect();
            names.sort();
            names.dedup();
            (
                names,
                board_source::FROM_IPC,
                "live board in KiCad, read over its IPC API; unsaved edits are included"
                    .to_string(),
                board_source::live_evidence(),
            )
        }
        board_source::BoardRead::Saved(why) => {
            let (names, source, note) = match saved_net_names(&board_path) {
                Ok(names) => (
                    names,
                    board_source::FROM_SAVED_BOARD,
                    format!("board file as last saved. {}", why.detail()),
                ),
                Err(reason) => (
                    Vec::new(),
                    board_source::FROM_UNAVAILABLE,
                    format!("{reason}; nets unavailable. {}", why.detail()),
                ),
            };
            (names, source, note, why.evidence())
        }
    };
    // Without a readable board the nets are unknown, not absent: the patterns
    // below that fit none of them are reported as null rather than all of them.
    let nets_readable = nets_source != board_source::FROM_UNAVAILABLE;

    // What an omitted key resolves to. A Default in the file is the whole
    // fallback, holes included; KiCad's seeded one applies only when the file
    // has none.
    let seeded = kicad_default_class();
    let effective_default = classes
        .iter()
        .find(|c| c["name"] == json!(DEFAULT_CLASS_NAME))
        .cloned()
        .unwrap_or_else(|| seeded.clone());

    let mut out = Vec::new();
    for class in &classes {
        let name = class["name"].as_str().unwrap_or_default().to_string();
        // KiCad's own fallback class. Its clearance explains DRC results that
        // no explicit class accounts for, so it is reported, not filtered.
        let is_default = name == "Default";

        let mine: Vec<&serde_json::Value> = patterns
            .iter()
            .filter(|p| p["netclass"].as_str() == Some(name.as_str()))
            .collect();
        let pattern_strings: Vec<String> = mine
            .iter()
            .filter_map(|p| p["pattern"].as_str().map(String::from))
            .collect();

        let mut matched: Vec<String> = net_names
            .iter()
            .filter(|net| pattern_strings.iter().any(|pat| wildcard_matches(pat, net)))
            .cloned()
            .collect();
        matched.sort();
        matched.dedup();

        let mut entry = json!({
            "name": name,
            "is_default": is_default,
            "priority": class["priority"],
            "patterns": pattern_strings,
            "matched_nets": matched,
        });
        let mut inherits: Vec<&str> = Vec::new();
        for (key, api) in NETCLASS_FIELDS {
            let own = class.get(key).filter(|v| !v.is_null());
            entry[api] = match own {
                Some(value) => value.clone(),
                None if !is_default => {
                    let inherited = effective_default[key].clone();
                    if !inherited.is_null() {
                        inherits.push(api);
                    }
                    inherited
                }
                None => serde_json::Value::Null,
            };
        }
        entry["inherits"] = json!(inherits);

        // Nothing backfills the Default, so a key missing here is missing
        // project-wide — and KiCad reports none of it.
        if is_default {
            let missing: Vec<&str> = seeded
                .as_object()
                .expect("kicad_default_class builds an object")
                .keys()
                .filter(|key| class.get(*key).is_none_or(|v| v.is_null()))
                .map(String::as_str)
                .collect();
            if !missing.is_empty() {
                entry["note"] = json!(format!(
                    "Incomplete Default: KiCad resolves these from nothing. Repair with \
                     create_netclass(name=\"Default\")."
                ));
            }
            entry["missing_fields"] = json!(missing);
        }
        out.push(entry);
    }

    // A pattern naming a class that does not exist does nothing in KiCad, and
    // is invisible in its dialog. Surfacing it here is the whole point of a
    // read tool: it is the state assign_net_to_class refuses to create but a
    // hand-edited or third-party project file can still hold.
    let orphan_patterns: Vec<serde_json::Value> = patterns
        .iter()
        .filter(|p| {
            let target = p["netclass"].as_str().unwrap_or_default();
            !classes.iter().any(|c| c["name"] == json!(target))
        })
        .cloned()
        .collect();

    // A pattern whose class exists but fits no net on the board is just as
    // silent in KiCad: the class governs nothing, and the dialog shows the
    // pattern beside the others. It is the usual trace of a renamed net, a
    // pattern written for another board, or a glob that never fitted the
    // net's real name. Until now the caller had to subtract `matched_nets`
    // from `patterns` by hand, and a class with three patterns and five nets
    // does not even say which pattern is the idle one. Reported in the shape
    // of the file, like `orphan_patterns`; a pattern with no class is an
    // orphan, not unmatched, so each is listed once. Without a readable board
    // the answer is unknown, and the field says so with null rather than an
    // empty list that would claim every pattern matched.
    let unmatched_patterns: serde_json::Value = if nets_readable {
        json!(patterns
            .iter()
            .filter(|p| {
                let target = p["netclass"].as_str().unwrap_or_default();
                let class_exists = classes.iter().any(|c| c["name"] == json!(target));
                class_exists
                    && p["pattern"]
                        .as_str()
                        .is_some_and(|pat| !net_names.iter().any(|net| wildcard_matches(pat, net)))
            })
            .cloned()
            .collect::<Vec<_>>())
    } else {
        serde_json::Value::Null
    };

    // Netclass membership is many-to-many: KiCad forms an aggregate class per
    // net, taking each property from the highest-priority class that sets it,
    // with Default filling what is left. Naming one winning class per net
    // would be a fiction, so the mapping is reported as it is.
    let mut body = json!({
        "file": pro.display().to_string(),
        "count": out.len(),
        "netclasses": out,
        "nets_on_board": net_names.len(),
        "nets_source": nets_note,
        "orphan_patterns": orphan_patterns,
        "unmatched_patterns": unmatched_patterns,
        "note": "A net can match several classes; KiCad then takes each property from the \
                 highest-priority class that sets it and falls back to Default. Lower \
                 priority numbers rank higher.",
    });
    board_source::provenance(
        &mut body,
        json!({
            "definitions": board_source::FROM_PROJECT_FILE,
            "patterns": board_source::FROM_PROJECT_FILE,
            "board_nets": nets_source,
            "matched_nets": board_source::FROM_DERIVED,
            // Computed from `patterns` and `board_nets`, like `matched_nets` —
            // but a null here is not a computation from an empty list, so it
            // is named for what it is.
            "unmatched_patterns": if nets_readable {
                board_source::FROM_DERIVED
            } else {
                board_source::FROM_UNAVAILABLE
            },
        }),
        evidence,
    );
    Ok(CallToolResult::json(&body))
}

async fn handle_assign_net_to_class(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let net_name = match require_str(args, "net_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let netclass = match require_str(args, "netclass") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    if let Some(refusal) = refuse_while_kicad_holds_the_project(ctx, &board_path).await? {
        return Ok(refusal);
    }

    let (pro, mut settings, project_text) = match load_project_settings(&board_path)? {
        Ok(v) => v,
        Err(refusal) => return Ok(refusal),
    };

    // The class must exist — a pattern naming an unknown class silently does
    // nothing in KiCad, which is exactly the failure shape #190 removed.
    let known: Vec<String> = settings["net_settings"]["classes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| c["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if !known.iter().any(|n| n == &netclass) {
        return Ok(CallToolResult::error(format!(
            "Netclass '{}' not found in {} — available: {}. Create it with create_netclass.",
            netclass,
            pro.display(),
            if known.is_empty() {
                "(none)".to_string()
            } else {
                known.join(", ")
            }
        )));
    }

    // Membership is a netclass_patterns entry; the exact net name is a valid
    // pattern. One pattern maps to one class, so a re-assignment moves the
    // entry rather than adding a competing one.
    let patterns = settings["net_settings"]
        .as_object_mut()
        .expect("checked above")
        .entry("netclass_patterns")
        .or_insert_with(|| json!([]));
    let patterns = patterns.as_array_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "{}: net_settings.netclass_patterns is not an array",
            pro.display()
        )
    })?;

    let mut previous_class: Option<String> = None;
    if let Some(entry) = patterns
        .iter_mut()
        .find(|p| p["pattern"] == json!(net_name))
    {
        if entry["netclass"] == json!(netclass) {
            return Ok(CallToolResult::json(&json!({
                "already_assigned": true,
                "net_name": net_name,
                "netclass": netclass,
                "file": pro.display().to_string()
            })));
        }
        previous_class = entry["netclass"].as_str().map(String::from);
        entry["netclass"] = json!(netclass);
    } else {
        patterns.push(json!({ "netclass": netclass, "pattern": net_name }));
    }
    if let Some(conflict) =
        save_project_settings(&pro, "assign_net_to_class", project_text, &settings)?
    {
        return Ok(conflict);
    }

    Ok(CallToolResult::json(&json!({
        "assigned": true,
        "net_name": net_name,
        "netclass": netclass,
        "previous_class": previous_class,
        "file": pro.display().to_string()
    })))
}

async fn handle_route_diff_pair(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let net_pos = match require_str(args, "net_pos") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let net_neg = match require_str(args, "net_neg") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let layer = args["layer"].as_str().unwrap_or("F.Cu").to_string();
    let x1 = match require_f64(args, "x1") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y1 = match require_f64(args, "y1") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let x2 = match require_f64(args, "x2") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y2 = match require_f64(args, "y2") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let width = args["width"].as_f64().unwrap_or(0.1);
    let gap = args["gap"].as_f64().unwrap_or(0.1);
    let offset = (gap + width) / 2.0;

    // Route two parallel traces offset perpendicular to the direction
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = (dx * dx + dy * dy).sqrt().max(1e-9);
    let perp_x = -dy / len * offset;
    let perp_y = dx / len * offset;

    let np_ipc = net_pos.clone();
    let nn_ipc = net_neg.clone();
    let layer_ipc = layer.clone();
    // Review F-COMMIT1 sweep (round 3): both traces in one commit, so a
    // failed second trace never leaves half a pair on the board.
    ipc!(ctx, args, |c| c.run_commit("Route differential pair", |c| {
        c.add_track(
            &np_ipc,
            &layer_ipc,
            width,
            x1 + perp_x,
            y1 + perp_y,
            x2 + perp_x,
            y2 + perp_y,
        )?;
        c.add_track(
            &nn_ipc,
            &layer_ipc,
            width,
            x1 - perp_x,
            y1 - perp_y,
            x2 - perp_x,
            y2 - perp_y,
        )
    }));

    Ok(CallToolResult::json(&json!({
        "net_pos": net_pos, "net_neg": net_neg,
        "layer": layer, "width": width, "gap": gap
    })))
}

/// Manual live acceptance gate for the final #337 undo boundary.
///
/// KiCad IPC can create a named commit but exposes no command that invokes the
/// editor's Undo action. This test therefore performs the complete import,
/// proves that routing appeared, and then waits for the operator to press
/// Ctrl+Z once in PCB Editor. It passes only when the exact pre-import IPC
/// snapshot returns. The UI action is test evidence; Konnect's runtime remains
/// IPC-only.
#[cfg(test)]
mod specctra_live_undo_test {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn response_json(result: &CallToolResult) -> serde_json::Value {
        match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => {
                serde_json::from_str(text).expect("handler returned JSON text")
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[test]
    fn created_route_items_must_return_unique_kicad_ids() {
        use konnect_ipc::gen::kiapi::board::types::{Track, Via};
        use konnect_ipc::gen::kiapi::common::types::Kiid;

        let track = Track {
            id: Some(Kiid {
                value: "track-id".into(),
            }),
            ..Default::default()
        };
        let via = Via {
            id: Some(Kiid {
                value: "via-id".into(),
            }),
            ..Default::default()
        };
        let items = vec![
            konnect_ipc::builders::pack_any(&track, "kiapi.board.types.Track"),
            konnect_ipc::builders::pack_any(&via, "kiapi.board.types.Via"),
        ];
        assert_eq!(
            created_route_item_ids(&items).unwrap(),
            ["track-id", "via-id"]
        );

        let duplicate = vec![items[0].clone(), items[0].clone()];
        assert!(created_route_item_ids(&duplicate)
            .unwrap_err()
            .to_string()
            .contains("duplicate"));
    }

    #[tokio::test]
    #[ignore = "requires a disposable locked fixture open in KiCad and one manual Ctrl+Z"]
    async fn one_undo_restores_the_exact_pre_import_board_snapshot() {
        let board = std::path::PathBuf::from(
            std::env::var_os("KONNECT_LIVE_SPECCTRA_BOARD")
                .expect("set KONNECT_LIVE_SPECCTRA_BOARD to the disposable open board"),
        )
        .canonicalize()
        .expect("resolve disposable board");
        let ipc_address = std::env::var("KICAD_API_SOCKET")
            .expect("set KICAD_API_SOCKET to the PCB Editor IPC endpoint");
        let kicad_cli = std::env::var("KICAD_CLI_PATH").unwrap_or_else(|_| "kicad-cli".into());
        let freerouting_jar = std::path::PathBuf::from(
            std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"),
        );
        let client = konnect_ipc::KiCadIpcClient::new(&ipc_address);
        let document = client.find_open_board(&board).expect("find open board");
        let before = client
            .save_document_to_string_in(document.clone())
            .expect("capture board before import");
        let rules = client
            .get_effective_routing_rules_in(document.clone())
            .expect("capture routing rules");
        let export = crate::specctra::export_dsn(&board, &before, &rules)
            .expect("export locked-routing fixture");

        let temp = tempfile::tempdir().expect("create output directory");
        let dsn = temp.path().join("board.dsn");
        let manifest = temp.path().join("board.dsn.konnect.json");
        let ses = temp.path().join("board.ses");
        let candidate = temp.path().join("board.freerouted.kicad_pcb");
        std::fs::write(&dsn, export.dsn).expect("write deterministic DSN");
        std::fs::write(&manifest, export.manifest).expect("write reverse manifest");
        crate::freerouting_mcp::route_local(
            &freerouting_jar,
            &dsn,
            &ses,
            &crate::freerouting_mcp::RouteSettings {
                max_passes: Some(20),
                optimizer_enabled: Some(false),
                freerouting_fanout: false,
                optimizer_improvement_threshold: None,
                optimizer_max_passes: None,
                pull_tight_accuracy: None,
                job_timeout_seconds: Some(120),
                poll_interval: Duration::from_secs(2),
                overall_timeout: Duration::from_secs(180),
            },
        )
        .await
        .expect("route deterministic DSN through local Freerouting MCP");
        let ctx = ToolContext::new(
            ServerConfig {
                kicad_cli,
                kicad_binary: String::new(),
                ipc_address: ipc_address.clone(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            Arc::new(ToolRouter::new()),
        );
        let result = handle_apply_specctra_ses(
            &json!({
                "board": board,
                "ses_path": ses,
                "manifest_path": manifest,
                "candidate_output_path": candidate
            }),
            &ctx,
        )
        .await
        .expect("apply handler returned");
        assert!(!result.is_error, "{}", response_json(&result));
        let body = response_json(&result);
        assert_eq!(body["success"], true);
        assert_eq!(body["undo_description"], "Import Freerouting SES");
        assert!(body["created_count"].as_u64().unwrap_or(0) > 0);

        let after = client
            .save_document_to_string_in(document.clone())
            .expect("capture board after import");
        assert_ne!(after, before, "import created no observable board change");
        eprintln!("LIVE_UNDO_READY: press Ctrl+Z once in PCB Editor");

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let observed = client
                .save_document_to_string_in(document.clone())
                .expect("observe board while waiting for undo");
            if observed == before {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "one Ctrl+Z did not restore the exact pre-import IPC snapshot within 60 seconds"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod add_net_format_tests {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use std::sync::Arc;

    fn test_ctx() -> ToolContext {
        ToolContext::new(
            ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            Arc::new(ToolRouter::new()),
        )
    }

    /// Runs add_net against a throwaway copy of `board` and returns the
    /// handler result together with the file as it stands afterwards, so a
    /// test can assert both what the caller was told and what was written.
    async fn add_net_to(board: &str) -> (CallToolResult, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("board.kicad_pcb");
        std::fs::write(&path, board).unwrap();
        let result = handle_add_net(
            &json!({ "board": path.to_str().unwrap(), "net_name": "NEWNET" }),
            &test_ctx(),
        )
        .await
        .expect("handler should return");
        let after = std::fs::read_to_string(&path).unwrap();
        (result, after)
    }

    fn text_of(result: &CallToolResult) -> String {
        match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        }
    }

    /// A KiCad 10 board has no net table at all, so there is nothing an insert
    /// can add. Writing one anyway is the "reports success, does nothing"
    /// pattern — the board would be unchanged in KiCad's eyes while the caller
    /// was told the net existed.
    #[tokio::test]
    async fn a_kicad_10_board_is_refused_rather_than_silently_edited() {
        let board = "(kicad_pcb\n\t(version 20260206)\n\
            \t(segment (start 0 0) (end 1 0) (net \"GND\"))\n)\n";
        let (result, after) = add_net_to(board).await;
        assert!(result.is_error, "must fail closed: {}", text_of(&result));
        assert_eq!(
            crate::mcp::error::extract_error_kind(&result).as_deref(),
            Some("unsupported_capability")
        );
        let msg = text_of(&result);
        assert!(msg.contains("KiCad 10"), "{msg}");
        assert!(msg.contains("route_trace"), "must point somewhere: {msg}");
        assert_eq!(after, board, "the board must not be touched");
    }

    /// Even with no net named anywhere, the format version still identifies a
    /// KiCad 10 board, and refusing is the safe direction when structure alone
    /// cannot say.
    #[tokio::test]
    async fn a_blank_kicad_10_board_is_refused_on_its_version() {
        let board = "(kicad_pcb\n\t(version 20260306)\n\t(generator \"pcbnew\")\n)\n";
        let (result, after) = add_net_to(board).await;
        assert!(result.is_error, "{}", text_of(&result));
        assert_eq!(after, board);
    }

    #[tokio::test]
    async fn a_legacy_board_still_gets_its_net() {
        let board = "(kicad_pcb\n  (version 20241229)\n  (net 0 \"\")\n  (net 1 \"GND\")\n)\n";
        let (result, after) = add_net_to(board).await;
        assert!(!result.is_error, "{}", text_of(&result));
        assert_eq!(
            after,
            "(kicad_pcb\n  (version 20241229)\n  (net 0 \"\")\n  (net 1 \"GND\")\n\t(net 2 \"NEWNET\")\n)\n"
        );
    }

    #[tokio::test]
    async fn an_existing_legacy_net_returns_its_id_without_writing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("board.kicad_pcb");
        let original = "(kicad_pcb\n\t(version 20241229)\n\t(net 0 \"\")\n\t(net 7 \"GND\")\n)\n";
        std::fs::write(&path, original).unwrap();

        let result = handle_add_net(
            &json!({ "board": path.to_str().unwrap(), "net_name": "GND" }),
            &test_ctx(),
        )
        .await
        .expect("handler should return");
        assert!(!result.is_error, "{}", text_of(&result));
        let body: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(body["net_id"], 7);
        assert_eq!(body["created"], false);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn a_new_legacy_net_escapes_its_name_and_preserves_crlf() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("board.kicad_pcb");
        let original = "(kicad_pcb\r\n\t(version 20241229)\r\n\t(net 0 \"\")\r\n)\r\n";
        std::fs::write(&path, original).unwrap();
        let result = handle_add_net(
            &json!({ "board": path.to_str().unwrap(), "net_name": "A\\\"B" }),
            &test_ctx(),
        )
        .await
        .expect("handler should return");
        assert!(!result.is_error, "{}", text_of(&result));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "(kicad_pcb\r\n\t(version 20241229)\r\n\t(net 0 \"\")\r\n\t(net 1 \"A\\\\\\\"B\")\r\n)\r\n"
        );
    }

    /// The old id was `content.matches("(net ").count()`, which counted every
    /// reference on every pad, segment and zone — so on any real board the
    /// "next" id collided with ids already in use.
    #[tokio::test]
    async fn the_next_id_is_one_past_the_highest_not_a_count_of_occurrences() {
        let board = "(kicad_pcb\n  (version 20241229)\n  (net 0 \"\")\n  (net 1 \"GND\")\n  \
            (net 7 \"VCC\")\n  (segment (start 0 0) (end 1 0) (net 7))\n  \
            (segment (start 1 0) (end 2 0) (net 7))\n)\n";
        let (result, after) = add_net_to(board).await;
        assert!(!result.is_error, "{}", text_of(&result));
        assert!(after.contains("(net 8 \"NEWNET\")"), "{after}");
    }

    /// A 9.99 development build wrote the legacy shape with a 2025 version
    /// number; treating it as KiCad 10 on the version alone would refuse a
    /// board that an insert works perfectly well on.
    #[tokio::test]
    async fn a_9_99_development_format_is_treated_as_legacy() {
        let board = "(kicad_pcb\n  (version 20250610)\n  (net 0 \"\")\n)\n";
        let (result, after) = add_net_to(board).await;
        assert!(!result.is_error, "{}", text_of(&result));
        assert!(after.contains("(net 1 \"NEWNET\")"), "{after}");
    }
}

/// Netclasses live in `<project>.kicad_pro` since KiCad 7, not the board.
/// The old handlers inserted a `(netclass …)` node into the `.kicad_pcb` —
/// as a direct child of `(kicad_pcb` on any modern board, a token pcbnew's
/// parser rejects outright, so the board no longer loaded (#190).
#[cfg(test)]
mod netclass_tests {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use std::sync::Arc;

    fn test_ctx() -> ToolContext {
        ToolContext::new(
            ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            Arc::new(ToolRouter::new()),
        )
    }

    const BOARD: &str = "(kicad_pcb\n\t(version 20250610)\n\t(generator \"pcbnew\")\n)\n";

    /// A board plus, optionally, the sibling `.kicad_pro` KiCad writes.
    fn fixture(with_project: bool) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("demo.kicad_pcb");
        std::fs::write(&board, BOARD).unwrap();
        if with_project {
            std::fs::write(
                dir.path().join("demo.kicad_pro"),
                serde_json::to_string_pretty(&json!({
                    "board": { "design_settings": {} },
                    "meta": { "filename": "demo.kicad_pro", "version": 3 }
                }))
                .unwrap(),
            )
            .unwrap();
        }
        (dir, board)
    }

    fn text_of(r: &CallToolResult) -> String {
        match r.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn project_json(board: &std::path::Path) -> serde_json::Value {
        let pro = board.with_extension("kicad_pro");
        serde_json::from_str(&std::fs::read_to_string(pro).unwrap()).unwrap()
    }

    async fn create(board: &std::path::Path, args: serde_json::Value) -> CallToolResult {
        let mut args = args;
        args["board"] = json!(board.to_str().unwrap());
        handle_create_netclass(&args, &test_ctx()).await.unwrap()
    }

    async fn assign(board: &std::path::Path, net: &str, class: &str) -> CallToolResult {
        handle_assign_net_to_class(
            &json!({ "board": board.to_str().unwrap(), "net_name": net, "netclass": class }),
            &test_ctx(),
        )
        .await
        .unwrap()
    }

    /// The board file is data KiCad refuses if a netclass node lands in it;
    /// the class must go into the project file and the board must not change
    /// by a single byte.
    #[tokio::test]
    async fn create_netclass_writes_the_project_file_and_leaves_the_board_alone() {
        let (_dir, board) = fixture(true);
        let result = create(
            &board,
            json!({ "name": "HV", "clearance": 0.5, "trace_width": 0.3 }),
        )
        .await;
        assert!(!result.is_error, "{}", text_of(&result));
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BOARD);

        let pro = project_json(&board);
        let classes = pro["net_settings"]["classes"].as_array().unwrap();
        let hv = classes
            .iter()
            .find(|c| c["name"] == "HV")
            .expect("HV class in net_settings.classes");
        assert_eq!(hv["clearance"], json!(0.5));
        assert_eq!(hv["track_width"], json!(0.3));
        assert_eq!(hv["via_diameter"], json!(0.8));
        assert_eq!(hv["via_drill"], json!(0.4));
        // The existing project content survives the edit.
        assert_eq!(pro["meta"]["filename"], json!("demo.kicad_pro"));
    }

    /// #326: a Default written with only the four PCB fields leaves KiCad's
    /// schematic side resolved from nothing — Eeschema silently refuses to
    /// place a junction anywhere in the project. KiCad replaces its own seeded
    /// default with whatever the file holds and backfills nothing into it, so
    /// the file must carry the whole class.
    #[tokio::test]
    async fn create_netclass_writes_the_default_class_complete() {
        let (_dir, board) = fixture(true);
        let result = create(&board, json!({ "name": "Default" })).await;
        assert!(!result.is_error, "{}", text_of(&result));

        let pro = project_json(&board);
        let default = pro["net_settings"]["classes"][0].clone();
        assert_eq!(default["wire_width"], json!(6), "{default}");
        assert_eq!(default["bus_width"], json!(12), "{default}");
        assert_eq!(default["line_style"], json!(0), "{default}");
        // KiCad's own values, not this tool's schema defaults: a written
        // Default replaces the seeded one, so anything else silently re-specs
        // the board's routing rules.
        assert_eq!(default["track_width"], json!(0.2), "{default}");
        assert_eq!(default["via_diameter"], json!(0.6), "{default}");
        assert_eq!(default["via_drill"], json!(0.3), "{default}");
        assert_eq!(default["priority"], json!(i32::MAX), "{default}");
        for key in ["schematic_color", "pcb_color", "tuning_profile"] {
            assert!(default.get(key).is_some(), "{key} missing from {default}");
        }
    }

    /// The caller still wins over KiCad's values on the Default.
    #[tokio::test]
    async fn create_netclass_lets_the_caller_override_the_default_class() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "Default", "trace_width": 0.35 })).await;

        let default = project_json(&board)["net_settings"]["classes"][0].clone();
        assert_eq!(default["track_width"], json!(0.35), "{default}");
        assert_eq!(default["wire_width"], json!(6), "{default}");
    }

    /// The repair path. A project written by an older Konnect already holds a
    /// four-field Default, and KiCad cannot recover it: `addMissingDefaults`
    /// fills other classes *from* the Default, never the Default itself. So
    /// the update path fills what is absent — and nothing else, or this
    /// reintroduces #220.
    #[tokio::test]
    async fn create_netclass_backfills_an_incomplete_default_without_touching_set_values() {
        let (_dir, board) = fixture(true);
        let pro_path = board.with_extension("kicad_pro");
        let mut pro = project_json(&board);
        pro["net_settings"] = json!({
            "classes": [{
                "name": "Default", "priority": 0,
                "clearance": 1.5, "track_width": 0.25,
                "via_drill": 0.4, "via_diameter": 0.8
            }],
            "meta": { "version": 5 },
            "netclass_patterns": []
        });
        std::fs::write(&pro_path, serde_json::to_string_pretty(&pro).unwrap()).unwrap();

        let result = create(&board, json!({ "name": "Default" })).await;
        assert!(!result.is_error, "{}", text_of(&result));

        let default = project_json(&board)["net_settings"]["classes"][0].clone();
        assert_eq!(default["wire_width"], json!(6), "{default}");
        assert_eq!(default["bus_width"], json!(12), "{default}");
        // Everything the file already stated survives, priority included:
        // absent is repaired, present is left alone.
        assert_eq!(default["clearance"], json!(1.5), "{default}");
        assert_eq!(default["track_width"], json!(0.25), "{default}");
        assert_eq!(default["priority"], json!(0), "{default}");

        let echoed: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        let note = echoed["note"].as_str().unwrap_or_default();
        assert!(note.contains("wire_width"), "{note}");
        assert!(!note.contains("clearance"), "{note}");
    }

    /// Only the Default carries the completeness requirement. A named class
    /// that omits a field inherits it, so writing the full set here would
    /// sever that inheritance and freeze the class against later edits to the
    /// Default.
    #[tokio::test]
    async fn create_netclass_leaves_a_named_class_sparse() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV", "clearance": 0.5 })).await;

        let hv = project_json(&board)["net_settings"]["classes"][0].clone();
        assert!(hv.get("wire_width").is_none(), "{hv}");
        assert!(hv.get("diff_pair_gap").is_none(), "{hv}");
        // KiCad's constructor gives every non-default class -1.
        assert_eq!(hv["priority"], json!(-1), "{hv}");
    }

    /// A project with no Default in its file keeps the one KiCad seeds at
    /// construction, which is complete. Inventing a Default alongside a named
    /// class would replace that healthy class with this tool's idea of it —
    /// the same failure as #326, wearing a different hat.
    #[tokio::test]
    async fn create_netclass_does_not_invent_a_default_alongside_a_named_class() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV" })).await;

        let classes = project_json(&board)["net_settings"]["classes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(classes.len(), 1, "{classes:?}");
        assert_eq!(classes[0]["name"], json!("HV"), "{classes:?}");
    }

    /// The name is what makes a class the default, not its place in the array:
    /// `SetName` sets `m_isDefault` on an exact match and the loader branches
    /// on that alone. A sparse class sitting at index 0 is ordinary.
    #[tokio::test]
    async fn create_netclass_treats_the_default_by_name_not_by_position() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV" })).await;
        create(&board, json!({ "name": "Default" })).await;

        let classes = project_json(&board)["net_settings"]["classes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(classes[0]["name"], json!("HV"), "{classes:?}");
        assert!(classes[0].get("wire_width").is_none(), "{classes:?}");
        assert_eq!(classes[1]["name"], json!("Default"), "{classes:?}");
        assert_eq!(classes[1]["wire_width"], json!(6), "{classes:?}");
    }

    /// No project file means nowhere KiCad would ever read the class from;
    /// inventing one risks orphan settings, so the tool refuses instead.
    #[tokio::test]
    async fn create_netclass_without_a_project_file_refuses_and_writes_nothing() {
        let (dir, board) = fixture(false);
        let result = create(&board, json!({ "name": "HV" })).await;
        assert!(result.is_error, "{}", text_of(&result));
        assert!(
            text_of(&result).contains("kicad_pro"),
            "{}",
            text_of(&result)
        );
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BOARD);
        assert!(!dir.path().join("demo.kicad_pro").exists());
    }

    /// Same name twice updates in place — KiCad keys classes by name and two
    /// entries with one name is undefined behaviour in its dialog.
    #[tokio::test]
    async fn create_netclass_updates_an_existing_class_in_place() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV", "clearance": 0.3 })).await;
        let second = create(&board, json!({ "name": "HV", "clearance": 0.6 })).await;
        assert!(!second.is_error, "{}", text_of(&second));

        let pro = project_json(&board);
        let classes = pro["net_settings"]["classes"].as_array().unwrap();
        assert_eq!(
            classes.iter().filter(|c| c["name"] == "HV").count(),
            1,
            "{classes:?}"
        );
        assert_eq!(classes[0]["clearance"], json!(0.6));
    }

    /// Re-running the tool is how a caller adjusts one setting of a class it
    /// already tuned. Every argument carries a schema default, so applying
    /// those defaults on an update silently reset the three settings the
    /// caller did not name — the clearance a board was routed to, gone on a
    /// call that only meant to widen a track.
    #[tokio::test]
    async fn create_netclass_leaves_settings_the_caller_did_not_name_alone() {
        let (_dir, board) = fixture(true);
        create(
            &board,
            json!({ "name": "HV", "clearance": 1.5, "trace_width": 0.5,
                    "via_drill": 0.45, "via_diameter": 0.85 }),
        )
        .await;
        let second = create(&board, json!({ "name": "HV", "trace_width": 0.9 })).await;
        assert!(!second.is_error, "{}", text_of(&second));

        let pro = project_json(&board);
        let hv = pro["net_settings"]["classes"][0].clone();
        assert_eq!(hv["track_width"], json!(0.9), "the named value changes");
        assert_eq!(hv["clearance"], json!(1.5), "{hv}");
        assert_eq!(hv["via_drill"], json!(0.45), "{hv}");
        assert_eq!(hv["via_diameter"], json!(0.85), "{hv}");

        // The result echoes the stored class, not the one argument passed.
        let echoed: serde_json::Value = serde_json::from_str(&text_of(&second)).unwrap();
        assert_eq!(echoed["clearance"], json!(1.5));
        assert_eq!(echoed["trace_width"], json!(0.9));
    }

    /// With the defaults gone from the update path, a call that names no value
    /// decides nothing — so it must not write. `save_project_settings`
    /// re-serialises the whole document rather than patching it, so saving
    /// anyway rewrites every line of the project file for a call that is, in
    /// effect, a read.
    #[tokio::test]
    async fn a_call_that_changes_nothing_leaves_the_project_file_untouched() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV", "clearance": 1.5 })).await;

        // Re-written by hand in a shape the serialiser would not produce, so
        // any save at all is visible in the bytes.
        let pro = board.with_extension("kicad_pro");
        let compact = serde_json::to_string(
            &serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&pro).unwrap())
                .unwrap(),
        )
        .unwrap();
        std::fs::write(&pro, &compact).unwrap();

        // Naming no value at all: a read.
        let result = create(&board, json!({ "name": "HV" })).await;
        assert!(!result.is_error, "{}", text_of(&result));
        assert_eq!(std::fs::read_to_string(&pro).unwrap(), compact);
        // It still reports what the class holds.
        let echoed: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(echoed["clearance"], json!(1.5));
        assert_eq!(echoed["updated_existing"], json!(true));

        // Naming the values it already holds: also nothing to decide.
        create(&board, json!({ "name": "HV", "clearance": 1.5 })).await;
        assert_eq!(std::fs::read_to_string(&pro).unwrap(), compact);

        // A real change still writes.
        create(&board, json!({ "name": "HV", "clearance": 0.9 })).await;
        assert_ne!(std::fs::read_to_string(&pro).unwrap(), compact);
    }

    /// A new class still gets the documented defaults for whatever the caller
    /// leaves out — the fix above must not turn creation into a partial class.
    #[tokio::test]
    async fn a_new_class_is_still_created_with_the_documented_defaults() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV" })).await;

        let hv = project_json(&board)["net_settings"]["classes"][0].clone();
        assert_eq!(hv["clearance"], json!(0.2), "{hv}");
        assert_eq!(hv["track_width"], json!(0.25), "{hv}");
        assert_eq!(hv["via_drill"], json!(0.4), "{hv}");
        assert_eq!(hv["via_diameter"], json!(0.8), "{hv}");
    }

    /// Membership is a netclass_patterns entry keyed by the exact net name.
    #[tokio::test]
    async fn assign_net_adds_a_pattern_once_and_can_move_it() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV" })).await;
        create(&board, json!({ "name": "LV" })).await;

        let first = assign(&board, "GND", "HV").await;
        assert!(!first.is_error, "{}", text_of(&first));
        let pro = project_json(&board);
        let patterns = pro["net_settings"]["netclass_patterns"].as_array().unwrap();
        assert_eq!(patterns.len(), 1);
        assert_eq!(patterns[0]["netclass"], json!("HV"));
        assert_eq!(patterns[0]["pattern"], json!("GND"));

        // Idempotent.
        let again = assign(&board, "GND", "HV").await;
        let body: serde_json::Value = serde_json::from_str(&text_of(&again)).unwrap();
        assert_eq!(body["already_assigned"], json!(true));
        let pro = project_json(&board);
        assert_eq!(
            pro["net_settings"]["netclass_patterns"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Reassigning moves the one entry rather than adding a second.
        let moved = assign(&board, "GND", "LV").await;
        let body: serde_json::Value = serde_json::from_str(&text_of(&moved)).unwrap();
        assert_eq!(body["previous_class"], json!("HV"), "{body}");
        let pro = project_json(&board);
        let patterns = pro["net_settings"]["netclass_patterns"].as_array().unwrap();
        assert_eq!(patterns.len(), 1);
        assert_eq!(patterns[0]["netclass"], json!("LV"));

        assert_eq!(std::fs::read_to_string(&board).unwrap(), BOARD);
    }

    /// A board whose nets are named the way KiCad 10 writes them: in place, on
    /// the items themselves, with no top-level net table anywhere.
    ///
    /// This shape is the whole point of the fixture. A board carrying the
    /// pre-10 `(net 1 "GND")` table would pass even a collector that only
    /// scans direct children of `(kicad_pcb …)` — and that collector reports
    /// zero nets on every board KiCad 10 saves.
    fn fixture_with_nets(nets: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
        let (dir, board) = fixture(true);
        let mut text = String::from("(kicad_pcb\n\t(version 20260206)\n\t(generator \"pcbnew\")\n");
        text.push_str("\t(footprint \"R_0402\"\n\t\t(layer \"F.Cu\")\n");
        for (i, n) in nets.iter().enumerate() {
            text.push_str(&format!(
                "\t\t(pad \"{}\" smd roundrect\n\t\t\t(at {} 0)\n\t\t\t(net \"{}\")\n\t\t)\n",
                i + 1,
                i,
                n
            ));
        }
        text.push_str("\t)\n");
        // The same nets appear again on copper — KiCad repeats the reference on
        // every item, and a collector that counts occurrences over-reports.
        for n in nets {
            text.push_str(&format!(
                "\t(segment (start 0 0) (end 1 0) (width 0.2) (layer \"F.Cu\") (net \"{n}\"))\n"
            ));
        }
        text.push_str(")\n");
        std::fs::write(&board, text).unwrap();
        (dir, board)
    }

    async fn get_classes(board: &std::path::Path) -> serde_json::Value {
        let result =
            handle_get_netclasses(&json!({ "board": board.to_str().unwrap() }), &test_ctx())
                .await
                .unwrap();
        assert!(!result.is_error, "{}", text_of(&result));
        serde_json::from_str(&text_of(&result)).unwrap()
    }

    #[test]
    fn wildcards_match_the_way_kicad_documents_them() {
        // An exact pattern — what assign_net_to_class writes.
        assert!(wildcard_matches("GND", "GND"));
        assert!(!wildcard_matches("GND", "GNDA"));
        // `*` spans any run, including none.
        assert!(wildcard_matches("HV_*", "HV_IN"));
        assert!(wildcard_matches("HV_*", "HV_"));
        assert!(!wildcard_matches("HV_*", "LV_IN"));
        assert!(wildcard_matches("*", "anything"));
        assert!(wildcard_matches("/Power/*", "/Power/VBUS"));
        // `?` is exactly one character.
        assert!(wildcard_matches("D?", "D0"));
        assert!(!wildcard_matches("D?", "D"));
        assert!(!wildcard_matches("D?", "D12"));
        // Backtracking: the first `*` must give characters back.
        assert!(wildcard_matches("*_P", "USB_D_P"));
        assert!(!wildcard_matches("*_P", "USB_D_N"));
        // A run of stars must not blow up or mis-answer.
        assert!(wildcard_matches("**a**", "xxaxx"));
    }

    /// The read path is the whole point of #222: what a class holds must be
    /// visible before create_netclass overwrites part of it.
    #[tokio::test]
    async fn get_netclasses_reports_settings_patterns_and_matching_nets() {
        let (_dir, board) = fixture_with_nets(&["GND", "HV_IN", "HV_OUT"]);
        create(&board, json!({ "name": "HV", "clearance": 0.5 })).await;
        assign(&board, "GND", "HV").await;

        let body = get_classes(&board).await;
        assert_eq!(body["count"], json!(1));
        let hv = &body["netclasses"][0];
        assert_eq!(hv["name"], json!("HV"));
        assert_eq!(hv["clearance"], json!(0.5));
        // Values the caller never named are reported from the file, not echoed
        // back from the arguments — the gap that made #220 unreviewable.
        assert_eq!(hv["trace_width"], json!(0.25));
        assert_eq!(hv["patterns"], json!(["GND"]));
        assert_eq!(hv["matched_nets"], json!(["GND"]));
        assert_eq!(hv["is_default"], json!(false));
        // Each net is named on a pad *and* on a segment; they are one net each.
        assert_eq!(body["nets_on_board"], json!(3));
    }

    /// The regression this tool would otherwise ship with: KiCad 10 writes no
    /// top-level net table, so reading nets as direct children of
    /// `(kicad_pcb …)` finds nothing and every pattern silently matches
    /// nothing — a plausible-looking empty answer on every current board.
    #[tokio::test]
    async fn nets_named_in_place_are_found_on_a_kicad_10_board() {
        let (_dir, board) = fixture_with_nets(&["GND", "HV_IN"]);
        // No net table at all, the way KiCad 10 saves.
        let text = std::fs::read_to_string(&board).unwrap();
        let tree = konnect_sexp::parse_sexp(&text).unwrap();
        assert_eq!(
            tree.find_all("net").len(),
            0,
            "fixture must not carry a top-level net table"
        );

        create(&board, json!({ "name": "HV" })).await;
        assign(&board, "HV_IN", "HV").await;

        let body = get_classes(&board).await;
        assert_eq!(body["nets_on_board"], json!(2));
        assert_eq!(body["netclasses"][0]["matched_nets"], json!(["HV_IN"]));
    }

    /// The pre-10 shape must keep working: there the name follows a numeric id,
    /// and the same net is repeated as a bare `(net 1)` on every item.
    #[tokio::test]
    async fn the_pre_kicad_10_net_table_still_resolves() {
        let (_dir, board) = fixture(true);
        std::fs::write(
            &board,
            "(kicad_pcb\n\t(version 20250610)\n\t(generator \"pcbnew\")\n\
             \t(net 0 \"\")\n\t(net 1 \"GND\")\n\t(net 2 \"HV_IN\")\n\
             \t(segment (start 0 0) (end 1 0) (net 1))\n)\n",
        )
        .unwrap();
        create(&board, json!({ "name": "HV" })).await;
        assign(&board, "HV_IN", "HV").await;

        let body = get_classes(&board).await;
        // Net 0 is the unconnected pseudo-net and is not a net a user has.
        assert_eq!(body["nets_on_board"], json!(2));
        assert_eq!(body["netclasses"][0]["matched_nets"], json!(["HV_IN"]));
    }

    /// A wildcard pattern is the case a per-net lookup cannot answer: one
    /// class matches many nets, and nothing in the project file lists them.
    #[tokio::test]
    async fn a_wildcard_pattern_resolves_against_the_board_nets() {
        let (_dir, board) = fixture_with_nets(&["HV_IN", "HV_OUT", "GND"]);
        create(&board, json!({ "name": "HV" })).await;
        // assign_net_to_class only writes exact names, so write the wildcard
        // the way a user's KiCad dialog would.
        let pro = board.with_extension("kicad_pro");
        let mut settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pro).unwrap()).unwrap();
        settings["net_settings"]["netclass_patterns"] =
            json!([{ "pattern": "HV_*", "netclass": "HV" }]);
        std::fs::write(&pro, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let body = get_classes(&board).await;
        assert_eq!(
            body["netclasses"][0]["matched_nets"],
            json!(["HV_IN", "HV_OUT"])
        );
    }

    /// A net may sit in several classes at once — KiCad aggregates them by
    /// priority. Reporting a single winning class per net would be a fiction.
    #[tokio::test]
    async fn one_net_can_belong_to_several_classes() {
        let (_dir, board) = fixture_with_nets(&["USB_DP"]);
        create(&board, json!({ "name": "HighSpeed" })).await;
        create(&board, json!({ "name": "Wide" })).await;
        let pro = board.with_extension("kicad_pro");
        let mut settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pro).unwrap()).unwrap();
        settings["net_settings"]["netclass_patterns"] = json!([
            { "pattern": "USB_*", "netclass": "HighSpeed" },
            { "pattern": "*_DP",  "netclass": "Wide" },
        ]);
        std::fs::write(&pro, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let body = get_classes(&board).await;
        for class in body["netclasses"].as_array().unwrap() {
            assert_eq!(
                class["matched_nets"],
                json!(["USB_DP"]),
                "both classes claim the net: {class}"
            );
        }
    }

    /// A key absent from a named class is inheritance, not an unset value:
    /// KiCad fills it from the Default at load. Reporting the raw absence as
    /// null told a caller a class had no clearance when it had the Default's,
    /// which is exactly what this tool exists to prevent (#326).
    #[tokio::test]
    async fn get_netclasses_reports_inherited_settings_as_inherited() {
        let (_dir, board) = fixture(true);
        let pro_path = board.with_extension("kicad_pro");
        let mut settings = project_json(&board);
        settings["net_settings"] = json!({
            "classes": [
                { "name": "Default", "clearance": 0.3, "track_width": 0.2,
                  "via_diameter": 0.6, "via_drill": 0.3, "wire_width": 6 },
                { "name": "HV", "clearance": 0.9 }
            ],
            "netclass_patterns": []
        });
        std::fs::write(&pro_path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let body = get_classes(&board).await;
        let hv = body["netclasses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "HV")
            .unwrap()
            .clone();
        assert_eq!(hv["clearance"], json!(0.9), "its own value: {hv}");
        assert_eq!(hv["trace_width"], json!(0.2), "resolved from Default: {hv}");
        assert_eq!(
            hv["inherits"],
            json!(["trace_width", "via_drill", "via_diameter"]),
            "{hv}"
        );
    }

    /// The Default is the root of that inheritance and nothing backfills it,
    /// so a key missing here is missing project-wide, with no ERC violation
    /// and no visible error in KiCad. Naming it is the only way a caller finds
    /// out before the junction dots stop working.
    #[tokio::test]
    async fn get_netclasses_names_what_an_incomplete_default_cannot_resolve() {
        let (_dir, board) = fixture(true);
        let pro_path = board.with_extension("kicad_pro");
        let mut settings = project_json(&board);
        settings["net_settings"] = json!({
            "classes": [{ "name": "Default", "clearance": 0.2, "track_width": 0.25,
                          "via_drill": 0.4, "via_diameter": 0.8 }],
            "netclass_patterns": []
        });
        std::fs::write(&pro_path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let body = get_classes(&board).await;
        let default = body["netclasses"][0].clone();
        let missing = default["missing_fields"].as_array().unwrap();
        assert!(missing.contains(&json!("wire_width")), "{default}");
        assert!(!missing.contains(&json!("clearance")), "{default}");
        assert!(
            default["note"]
                .as_str()
                .unwrap_or_default()
                .contains("Default"),
            "{default}"
        );
    }

    /// A pattern naming a class that does not exist does nothing in KiCad and
    /// is invisible in its dialog. It is exactly what a read tool is for.
    #[tokio::test]
    async fn a_pattern_naming_no_class_is_reported_as_an_orphan() {
        let (_dir, board) = fixture_with_nets(&["GND"]);
        create(&board, json!({ "name": "HV" })).await;
        let pro = board.with_extension("kicad_pro");
        let mut settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pro).unwrap()).unwrap();
        settings["net_settings"]["netclass_patterns"] =
            json!([{ "pattern": "GND", "netclass": "Vanished" }]);
        std::fs::write(&pro, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let body = get_classes(&board).await;
        assert_eq!(body["orphan_patterns"][0]["netclass"], json!("Vanished"));
        assert_eq!(body["netclasses"][0]["matched_nets"], json!([]));
    }

    /// A pattern whose class exists but fits no net governs nothing, and
    /// KiCad's dialog shows it beside the ones that work. Subtracting
    /// `matched_nets` from `patterns` by hand does not even say which pattern
    /// is idle, so the tool names it — once, and never the orphan too.
    #[tokio::test]
    async fn a_pattern_fitting_no_net_is_reported_as_unmatched() {
        let (_dir, board) = fixture_with_nets(&["GND", "HV_IN"]);
        create(&board, json!({ "name": "HV" })).await;
        let pro = board.with_extension("kicad_pro");
        let mut settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pro).unwrap()).unwrap();
        settings["net_settings"]["netclass_patterns"] = json!([
            { "pattern": "HV_*", "netclass": "HV" },
            { "pattern": "LV_*", "netclass": "HV" },
            { "pattern": "GND",  "netclass": "Vanished" },
        ]);
        std::fs::write(&pro, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let body = get_classes(&board).await;
        assert_eq!(
            body["unmatched_patterns"],
            json!([{ "pattern": "LV_*", "netclass": "HV" }]),
            "{body}"
        );
        assert_eq!(body["orphan_patterns"][0]["netclass"], json!("Vanished"));
        assert_eq!(body["netclasses"][0]["matched_nets"], json!(["HV_IN"]));
        assert_eq!(body["sources"]["unmatched_patterns"], json!("derived"));
    }

    /// With no readable board there is no net to fit, and an empty list would
    /// claim every pattern matched. The field is null, and `nets_source` says
    /// why.
    #[tokio::test]
    async fn unmatched_patterns_is_unknown_without_a_readable_board() {
        let (_dir, board) = fixture_with_nets(&["GND"]);
        create(&board, json!({ "name": "HV" })).await;
        assign(&board, "GND", "HV").await;
        std::fs::write(&board, "(kicad_pcb (version 20260206").unwrap();

        let body = get_classes(&board).await;
        assert!(body["unmatched_patterns"].is_null(), "{body}");
        assert_eq!(body["sources"]["unmatched_patterns"], json!("unavailable"));
        assert_eq!(body["nets_on_board"], json!(0));
        assert!(
            body["nets_source"]
                .as_str()
                .unwrap_or_default()
                .contains("nets unavailable"),
            "{body}"
        );
    }

    /// Default is KiCad's fallback and its clearance explains DRC results no
    /// explicit class accounts for, so it is reported and marked.
    #[tokio::test]
    async fn the_default_class_is_reported_and_marked() {
        let (_dir, board) = fixture_with_nets(&["GND"]);
        let pro = board.with_extension("kicad_pro");
        let mut settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pro).unwrap()).unwrap();
        settings["net_settings"] = json!({
            "classes": [{ "name": "Default", "clearance": 0.2, "track_width": 0.25,
                          "priority": i32::MAX }],
            "netclass_patterns": []
        });
        std::fs::write(&pro, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let body = get_classes(&board).await;
        assert_eq!(body["netclasses"][0]["is_default"], json!(true));
        assert_eq!(body["netclasses"][0]["priority"], json!(i32::MAX));
    }

    /// Reading must not write. The project file is byte-identical afterwards —
    /// #220's second half was create_netclass rewriting it for a no-op call.
    #[tokio::test]
    async fn reading_leaves_both_files_untouched() {
        let (_dir, board) = fixture_with_nets(&["GND"]);
        create(&board, json!({ "name": "HV" })).await;
        let pro = board.with_extension("kicad_pro");
        let before_pro = std::fs::read_to_string(&pro).unwrap();
        let before_board = std::fs::read_to_string(&board).unwrap();

        get_classes(&board).await;

        assert_eq!(std::fs::read_to_string(&pro).unwrap(), before_pro);
        assert_eq!(std::fs::read_to_string(&board).unwrap(), before_board);
    }

    /// Without a project file there are no netclasses to read, and the refusal
    /// must say where they actually live.
    #[tokio::test]
    async fn reading_without_a_project_file_refuses_with_the_reason() {
        let (_dir, board) = fixture(false);
        let result =
            handle_get_netclasses(&json!({ "board": board.to_str().unwrap() }), &test_ctx())
                .await
                .unwrap();
        assert!(result.is_error);
        assert!(
            text_of(&result).contains("kicad_pro"),
            "{}",
            text_of(&result)
        );
    }

    /// A project with no net_settings at all is a normal new project, not an
    /// error — it simply has no classes yet.
    #[tokio::test]
    async fn a_project_without_net_settings_reads_as_empty() {
        let (_dir, board) = fixture_with_nets(&["GND"]);
        let body = get_classes(&board).await;
        assert_eq!(body["count"], json!(0));
        assert_eq!(body["netclasses"], json!([]));
        assert_eq!(body["nets_on_board"], json!(1));
    }

    /// Assigning to a class that doesn't exist names the ones that do.
    #[tokio::test]
    async fn assign_net_to_a_missing_class_errors_naming_the_available_ones() {
        let (_dir, board) = fixture(true);
        create(&board, json!({ "name": "HV" })).await;
        let result = assign(&board, "GND", "NOPE").await;
        assert!(result.is_error);
        let msg = text_of(&result);
        assert!(msg.contains("HV"), "{msg}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BOARD);
    }
}

/// Zones must reference their net in the same shape the board uses — KiCad 10
/// by name, legacy by declared id. Both `add_copper_pour` here and `add_zone`
/// in `pcb_board.rs` used a string-offset id lookup that returned 0 on every
/// KiCad 10 board, silently attaching the pour to the unconnected pseudo-net
/// (#192).
#[cfg(test)]
mod zone_net_format_tests {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use std::sync::Arc;

    fn test_ctx() -> ToolContext {
        ToolContext::new(
            ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            Arc::new(ToolRouter::new()),
        )
    }

    fn text_of(r: &CallToolResult) -> String {
        match r.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        }
    }

    /// KiCad 10 names nets on copper; there is no table and no ids.
    const KICAD_10: &str = "(kicad_pcb\n\t(version 20260206)\n\t(generator \"pcbnew\")\n\t(segment\n\t\t(start 10 10)\n\t\t(end 20 10)\n\t\t(width 0.2)\n\t\t(layer \"F.Cu\")\n\t\t(net \"GND\")\n\t)\n)\n";
    /// Legacy: table at top level, items reference by id.
    const LEGACY: &str = "(kicad_pcb\n  (version 20240108)\n  (generator \"pcbnew\")\n  (net 0 \"\")\n  (net 7 \"GND\")\n  (segment (start 10 10) (end 20 10) (width 0.2) (layer \"F.Cu\") (net 7))\n)\n";

    async fn pour(board: &str, net: &str) -> (CallToolResult, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.kicad_pcb");
        std::fs::write(&path, board).unwrap();
        let result = handle_add_copper_pour(
            &json!({
                "board": path.to_str().unwrap(), "net_name": net, "layer": "F.Cu",
                "points": [ {"x": 0.0, "y": 0.0}, {"x": 10.0, "y": 0.0}, {"x": 10.0, "y": 10.0} ]
            }),
            &test_ctx(),
        )
        .await
        .unwrap();
        (result, std::fs::read_to_string(&path).unwrap())
    }

    #[tokio::test]
    async fn a_kicad_10_zone_references_the_net_by_name() {
        let (result, after) = pour(KICAD_10, "GND").await;
        assert!(!result.is_error, "{}", text_of(&result));
        let zone_at = after.find("(zone").expect("zone written");
        let zone = &after[zone_at..];
        assert!(zone.contains("(net \"GND\")"), "{zone}");
        assert!(!zone.contains("(net 0)"), "{zone}");
        assert!(
            !zone.contains("net_name"),
            "no net_name token in KiCad 10: {zone}"
        );
        assert!(zone.contains("(layers \"F.Cu\")"), "plural layers: {zone}");
        // The #142 read helpers must see the pour on GND, not orphaned.
        let tree = konnect_sexp::parse_sexp(&after).unwrap();
        assert!(konnect_sexp::net::collect_net_keys(&tree).contains("GND"));
    }

    #[tokio::test]
    async fn a_legacy_zone_keeps_the_declared_id_and_net_name_pair() {
        let (result, after) = pour(LEGACY, "GND").await;
        assert!(!result.is_error, "{}", text_of(&result));
        let zone_at = after.find("(zone").expect("zone written");
        let zone = &after[zone_at..];
        assert!(zone.contains("(net 7) (net_name \"GND\")"), "{zone}");
        assert!(zone.contains("(layer \"F.Cu\")"), "singular layer: {zone}");
        assert!(konnect_sexp::parse_sexp(&after).is_ok());
    }

    /// The old lookup fell back to 0 — the orphan. An unknown net on a legacy
    /// board must refuse and leave the file alone.
    #[tokio::test]
    async fn an_undeclared_net_on_a_legacy_board_is_refused_not_zeroed() {
        let (result, after) = pour(LEGACY, "PWR").await;
        assert!(result.is_error, "{}", text_of(&result));
        assert!(text_of(&result).contains("add_net"), "{}", text_of(&result));
        assert_eq!(after, LEGACY, "file must be untouched");
    }

    /// `add_copper_pour` is `add_zone` under an older name. They were two
    /// near-identical copies that had already drifted — `min_width` defaulted
    /// to 0.25 here and 0.2 there, and the #192 net-lookup bug had to be fixed
    /// in both — so the alias is asserted to carry the shared defaults.
    #[tokio::test]
    async fn the_alias_carries_add_zone_s_defaults_and_fallback_warning() {
        let (result, after) = pour(KICAD_10, "GND").await;
        assert!(!result.is_error, "{}", text_of(&result));

        let zone = &after[after.find("(zone").expect("zone written")..];
        assert!(
            zone.contains("(min_thickness 0.2)"),
            "the alias used to default min_width to 0.25: {zone}"
        );
        assert!(zone.contains("(connect_pads (clearance 0.2))"), "{zone}");

        let body: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(body["source"], json!("file"));
        assert!(body["warning"]
            .as_str()
            .is_some_and(|w| w.contains("current Konnect server session")));
    }

    /// The new arguments reach the alias too — it is the same handler, and a
    /// schema that advertised them on only one of the two would be a lie.
    #[tokio::test]
    async fn the_alias_accepts_the_new_zone_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.kicad_pcb");
        std::fs::write(&path, KICAD_10).unwrap();
        let result = handle_add_copper_pour(
            &json!({
                "board": path.to_str().unwrap(), "net_name": "GND", "layer": "F.Cu",
                "points": [ {"x": 0.0, "y": 0.0}, {"x": 10.0, "y": 0.0}, {"x": 10.0, "y": 10.0} ],
                "name": "pour", "priority": 1, "pad_connection": "none"
            }),
            &test_ctx(),
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{}", text_of(&result));

        let after = std::fs::read_to_string(&path).unwrap();
        let zone = &after[after.find("(zone").expect("zone written")..];
        assert!(zone.contains("(name \"pour\")"), "{zone}");
        assert!(zone.contains("(priority 1)"), "{zone}");
        assert!(zone.contains("(connect_pads no (clearance"), "{zone}");
    }
}

/// `route_pad_to_pad` writes to the live board, so its pad positions must come
/// from there too (#700). The saved board is KiCad's own two-resistor fixture;
/// the mock KiCad holds the same board with R1 moved 10 mm and not saved.
#[cfg(test)]
mod route_pad_to_pad_tests {
    use super::*;
    use crate::tools::pcb_board::board_mock::{
        board_document, ctx_talking_to, spawn_kicad_holding_board,
    };
    use kiapi::common::types::DocumentSpecifier;
    use konnect_ipc::gen::kiapi;
    use std::sync::{Arc, Mutex};

    const SAVED: &str = include_str!("../../tests/fixtures/specctra_two_resistors.kicad_pcb");

    /// Each board command the mock served, with the document it named.
    type Named = Arc<Mutex<Vec<(&'static str, Option<DocumentSpecifier>)>>>;
    /// The (start, end) of every track KiCad was asked to create.
    type Tracks = Arc<Mutex<Vec<((f64, f64), (f64, f64))>>>;

    fn footprint(reference: &str, at: (f64, f64), pads: &[(&str, f64, f64)]) -> prost_types::Any {
        let items = pads
            .iter()
            .map(|(number, x, y)| {
                konnect_ipc::builders::pack_any(
                    &kiapi::board::types::Pad {
                        number: number.to_string(),
                        position: Some(konnect_ipc::builders::vec2(*x, *y)),
                        ..Default::default()
                    },
                    "kiapi.board.types.Pad",
                )
            })
            .collect();
        konnect_ipc::builders::pack_any(
            &kiapi::board::types::FootprintInstance {
                position: Some(konnect_ipc::builders::vec2(at.0, at.1)),
                reference_field: Some(kiapi::board::types::Field {
                    name: "Reference".to_string(),
                    text: Some(kiapi::board::types::BoardText {
                        text: Some(kiapi::common::types::Text {
                            text: reference.to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                definition: Some(kiapi::board::types::Footprint {
                    items,
                    ..Default::default()
                }),
                ..Default::default()
            },
            "kiapi.board.types.FootprintInstance",
        )
    }

    fn result_text(result: &CallToolResult) -> &str {
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("expected text");
        };
        text
    }

    fn point_mm(v: &kiapi::common::types::Vector2) -> (f64, f64) {
        use konnect_ipc::builders::nm_to_mm;
        (nm_to_mm(v.x_nm), nm_to_mm(v.y_nm))
    }

    /// A KiCad holding the board at `board_path` with `footprints` on it, recording the
    /// document each board command names and every track it creates.
    fn spawn_live_board(
        board_path: &Path,
        footprints: Vec<prost_types::Any>,
        named: Named,
        tracks: Tracks,
    ) -> crate::test_support::MockIpcServer {
        spawn_kicad_holding_board(board_path, move |command| {
            let bytes = command.value.as_slice();
            if command.type_url.ends_with("GetItems") {
                let request = kiapi::common::commands::GetItems::decode(bytes).unwrap();
                named
                    .lock()
                    .unwrap()
                    .push(("GetItems", request.header.and_then(|h| h.document)));
                return Some(konnect_ipc::builders::pack_any(
                    &kiapi::common::commands::GetItemsResponse {
                        header: None,
                        status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                        items: footprints.clone(),
                    },
                    "kiapi.common.commands.GetItemsResponse",
                ));
            }
            if command.type_url.ends_with("GetNets") {
                let request = kiapi::board::commands::GetNets::decode(bytes).unwrap();
                named.lock().unwrap().push(("GetNets", request.board));
                return Some(konnect_ipc::builders::pack_any(
                    &kiapi::board::commands::NetsResponse {
                        nets: vec![konnect_ipc::builders::net("VCC", 1)],
                    },
                    "kiapi.board.commands.NetsResponse",
                ));
            }
            if command.type_url.ends_with("CreateItems") {
                let request = kiapi::common::commands::CreateItems::decode(bytes).unwrap();
                named
                    .lock()
                    .unwrap()
                    .push(("CreateItems", request.header.and_then(|h| h.document)));
                for item in &request.items {
                    let track = kiapi::board::types::Track::decode(item.value.as_slice()).unwrap();
                    tracks.lock().unwrap().push((
                        point_mm(track.start.as_ref().unwrap()),
                        point_mm(track.end.as_ref().unwrap()),
                    ));
                }
                return Some(konnect_ipc::builders::pack_any(
                    &kiapi::common::commands::CreateItemsResponse {
                        header: None,
                        status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                        created_items: request
                            .items
                            .into_iter()
                            .map(|item| kiapi::common::commands::ItemCreationResult {
                                status: Some(kiapi::common::commands::ItemStatus {
                                    code: kiapi::common::commands::ItemStatusCode::IscOk as i32,
                                    error_message: String::new(),
                                }),
                                item: Some(item),
                            })
                            .collect(),
                    },
                    "kiapi.common.commands.CreateItemsResponse",
                ));
            }
            None
        })
    }

    /// R1 at (100, 60) live, R2 where the file has it. Pad positions are the
    /// file's local offsets (-0.5 / +0.5) added to each live anchor.
    fn moved_r1() -> Vec<prost_types::Any> {
        vec![
            footprint(
                "R1",
                (100.0, 60.0),
                &[("1", 99.5, 60.0), ("2", 100.5, 60.0)],
            ),
            footprint(
                "R2",
                (110.0, 50.0),
                &[("1", 109.5, 50.0), ("2", 110.5, 50.0)],
            ),
        ]
    }

    fn route_args(board_path: &Path, pad1: &str) -> serde_json::Value {
        json!({
            "board": board_path, "net_name": "VCC",
            "ref1": "R1", "pad1": pad1, "ref2": "R2", "pad2": "2"
        })
    }

    fn saved_board() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let board_path = dir.path().join("specctra_two_resistors.kicad_pcb");
        std::fs::write(&board_path, SAVED).unwrap();
        (dir, board_path)
    }

    #[tokio::test]
    async fn routes_between_the_live_pads_not_the_saved_ones() {
        let (_dir, board_path) = saved_board();
        let (named, tracks) = (Named::default(), Tracks::default());
        let server = spawn_live_board(&board_path, moved_r1(), named.clone(), tracks.clone());
        let ctx = ctx_talking_to(server.address().to_string());

        let result = handle_route_pad_to_pad(&route_args(&board_path, "1"), &ctx)
            .await
            .unwrap();

        assert!(!result.is_error, "{:?}", result.content);
        // The L-bend the issue's save-then-route control produced on KiCad
        // 10.0.6: (99.5, 60) → (110.5, 60) → (110.5, 50). Without the save,
        // the start was the saved (99.5, 50), 10 mm from the live pad.
        assert_eq!(
            *tracks.lock().unwrap(),
            [
                ((99.5, 60.0), (110.5, 60.0)),
                ((110.5, 60.0), (110.5, 50.0))
            ]
        );
        let body: serde_json::Value = serde_json::from_str(result_text(&result)).unwrap();
        assert_eq!(body["source"], "ipc");
        assert_eq!(body["from"]["x"], 99.5);
        assert_eq!(body["from"]["y"], 60.0);
        assert_eq!(body["to"]["x"], 110.5);
        assert_eq!(body["to"]["y"], 50.0);

        // Both pads are read from, and both tracks written to, the document
        // KiCad resolved for this board, not a blank or re-selected one.
        let resolved = Some(board_document(&board_path.to_string_lossy()));
        assert_eq!(
            *named.lock().unwrap(),
            [
                ("GetItems", resolved.clone()),
                ("GetItems", resolved.clone()),
                ("GetNets", resolved.clone()),
                ("CreateItems", resolved),
            ]
        );
        assert_eq!(std::fs::read_to_string(&board_path).unwrap(), SAVED);
    }

    #[tokio::test]
    async fn a_footprint_only_in_the_saved_file_is_refused_without_copper() {
        let (_dir, board_path) = saved_board();
        let tracks = Tracks::default();
        let live = vec![footprint("R2", (110.0, 50.0), &[("2", 110.5, 50.0)])];
        let server = spawn_live_board(&board_path, live, Named::default(), tracks.clone());
        let ctx = ctx_talking_to(server.address().to_string());

        let result = handle_route_pad_to_pad(&route_args(&board_path, "1"), &ctx)
            .await
            .unwrap();

        assert!(result.is_error);
        assert!(
            result_text(&result).contains("Footprint 'R1' not found on the board open in KiCad"),
            "{:?}",
            result.content
        );
        assert!(tracks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_missing_live_pad_is_refused_without_copper() {
        let (_dir, board_path) = saved_board();
        let tracks = Tracks::default();
        let server = spawn_live_board(&board_path, moved_r1(), Named::default(), tracks.clone());
        let ctx = ctx_talking_to(server.address().to_string());

        let result = handle_route_pad_to_pad(&route_args(&board_path, "9"), &ctx)
            .await
            .unwrap();

        assert!(result.is_error);
        assert!(
            result_text(&result).contains("Pad '9' not found on 'R1'"),
            "{:?}",
            result.content
        );
        assert!(tracks.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod lock_state_tests {
    use super::set_lock_state;
    use konnect_ipc::gen::kiapi::board::types::{Track, Via};
    use konnect_ipc::gen::kiapi::common::types::LockedState;
    use prost::Message;

    fn track(net: &str, locked: LockedState) -> prost_types::Any {
        let mut track = konnect_ipc::builders::build_track(net, 1, "F.Cu", 0.2, 0.0, 0.0, 1.0, 0.0);
        track.locked = locked as i32;
        konnect_ipc::builders::pack_any(&track, "kiapi.board.types.Track")
    }

    fn via(net: &str) -> prost_types::Any {
        let via = konnect_ipc::builders::build_via(net, 2, 0.0, 0.0, 0.3, 0.6);
        konnect_ipc::builders::pack_any(&via, "kiapi.board.types.Via")
    }

    #[test]
    fn only_items_on_the_named_nets_change_and_already_locked_ones_are_counted() {
        let items = vec![
            track("USB_DP", LockedState::LsUnlocked),
            track("USB_DP", LockedState::LsLocked),
            track("SDA", LockedState::LsUnlocked),
            via("USB_DP"),
        ];
        let nets = ["USB_DP".to_string()].into_iter().collect();
        let (updates, counts) = set_lock_state(items, true, Some(&nets)).unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(counts["tracks"]["changed"], 1);
        assert_eq!(counts["tracks"]["already"], 1);
        assert_eq!(counts["vias"]["changed"], 1);
        for update in &updates {
            let locked = if konnect_ipc::builders::any_is(update, "kiapi.board.types.Track") {
                Track::decode(update.value.as_slice()).unwrap().locked
            } else {
                Via::decode(update.value.as_slice()).unwrap().locked
            };
            assert_eq!(locked, LockedState::LsLocked as i32);
        }
    }

    #[test]
    fn no_net_filter_means_everything() {
        // The via is already unlocked; only the locked track changes.
        let items = vec![track("A", LockedState::LsLocked), via("B")];
        let (updates, counts) = set_lock_state(items, false, None).unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(counts["vias"]["already"], 1);
    }
}

#[cfg(test)]
mod route_path_args_tests {
    use super::parse_route_path_args;
    use serde_json::json;

    #[test]
    fn well_formed_paths_and_vias_parse() {
        let args = json!({ "paths": [{ "layer": "F.Cu", "points": [{ "ref": "U1", "pad": "8" }, { "x": 30.0, "y": 18.0 }] }],
                           "vias": [{ "x": 30.0, "y": 18.0 }] });
        let (paths, vias) = parse_route_path_args(&args).unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(vias.len(), 1);
    }

    #[test]
    fn each_route_of_a_pair_is_validated_on_its_own() {
        use super::route_spec;
        let good = json!({ "net": "/USB_D_P", "paths": [{ "layer": "F.Cu", "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }] }] });
        let spec = route_spec(&good, Some(0.3)).ok().unwrap();
        assert_eq!(spec.net.as_deref(), Some("/USB_D_P"));
        assert_eq!(spec.width, Some(0.3), "the top-level width is the default");
        let bad = json!({ "net": "/USB_D_N", "paths": [{ "layer": "F.Cu", "points": [{ "x": 0, "y": 0 }] }] });
        assert!(route_spec(&bad, None).is_err());
        let blind = json!({ "vias": [{ "x": 1, "y": 1, "start_layer": "F.Cu", "end_layer": "F.Cu" }] });
        assert!(route_spec(&blind, None).is_err(), "a via must span two layers");
    }

    #[test]
    fn malformed_input_is_refused_before_any_ipc() {
        for args in [
            json!({}),
            json!({ "paths": [{ "layer": "F.SilkS", "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }] }] }),
            json!({ "paths": [{ "layer": "F.Cu", "points": [{ "x": 0, "y": 0 }] }] }),
            json!({ "paths": [{ "layer": "F.Cu", "points": [{ "x": 0, "y": 0, "ref": "U1", "pad": "1" }, { "x": 1, "y": 0 }] }] }),
            json!({ "vias": [{ "x": 1 }] }),
        ] {
            assert!(parse_route_path_args(&args).is_err(), "{args}");
        }
    }
}

#[cfg(test)]
mod drc_identity_tests {
    use super::{new_drc_errors, cli};

    fn violation(rule: &str, ids: &[&str]) -> cli::DrcViolation {
        serde_json::from_value(serde_json::json!({
            "severity": "error", "description": format!("{rule} between {ids:?}"), "rule": rule, "pos": null,
            "items": ids.iter().map(|id| serde_json::json!({"description": id, "pos": {"x": 1.0, "y": 2.0}, "uuid": id})).collect::<Vec<_>>()
        })).unwrap()
    }

    fn report(violations: Vec<cli::DrcViolation>) -> cli::DrcReport {
        cli::DrcReport { violations, unconnected_items: Some(vec![]), schematic_parity: None,
                         ownership_diagnostic: None, schematic_parity_diagnostic: None }
    }

    #[test]
    fn a_swap_within_one_rule_is_caught() {
        // The change fixes one clearance error and creates another: the old
        // per-rule count stayed at 1 and let the new short through.
        let before = report(vec![violation("clearance", &["a", "b"])]);
        let after = report(vec![violation("clearance", &["c", "new-track"])]);
        let added = new_drc_errors(&before, &after);
        assert_eq!(added.len(), 1);
        assert!(added[0].description.contains("new-track"));
    }

    #[test]
    fn identical_errors_in_any_order_are_not_new() {
        let before = report(vec![violation("clearance", &["a", "b"]), violation("shorting_items", &["x", "y"])]);
        let after = report(vec![violation("shorting_items", &["y", "x"]), violation("clearance", &["b", "a"])]);
        assert!(new_drc_errors(&before, &after).is_empty());
    }

    #[test]
    fn duplicates_count_as_a_multiset_and_warnings_are_ignored() {
        let before = report(vec![violation("clearance", &["a", "b"])]);
        let mut warning = violation("silk_overlap", &["s"]);
        warning.severity = "warning".into();
        let after = report(vec![violation("clearance", &["a", "b"]), violation("clearance", &["a", "b"]), warning]);
        assert_eq!(new_drc_errors(&before, &after).len(), 1);
        // A short blocks even when the project made it a warning.
        let mut short = violation("shorting_items", &["n1", "n2"]);
        short.severity = "warning".into();
        assert_eq!(new_drc_errors(&before, &report(vec![violation("clearance", &["a", "b"]), short])).len(), 1);
    }

    #[test]
    fn violations_without_ids_compare_by_position() {
        let mut v = violation("hole_clearance", &[]);
        v.items = vec![];
        v.pos = Some(serde_json::from_value(serde_json::json!({"x": 10.0, "y": 5.0})).unwrap());
        let mut moved = v.clone();
        moved.pos = Some(serde_json::from_value(serde_json::json!({"x": 10.5, "y": 5.0})).unwrap());
        // A refill changes the measured value in the description, not the identity.
        let mut remeasured = v.clone();
        remeasured.description = "hole clearance (actual 0.1499 mm)".into();
        assert!(new_drc_errors(&report(vec![v.clone()]), &report(vec![remeasured])).is_empty());
        assert!(new_drc_errors(&report(vec![v.clone()]), &report(vec![v.clone()])).is_empty());
        assert_eq!(new_drc_errors(&report(vec![v]), &report(vec![moved])).len(), 1);
    }
}

#[cfg(test)]
mod zone_selection_tests {
    use super::{zone_matches, zone_records};

    #[test]
    fn zones_are_selected_by_net_layer_and_name() {
        let tree = konnect_sexp::parse_sexp(
            r#"(kicad_pcb
              (zone (net "GND") (layer "In1.Cu") (uuid "a") (name "GND plane") (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1))))
              (zone (net "+3V3") (layer "In2.Cu") (uuid "b") (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1))))
              (zone (layers "F.Cu" "B.Cu") (uuid "c") (keepout (tracks not_allowed)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1)))))"#,
        )
        .unwrap();
        let zones = zone_records(&tree);
        assert_eq!(zones.len(), 3);
        let pick = |nets: &[&str], layers: &[&str], names: &[&str]| -> Vec<String> {
            let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
            zones.iter().filter(|z| zone_matches(z, &s(nets), &s(layers), &s(names))).map(|z| z.uuid.clone()).collect()
        };
        assert_eq!(pick(&[], &[], &[]), ["a", "b", "c"]);
        assert_eq!(pick(&["GND"], &[], &[]), ["a"]);
        assert_eq!(pick(&[], &["B.Cu"], &[]), ["c"]);
        assert_eq!(pick(&["GND"], &["In2.Cu"], &[]), Vec::<String>::new(), "filters combine");
        assert_eq!(pick(&[], &[], &["GND plane"]), ["a"]);
        assert!(zones[2].keepout && zones[2].net.is_none());
    }
}

#[cfg(test)]
mod pass33_batch_tests {
    use super::*;

    fn v(ids: &[&str]) -> serde_json::Value {
        json!({"items": ids.iter().map(|i| json!({"uuid": i})).collect::<Vec<_>>()})
    }

    /// Review M2 / L6 (MUT-H): of two routes that clash, the later is blamed;
    /// a violation naming one route blames it; unconnected items blame none
    /// (they are not passed in).
    #[test]
    fn a_clash_blames_the_later_route_only() {
        let ids = vec![vec!["a1".to_string(), "a2".to_string()], vec!["b1".to_string()], vec!["c1".to_string()]];
        assert_eq!(blame_routes(&[v(&["a2", "b1"])], &ids), [1usize].into());
        assert_eq!(blame_routes(&[v(&["c1", "pad-x"])], &ids), [2usize].into());
        assert_eq!(blame_routes(&[v(&["pad-x", "pad-y"])], &ids), BTreeSet::new());
    }

    /// Review M2: pair halves and routes of one net form one group.
    #[test]
    fn pair_halves_and_one_nets_routes_go_together() {
        let nets: Vec<String> = ["/USB_D_P", "/A", "/USB_D_N", "/A", "/B+", "/B-", "/C"].iter().map(|s| s.to_string()).collect();
        let g = pair_groups(&nets, None);
        assert_eq!(g[0], g[2]);
        assert_eq!(g[1], g[3]);
        assert_eq!(g[4], g[5]);
        assert!(g[6] != g[0] && g[6] != g[1] && g[6] != g[4] && g[0] != g[1]);
    }

    /// Review M2: a total unconnected count can stay level while one net
    /// opens; the per-net comparison sees it.
    #[test]
    fn a_net_that_opens_is_seen_when_another_closes() {
        let report = |items: &[&[&str]]| {
            let raw = json!({"violations": [], "unconnected_items": items.iter().map(|nets| json!({"type": "unconnected_items", "severity": "error", "description": "Missing connection between items", "items": nets.iter().map(|n| json!({"description": format!("Pad 1 [{n}] of U1 on F.Cu"), "pos": {"x": 0.0, "y": 0.0}, "uuid": "u"})).collect::<Vec<_>>()})).collect::<Vec<_>>()});
            cli::parse_drc_report(&raw).unwrap()
        };
        let before = report(&[&["A", "A"], &["A", "A"]]);
        let after = report(&[&["A", "A"], &["B", "B"]]);
        assert_eq!(before.unconnected_items.as_ref().map(Vec::len), after.unconnected_items.as_ref().map(Vec::len), "the totals are level");
        assert_eq!(nets_with_more_unconnected(&before, &after), ["B".to_string()].into());
        // The gates on KiCad's board (route_path's commit, the fan-out,
        // tidy_routes) refuse it too, naming the net; a level, unchanged
        // board passes; a rise in items naming no net is caught by total.
        let why = unconnected_regression(&before, &after).expect("a net opened");
        assert!(why.contains("B 0 -> 1"), "{why}");
        assert_eq!(unconnected_regression(&before, &before), None);
        assert_eq!(unconnected_regression(&before, &report(&[&["A", "A"]])), None, "fewer is fine");
        let unnamed = cli::parse_drc_report(&json!({"violations": [], "unconnected_items": [
            {"type": "unconnected_items", "severity": "error", "description": "x", "items": [{"description": "Pad 1 [A] of U1 on F.Cu", "pos": {"x": 0.0, "y": 0.0}, "uuid": "u"}]},
            {"type": "unconnected_items", "severity": "error", "description": "x", "items": [{"description": "Pad 1 [A] of U1 on F.Cu", "pos": {"x": 0.0, "y": 0.0}, "uuid": "u"}]},
            {"type": "unconnected_items", "severity": "error", "description": "x", "items": [{"description": "an item", "pos": {"x": 0.0, "y": 0.0}, "uuid": "u"}]}]})).unwrap();
        assert!(unconnected_regression(&before, &unnamed).is_some_and(|w| w.contains("3 unconnected items where there were 2")));
    }

    #[test]
    fn a_drc_items_net_is_read_from_kicads_wording() {
        assert_eq!(item_net("Track [/NRST] on F.Cu, length 1.2 mm").as_deref(), Some("/NRST"));
        assert_eq!(item_net("Pad 1 [GND] of U1 on F.Cu").as_deref(), Some("GND"));
        assert_eq!(item_net("Board outline"), None);
    }

    /// Review L6 (MUT-G): the DRC cache key changes with the rules file and
    /// the project, not only the board text.
    #[test]
    fn the_drc_cache_key_covers_rules_and_project() {
        let k = |rules: Option<&str>, pro: Option<&str>, refill: bool| drc_cache_key("kicad-cli", "b", "(kicad_pcb)", rules, pro, refill);
        let base = k(Some("(rule a)"), Some("{}"), true);
        assert_eq!(base, k(Some("(rule a)"), Some("{}"), true));
        assert_ne!(base, k(Some("(rule b)"), Some("{}"), true));
        assert_ne!(base, k(None, Some("{}"), true));
        assert_ne!(base, k(Some("(rule a)"), Some("{\"x\":1}"), true));
        assert_ne!(base, k(Some("(rule a)"), Some("{}"), false));
        assert_ne!(base, drc_cache_key("kicad-cli", "b", "(kicad_pcb (x))", Some("(rule a)"), Some("{}"), true));
    }
}

#[cfg(test)]
mod fanout_handler_tests {
    //! `fanout_to_plane` through its handler, KiCad unreachable: argument
    //! refusals, the saved-file dry run with its self-check, and the IPC
    //! items an apply would send (Pass 24 review M2).
    use super::*;
    use crate::tools::{ServerConfig, ToolRouter};
    use std::path::PathBuf;
    use std::sync::Arc;

    /// A context whose IPC address answers nobody.
    fn ctx(dir: &Path) -> ToolContext {
        ToolContext::new(
            ServerConfig { ipc_address: format!("ipc://{}/nobody.sock", dir.display()), ..Default::default() },
            Arc::new(ToolRouter::new()),
        )
    }

    /// GND on In1 and +3V3 on In2, both filled; an 0402 capacitor across
    /// them; an intent with the JLC stack-up (widely spaced planes).
    fn project(dir: &Path) -> PathBuf {
        let fill = |net: &str, layer: &str| {
            format!("(zone (net \"{net}\") (layers \"{layer}\") (polygon (pts (xy 0 0) (xy 30 0) (xy 30 30) (xy 0 30))) (filled_polygon (layer \"{layer}\") (pts (xy 0 0) (xy 30 0) (xy 30 30) (xy 0 30))))")
        };
        let board = format!(
            "(kicad_pcb (version 20260206) (general (thickness 1.6))
              (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
              (gr_rect (start 0 0) (end 30 30) (layer \"Edge.Cuts\"))
              {} {}
              (footprint \"C_0402\" (layer \"F.Cu\") (at 15 15) (property \"Reference\" \"C1\")
                (pad \"1\" smd roundrect (at -0.48 0) (size 0.56 0.62) (layers \"F.Cu\") (roundrect_rratio 0.25) (net \"+3V3\"))
                (pad \"2\" smd roundrect (at 0.48 0) (size 0.56 0.62) (layers \"F.Cu\") (roundrect_rratio 0.25) (net \"GND\"))))
",
            fill("GND", "In1.Cu"),
            fill("+3V3", "In2.Cu")
        );
        let path = dir.join("t.kicad_pcb");
        std::fs::write(&path, board).unwrap();
        std::fs::write(dir.join("t.intent.json"), r#"{"schema": 1, "stackup": {}}"#).unwrap();
        path
    }

    fn text(result: &CallToolResult) -> String {
        match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn bad_mode_share_and_via_in_pad_are_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let board = project(dir.path());
        for (key, value) in [("mode", "fast"), ("share_with_ic", "sometimes"), ("via_in_pad", "open")] {
            let args = json!({ "board": board.display().to_string(), "dry_run": true, key: value });
            let result = handle_fanout_to_plane(&args, &ctx(dir.path())).await.unwrap();
            assert!(result.is_error, "{key}: {}", text(&result));
            assert!(text(&result).contains(key), "{key}: {}", text(&result));
        }
        let args = json!({ "board": board.display().to_string(), "dry_run": true, "via_hole_gap": -1.0 });
        assert!(handle_fanout_to_plane(&args, &ctx(dir.path())).await.unwrap().is_error);
    }

    #[tokio::test]
    async fn a_dry_run_without_kicad_plans_from_the_saved_file_and_self_checks() {
        let dir = tempfile::tempdir().unwrap();
        let board = project(dir.path());
        let args = json!({ "board": board.display().to_string(), "dry_run": true });
        let result = handle_fanout_to_plane(&args, &ctx(dir.path())).await.unwrap();
        assert!(!result.is_error, "{}", text(&result));
        let v: serde_json::Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(v["board_source"], "saved_file");
        assert_eq!(v["mode"], "low_inductance");
        assert_eq!(v["vias_planned"], 2);
        assert!(v["intent"].as_str().unwrap().ends_with("t.intent.json"));
        assert_eq!(v["settings"]["share_max_gap_mm"], "butted (no connecting trace beyond the own-via gap)");
        let check = &v["self_check"];
        assert!(check["stage"].as_str().unwrap().starts_with("planned (dry run"), "{check}");
        assert_eq!(check["before"]["unverified"], 2, "{check}");
        assert_eq!(check["summary"]["pass"], 2, "{check}");
        assert_eq!(check["failing"], 0);
        // Summary (the default): nothing needs action, so no pad is listed.
        assert_eq!((v["unconnected_pads"].as_u64(), v["needs_action"].as_u64()), (Some(0), Some(0)), "{v}");
        assert!(v["pads"].as_array().unwrap().is_empty() && check.get("pads").is_none() && v.get("fanouts").is_none(), "{v}");
        assert_eq!(v["decisions"]["via"], 2);
        let full = json!({ "board": board.display().to_string(), "dry_run": true, "verbosity": "full" });
        let v: serde_json::Value = serde_json::from_str(&text(&handle_fanout_to_plane(&full, &ctx(dir.path())).await.unwrap())).unwrap();
        assert!(v["self_check"]["pads"].as_array().unwrap().iter().all(|p| p["at"].is_array()));
        assert_eq!(v["all_pads"].as_array().unwrap().len(), 2);
        assert_eq!(v["fanouts"].as_array().unwrap().len(), 2);
        assert!(v["locked"] == false && v["created_items"] == 0);
        // The saved file is untouched.
        assert!(!std::fs::read_to_string(&board).unwrap().contains("(via "));
    }

    #[tokio::test]
    async fn applying_without_kicad_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let board = project(dir.path());
        let before = std::fs::read_to_string(&board).unwrap();
        let args = json!({ "board": board.display().to_string() });
        let result = handle_fanout_to_plane(&args, &ctx(dir.path())).await.unwrap();
        assert!(result.is_error, "{}", text(&result));
        assert!(text(&result).contains("dry_run"), "{}", text(&result));
        assert_eq!(std::fs::read_to_string(&board).unwrap(), before);
    }

    #[test]
    fn apply_items_place_a_via_only_where_the_plan_does() {
        use crate::tools::fanout::{FanoutPlan, PlannedFanout};
        let item = |pad: &str, via: bool, in_pad: bool| PlannedFanout {
            reference: "C1".into(),
            pad: pad.into(),
            net: "GND".into(),
            layer: "F.Cu".into(),
            pad_x: 1.0,
            pad_y: 1.0,
            via_x: 2.0,
            via_y: 1.0,
            stub_mm: 1.0,
            in_pad,
            via,
            via_size_mm: 0.6,
            via_drill_mm: 0.3,
            track_width_mm: 0.3,
            placement: None,
            via_gap_mm: None,
            hole_gap_mm: None,
            shares_via_of: None,
            elbow: None,
        };
        // An own via (via + stub), a shared stub or tie (stub only), a via in the pad (via only).
        let plan = FanoutPlan { fanouts: vec![item("1", true, false), item("2", false, false), item("3", true, true)], ..FanoutPlan::default() };
        let codes = BTreeMap::from([("GND".to_string(), 1)]);
        let items = fanout_ipc_items(&plan, &codes, 0).unwrap();
        let count = |t: &str| items.iter().filter(|a| a.type_url.ends_with(t)).count();
        assert_eq!((count("Via"), count("Track")), (2, 2));
        // An unknown net is an error, not a silent skip.
        let other = BTreeMap::from([("VCC".to_string(), 2)]);
        assert!(fanout_ipc_items(&plan, &other, 0).is_err());
    }

    /// Review M2: new DRC errors are blamed by created KIID on the pads
    /// whose fan-out they name; one that names none cannot be pinned.
    #[test]
    fn gate_errors_are_blamed_on_the_pads_whose_items_they_name() {
        use crate::tools::cli::DrcViolation;
        let violation = |rule: &str, uuids: &[&str]| -> DrcViolation {
            serde_json::from_value(json!({
                "severity": "error", "description": format!("{rule} error"), "rule": rule, "pos": null,
                "items": uuids.iter().map(|u| json!({"description": "Via", "pos": null, "uuid": u})).collect::<Vec<_>>(),
            }))
            .unwrap()
        };
        let ids: Vec<String> = ["v1", "t1", "v2", "t2"].iter().map(|s| s.to_string()).collect();
        let units: Vec<String> = ["U1.3@1.000,1.000", "U1.3@1.000,1.000", "C2.2@2.000,2.000", "C2.2@2.000,2.000"].iter().map(|s| s.to_string()).collect();
        let a = violation("hole_clearance", &["t2", "other"]);
        let blamed = blame_fanout_pads(&[&a], &ids, &units).unwrap();
        assert_eq!(blamed.keys().collect::<Vec<_>>(), vec!["C2.2@2.000,2.000"]);
        assert_eq!(blamed["C2.2@2.000,2.000"][0].rule, "hole_clearance");
        assert_eq!(split_unit_key("C2.2@2.000,2.000"), ("C2.2".to_string(), Some([2.0, 2.0])));
        // Review M-B: a capacitor sharing U1.3's via goes with it.
        let ic = violation("clearance", &["v1"]);
        let blamed = with_dependents(blame_fanout_pads(&[&ic], &ids, &units).unwrap(), &[("C5.1@3.000,3.000".to_string(), "U1.3".to_string())]);
        assert_eq!(blamed.keys().cloned().collect::<Vec<_>>(), vec!["C5.1@3.000,3.000".to_string(), "U1.3@1.000,1.000".to_string()]);
        assert_eq!(blamed["C5.1@3.000,3.000"][0].rule, "shared_via_removed");
        let b = violation("starved_thermal", &["zone-1"]);
        assert!(blame_fanout_pads(&[&a, &b], &ids, &units).unwrap_err().contains("starved_thermal"));
    }

    #[test]
    fn excluded_pads_leave_the_plan_and_items_map_to_their_pads() {
        use crate::tools::fanout::{FanoutPlan, PadDecision, PlannedFanout};
        let fanout = |pad: &str, via: bool, in_pad: bool| PlannedFanout {
            reference: "C1".into(), pad: pad.into(), net: "GND".into(), layer: "F.Cu".into(), pad_x: 0.0, pad_y: 0.0, via_x: 1.0, via_y: 0.0,
            stub_mm: 0.5, in_pad, via, via_size_mm: 0.6, via_drill_mm: 0.3, track_width_mm: 0.3, placement: Some("side"), via_gap_mm: None, hole_gap_mm: None, shares_via_of: None, elbow: None,
        };
        let decision = |pad: &str| PadDecision {
            pad: pad.into(), pad_uuid: None, at: [0.0, 0.0], net: "GND".into(), layer: "F.Cu".into(), action: "via", reason: "own via".into(), source: None,
            via: Some([1.0, 0.0]), placement: Some("side"), stub_mm: Some(0.1), via_gap_mm: None, hole_gap_mm: None, shares_via_of: None, symmetry: None, site_advice: None, elbow: None,
        };
        let mut plan = FanoutPlan { fanouts: vec![fanout("1", true, false), fanout("2", false, false), fanout("3", true, true)], pads: vec![decision("C1.1"), decision("C1.2")], ..FanoutPlan::default() };
        assert_eq!(fanout_item_units(&plan), vec!["C1.1@0.000,0.000", "C1.1@0.000,0.000", "C1.2@0.000,0.000", "C1.3@0.000,0.000"]);
        exclude_from_plan(&mut plan, &BTreeSet::from(["C1.1".to_string(), "NOPE.9".to_string()]));
        assert_eq!(plan.exclude_pads_unknown, vec!["NOPE.9"], "a typo is reported (Pass 27 Low 3)");
        assert_eq!(plan.fanouts.len(), 2);
        assert_eq!(plan.pads[0].action, "excluded");
        assert!(plan.pads[0].reason.starts_with("excluded by the caller"));
        assert_eq!(plan.pads[1].action, "via");
    }

    #[test]
    fn the_response_survives_a_failed_read_back_and_names_an_empty_apply() {
        use crate::tools::fanout::{FanoutPlan, LowInductance};
        let intent = crate::tools::design_intent::DesignIntent { schema: 1, ..Default::default() };
        let settings = LowInductance::default();
        let echo = |dry_run| FanoutRequestEcho { dry_run, drc_gate: true, lock: true, legacy: false, board_source: "ipc", settings: &settings, intent: &intent, intent_file: None, verbose: false };
        let plan = |n: usize| {
            let mut p = FanoutPlan { nets: vec!["GND".into()], mode: "low_inductance", ..FanoutPlan::default() };
            p.fanouts = (0..n)
                .map(|i| crate::tools::fanout::PlannedFanout {
                    reference: "C1".into(), pad: i.to_string(), net: "GND".into(), layer: "F.Cu".into(), pad_x: 0.0, pad_y: 0.0, via_x: 1.0, via_y: 0.0,
                    stub_mm: 1.0, in_pad: false, via: true, via_size_mm: 0.6, via_drill_mm: 0.3, track_width_mm: 0.3, placement: None, via_gap_mm: None, hole_gap_mm: None, shares_via_of: None, elbow: None,
                })
                .collect();
            p
        };
        // Applied, but the board could not be read back: success with a note.
        let v = fanout_response((plan(1), vec![], 2, None, None), &echo(false));
        assert!(v["self_check"]["note"].as_str().unwrap().contains("could not be read back"), "{v}");
        assert_eq!(v["self_check"]["stage"], "applied (read back from KiCad)");
        // Not a dry run, nothing to place: not called a dry run.
        let v = fanout_response((plan(0), vec![], 0, None, Some("(kicad_pcb)".into())), &echo(false));
        assert_eq!(v["self_check"]["stage"], "nothing to place: the board as it is", "{v}");
        assert_eq!(v["locked"], false);
    }
}

#[cfg(test)]
mod pass34_import_tests {
    use super::*;

    fn outcome(net: &str, status: &'static str, after: Option<usize>) -> NetOutcome {
        NetOutcome { net: net.into(), status, reason: None, tracks: 0, arcs: 0, vias: 0, session_length_mm: 0.0, unconnected_before: Some(1), unconnected_after: after, complete: None, decided_by: None, new_drc_errors: Vec::new(), board_length_mm: None, board_vias: None }
    }

    /// Pass 32 review M2, tested (Pass 34, review L-c5): the import event's
    /// open nets are every job net still open, the rejected one and the one
    /// the router gave no route included, and never a net outside the job.
    #[test]
    fn the_import_event_lists_every_job_net_still_open() {
        let nets = vec![outcome("/A", "imported", Some(0)), outcome("/B", "imported", Some(1)), outcome("/USB_D_N", "rejected", None), outcome("/CC2", "no_routes", None)];
        let by_net: BTreeMap<String, usize> = [("/USB_D_N", 1), ("/CC2", 2), ("/X", 3), ("/A", 0)].into_iter().map(|(n, c)| (n.to_string(), c)).collect();
        let job: BTreeSet<String> = ["/A", "/B", "/USB_D_N", "/CC2"].into_iter().map(str::to_string).collect();
        assert_eq!(import_still_open(&nets, &by_net, &job), vec!["/B", "/CC2", "/USB_D_N"]);
    }
}
