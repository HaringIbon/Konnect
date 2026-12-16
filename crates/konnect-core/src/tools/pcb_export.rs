//! `pcb_export` toolset — Gerber, PDF, SVG, 3D, BOM, netlist, position file, DRC,
//! zone refill, and DXF/GenCAD/IPC-2581/ODB++ interchange formats.
//!
//! Most operations delegate to `kicad-cli` via the `cli` module. `refill_zones`
//! and revision-bound Specctra export use the KiCad IPC API.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, require_array, with_ipc, ToolContext, ToolDef};
use anyhow::Context;
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio::task;

use super::cli;

// ─── Severity filter helpers ──────────────────────────────────────────────────

fn severity_rank(s: &str) -> u8 {
    match s {
        "error" => 2,
        "warning" => 1,
        _ => 0,
    }
}

fn invalid_export_argument(field: &str, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        crate::mcp::error::ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason: reason.clone(),
        },
        format!("Argument '{field}' is invalid: {reason}"),
    )
}

pub(crate) fn optional_string_array(
    args: &serde_json::Value,
    field: &str,
) -> Result<Vec<String>, CallToolResult> {
    let Some(value) = args.get(field) else {
        return Ok(Vec::new());
    };
    let Some(values) = value.as_array() else {
        return Err(invalid_export_argument(field, "must be an array"));
    };
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            value.as_str().map(String::from).ok_or_else(|| {
                invalid_export_argument(&format!("{field}[{index}]"), "must be a layer name string")
            })
        })
        .collect()
}

/// Default Gerber selection for a fabrication package: every enabled copper
/// layer plus solder mask, silkscreen, and the board outline. It deliberately
/// excludes drawings, comments, adhesive, courtyard, fab, and margin layers.
pub(crate) fn standard_gerber_layers(board_source: &str) -> anyhow::Result<Vec<String>> {
    let board = konnect_sexp::parser::parse_sexp(board_source)?;
    let layers = konnect_sexp::layers::layers(&board)
        .into_iter()
        .filter(|layer| {
            layer.is_copper()
                || matches!(
                    layer.name.as_str(),
                    "F.Mask" | "B.Mask" | "F.SilkS" | "B.SilkS" | "Edge.Cuts"
                )
        })
        .map(|layer| layer.name)
        .collect::<Vec<_>>();
    if layers.is_empty() {
        anyhow::bail!("board declares no standard fabrication layers");
    }
    Ok(layers)
}

pub(crate) fn validate_position_values(
    format: &str,
    side: &str,
    units: &str,
) -> Result<(), (&'static str, String)> {
    if !matches!(format, "csv" | "gerber") {
        return Err((
            "format",
            format!("must be 'csv' or 'gerber', got '{format}'"),
        ));
    }
    if !matches!(side, "front" | "back" | "both") {
        return Err((
            "side",
            format!("must be 'front', 'back', or 'both', got '{side}'"),
        ));
    }
    if !matches!(units, "mm" | "in") {
        return Err(("units", format!("must be 'mm' or 'in', got '{units}'")));
    }
    if format == "gerber" && side == "both" {
        return Err((
            "side",
            "Gerber position output supports only 'front' or 'back'".to_string(),
        ));
    }
    Ok(())
}

// ─── Tool definitions ─────────────────────────────────────────────────────────

pub fn tools() -> Vec<ToolDef> {
    let mut tools = vec![
        tool!(
            "export_gerber",
            "Export Gerber production files using kicad-cli. By default Konnect selects all \
             enabled copper layers, masks, silkscreens, and Edge.Cuts while excluding \
             documentation-only layers.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output_dir": { "type": "string", "description": "Directory to write Gerber files into" },
                    "layers": {
                        "type": "array",
                        "description": "Exact layer names to export. Omit or pass an empty array to auto-select enabled copper, F/B.Mask, F/B.SilkS, and Edge.Cuts.",
                        "items": { "type": "string" }
                    },
                    "drill_file": { "type": "boolean", "description": "Also generate Excellon drill file", "default": true }
                },
                "required": ["board", "output_dir"]
            }),
            |args, ctx| async move { handle_export_gerber(args, ctx).await }
        ),
        tool!(
            "export_pdf",
            "Export the PCB layout to a PDF file using kicad-cli.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output PDF file path" },
                    "layers": {
                        "type": "array",
                        "description": "Layer names to include (empty = all visible layers)",
                        "items": { "type": "string" }
                    },
                    "black_and_white": { "type": "boolean", "description": "Render in black and white", "default": false }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_pdf(args, ctx).await }
        ),
        tool!(
            "export_svg",
            "Export the PCB layout to an SVG file using kicad-cli.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output SVG file path" },
                    "layers": {
                        "type": "array",
                        "description": "Layer names to include (empty = all visible layers)",
                        "items": { "type": "string" }
                    },
                    "black_and_white": { "type": "boolean", "description": "Render in black and white", "default": false }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_svg(args, ctx).await }
        ),
        tool!(
            "export_3d",
            "Export the PCB as a 3D model (STEP or VRML) using kicad-cli.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output file path (.step or .wrl)" },
                    "format": {
                        "type": "string",
                        "description": "Export format: 'step' (default) or 'vrml'",
                        "default": "step"
                    },
                    "include_unspecified": {
                        "type": "boolean",
                        "description": "Include footprints with unspecified 3D models",
                        "default": false
                    }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_3d(args, ctx).await }
        ),
        tool!(
            "export_bom",
            "Generate a Bill of Materials (BOM) CSV from the schematic's component data.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file (BOM uses schematic data)" },
                    "output": { "type": "string", "description": "Output CSV file path" },
                    "format": {
                        "type": "string",
                        "enum": ["csv"],
                        "description": "BOM format. KiCad 10's schematic BOM export is CSV.",
                        "default": "csv"
                    },
                    "fields": {
                        "type": "string",
                        "description": "Ordered, comma-separated columns to export, e.g. 'Reference,Value,Footprint,MPN,${QUANTITY}'. Any schematic field name works — this is how MPN/LCSC columns reach the fab. Omit for KiCAD's default Reference,Value,Footprint,QUANTITY,DNP."
                    },
                    "labels": {
                        "type": "string",
                        "description": "Ordered, comma-separated column headings matching 'fields'. Omit to label each column with its field name."
                    },
                    "group_by": {
                        "type": "string",
                        "description": "Comma-separated fields whose matching references collapse into one row, e.g. 'Value,Footprint'. Omit for one row per symbol."
                    },
                    "exclude_dnp": {
                        "type": "boolean",
                        "description": "Exclude 'Do Not Place' components",
                        "default": true
                    }
                },
                "required": ["schematic", "output"]
            }),
            |args, ctx| async move { handle_export_bom(args, ctx).await }
        ),
        tool!(
            "export_netlist",
            "Export the PCB netlist to a file in KiCAD or IPC-D-356 format.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file (or .kicad_sch for schematic netlist)" },
                    "output": { "type": "string", "description": "Output netlist file path" },
                    "format": {
                        "type": "string",
                        "description": "Netlist format: 'kicad' or 'ipc' (IPC-D-356)",
                        "default": "kicad"
                    }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_netlist(args, ctx).await }
        ),
        tool!(
            "export_specctra_dsn",
            "Export a deterministic Specctra DSN routing job from the exact live KiCad PCB \
             editor revision. Requires the named board to be open with IPC enabled. On KiCad 10, \
             an enabled authenticated ActionPlugin bridge supplies KiCad's native DSN while the \
             IPC snapshot and reverse manifest remain authoritative; otherwise the Rust exporter \
             is used. The strict Rust profile is deliberately narrow: two copper layers, \
             front-side SMD or through-hole footprints, circle/rectangle pads, one straight-line \
             closed outline, no zones, no custom DRC rules. With exporter 'auto' (default), a \
             board outside that profile is exported by KiCad's own Specctra exporter instead \
             (pcbnew Python on the same IPC snapshot): any layer count, any pad shape, arc \
             outlines, back-side parts, zones. Zones are removed from the routing job, since \
             Freerouting cannot route through Specctra planes. Plane nets (the rule \
             fanout_to_plane and check_routability share: a pour over a quarter of the board with \
             an inner layer among them, or the intent) on a solid inner plane always leave the \
             job; their pads with no way down, and vias or through-hole pads the fill misses, are \
             reported (plane_pads_unconnected, plane_status), never routed as traces. Other zone \
             nets (mixed-layer pours, outer or local pours) are routed as ordinary nets, and solid \
             plane layers are not routed on. A .kicad_dru \
             track-width minimum wider than a net's class gives the net its own DSN class \
             (widened_classes). Refill zones after import. Existing tracks and vias must be locked on \
             either path, except in a grouped export (nets / net_classes), which routes only \
             the named nets and holds everything else fixed. Writes a revision-bound reverse \
             manifest beside the DSN for SES import.",
            json!({
                "type": "object",
                "properties": {
                    "board": {
                        "type": "string",
                        "description": "Path to the .kicad_pcb file currently open in KiCad PCB Editor"
                    },
                    "output": {
                        "type": "string",
                        "description": "New .dsn file path. An existing file is replaced only when it and its manifest are an earlier export of this board by this tool, unchanged since (replaced_previous_job)"
                    },
                    "manifest_output_path": {
                        "type": "string",
                        "description": "Optional new reverse-manifest JSON path. Defaults to <output>.konnect.json. Replaced only together with its DSN, as for output."
                    },
                    "native_bridge_mode": {
                        "type": "string",
                        "enum": ["prefer", "require", "disable"],
                        "default": "disable",
                        "description": "KiCad 10 native-export policy. Rust-only 'disable' is the default; 'prefer' explicitly opts into the enabled authenticated ActionPlugin bridge with the Rust exporter as fallback; 'require' refuses fallback."
                    },
                    "exporter": {
                        "type": "string",
                        "enum": ["auto", "strict", "kicad"],
                        "default": "auto",
                        "description": "'auto': the strict Rust exporter, or KiCad's own exporter when the board is outside the strict profile. 'strict': refuse instead of falling back. 'kicad': always KiCad's exporter."
                    },
                    "nets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Grouped autoroute: route only these nets (plus any net_classes). Every other net and all existing copper, locked or not, stay as fixed obstacles; the session then holds only the group's new copper. Uses KiCad's exporter. Response: group.nets (in the job) and group.not_in_job (with the reason)."
                    },
                    "net_classes": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Grouped autoroute: route every net of these KiCad net classes ('Default' is the default class)."
                    },
                    "order_seed": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": crate::specctra::native::MAX_ORDER_SEED,
                        "default": 0,
                        "description": "Routing-order sample. Freerouting routes in the DSN's listing order and is deterministic for one job text, so one board always gives one result. A seed permutes the listing deterministically: the order of the placement's components and of the places within each, of the pins within each library image, and of the wiring's fixed wires and vias (each among its own kind); the network (nets, classes, the pins of each net), the structure, the image and padstack lists and every coordinate stay as exported: same board and seed, same job; another seed, a new sample of the sequential router. Geometry, rules and names are unchanged, so apply_specctra_ses imports any seed's session. 0 (default): the canonical order, byte-identical to an export without it. Echoed in the response, the manifest and the route log; check_routability's tiebreak names the next seed to use."
                    }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { crate::tools::routability::with_floor_report(handle_export_specctra_dsn(args, ctx).await, args) }
        ),
        tool!(
            "render_board_png",
            "Render the board (live when KiCad holds it, else the saved file) as a PNG for \
             visual review: chosen layers (default F.Cu, B.Cu, F.SilkS, Edge.Cuts) on a dark \
             background, the whole board or a region in board mm to zoom in. Returns the image \
             plus px_per_mm and the region, so pixel positions map back to board coordinates. \
             'overlay' draws courtyards, fab outlines and Edge.Cuts over the copper (back side \
             dashed), with optional reference labels, highlighted nets (the rest dimmed) and \
             courtyards coloured by check_model_fit (red = the 3D model does not fit or is \
             missing, orange = a declared stand-in).",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "layers": { "type": "array", "items": { "type": "string" } },
                    "region": {
                        "type": "object",
                        "description": "Board-mm rectangle to show; omit for the whole board",
                        "properties": { "x0": { "type": "number" }, "y0": { "type": "number" }, "x1": { "type": "number" }, "y1": { "type": "number" } },
                        "required": ["x0", "y0", "x1", "y1"],
                        "additionalProperties": false
                    },
                    "width_px": { "type": "integer", "minimum": 64, "maximum": 4096, "default": 1200 },
                    "overlay": super::board_overlay::schema(),
                    "board_source": crate::tools::board_source::board_source_schema()
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_render_board_png(args, ctx).await }
        ),
        tool!(
            "export_position_file",
            "Generate a component placement (pick-and-place) position file for SMT assembly. \
             KiCad automatically omits footprints marked exclude_from_pos_files.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output position file path" },
                    "format": {
                        "type": "string",
                        "description": "File format: 'csv' (default) or 'gerber'",
                        "enum": ["csv", "gerber"],
                        "default": "csv"
                    },
                    "side": {
                        "type": "string",
                        "description": "Board side: 'front', 'back', or 'both'",
                        "enum": ["front", "back", "both"],
                        "default": "both"
                    },
                    "units": {
                        "type": "string",
                        "description": "Coordinate units for CSV: 'mm' (default) or 'in'. Gerber position output has format-defined units.",
                        "enum": ["mm", "in"],
                        "default": "mm"
                    }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_position_file(args, ctx).await }
        ),
        tool!(
            "export_dxf",
            "Export the PCB to DXF using kicad-cli, one file per requested layer. \
             Useful for mechanical CAD interchange (enclosures, panelization, laser cutting).",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output_dir": { "type": "string", "description": "Directory to write DXF files into (one per layer)" },
                    "layers": {
                        "type": "array",
                        "description": "Layer names to export, e.g. ['Edge.Cuts', 'F.Cu']",
                        "items": { "type": "string" }
                    }
                },
                "required": ["board", "output_dir", "layers"]
            }),
            |args, ctx| async move { handle_export_dxf(args, ctx).await }
        ),
        tool!(
            "export_gencad",
            "Export the PCB in GenCAD format using kicad-cli. GenCAD is accepted by some \
             CAM and test-fixture tooling as an alternative to a raw Gerber bundle.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output .cad file path" }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_gencad(args, ctx).await }
        ),
        tool!(
            "export_ipc2581",
            "Export the PCB in IPC-2581 format using kicad-cli. IPC-2581 is a unified \
             fabrication/assembly/test data format accepted by many contract manufacturers \
             as an alternative to a Gerber + drill + BOM + pick-and-place bundle.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output file path (.xml)" },
                    "units": { "type": "string", "description": "Output units: 'mm' (default) or 'in'", "default": "mm" },
                    "compress": { "type": "boolean", "description": "Compress the output into a zip archive", "default": false }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_ipc2581(args, ctx).await }
        ),
        tool!(
            "export_odb",
            "Export the PCB in ODB++ format using kicad-cli. ODB++ is a unified fabrication \
             data format accepted by many fab houses as an alternative to a Gerber + drill bundle.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output file path" },
                    "units": { "type": "string", "description": "Output units: 'mm' (default) or 'in'", "default": "mm" },
                    "compression": { "type": "string", "description": "Compression mode: 'zip' (default), 'none', or 'tgz'", "default": "zip" }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_odb(args, ctx).await }
        ),
        tool!(
            "refill_zones",
            "Refill all copper pour zones on the board. KiCad IPC refills the complete board; per-zone selection is not available. Requires a running KiCad instance with IPC enabled.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_refill_zones(args, ctx).await }
        ),
        tool!(
            "get_drc_violations",
            "Run the Design Rule Check (DRC) on the PCB and return a list of violations. \
             Provided in `pcb_export` because the output is handy to bundle alongside \
             Gerbers when preparing a build package. For interactive / iterative DRC \
             work, prefer `run_drc` (verification toolset) — same kicad-cli check, \
             cleaner summary with error/warning counts.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Optional path to write DRC report JSON" },
                    "sync_live_board": { "type": "boolean", "default": false, "description": "Bind the requested open board, optionally refill, save and verify its persisted snapshot before CLI DRC. Finish other mutations first." },
                    "refill_zones": { "type": "boolean", "default": false, "description": "Refill before checking: persisted IPC fill with sync_live_board, analysis-only CLI fill otherwise." },
                    "severity": {
                        "type": "string",
                        "description": "Minimum severity to include: 'error', 'warning' (default), 'info'",
                        "default": "warning"
                    }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_drc_violations(args, ctx).await }
        ),
    ];
    // Pass 36: truthful 3D models (fit check, real LCSC models, 3D render).
    tools.extend(super::model_fit::tools());
    tools.push(super::model_fit::render_3d_tool());
    tools
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

async fn handle_export_gerber(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output_dir = get_path(args, "output_dir")?;
    let drill = args["drill_file"].as_bool().unwrap_or(true);

    let requested_layers = match optional_string_array(args, "layers") {
        Ok(layers) => layers,
        Err(error) => return Ok(error),
    };
    let layers = if requested_layers.is_empty() {
        let board_source = tokio::fs::read_to_string(&board).await?;
        standard_gerber_layers(&board_source)?
    } else {
        requested_layers
    };
    let layer_refs = layers.iter().map(String::as_str).collect::<Vec<_>>();

    // Ensure output dir exists
    tokio::fs::create_dir_all(&output_dir).await?;

    let cli = &ctx.config.kicad_cli;
    let mut verified_files = cli::export_gerber(cli, &board, &output_dir, &layer_refs).await?;

    if drill {
        // kicad-cli also has a dedicated drill export. Its --output is a
        // directory: the gerber directory itself, so the PTH and NPTH files
        // land beside the gerbers the way a fab expects them. The previous
        // `output_dir.join("drill.drl")` made KiCad create a *directory*
        // called drill.drl and bury the drill files inside it, where the
        // listing below never saw them.
        verified_files.extend(cli::export_drill(cli, &board, &output_dir).await?);
    }

    // Report only files that this export path verified as regular and
    // non-empty; never echo a directory listing containing stale artifacts.
    let mut files = verified_files
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    files.sort();

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output_dir": output_dir.to_str().unwrap_or(""),
            "layers": layers,
            "files": files
        }))
        .unwrap(),
    ))
}

async fn handle_export_pdf(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;

    // Collect optional layer list
    let layers: Vec<String> = args["layers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let layer_refs: Vec<&str> = layers.iter().map(|s| s.as_str()).collect();
    let black_and_white = args["black_and_white"].as_bool().unwrap_or(false);

    let cli = &ctx.config.kicad_cli;
    cli::export_pdf(cli, &board, &output, &layer_refs, black_and_white).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or(""),
            "black_and_white": black_and_white
        }))
        .unwrap(),
    ))
}

async fn handle_export_svg(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;

    let layers: Vec<String> = args["layers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let layer_refs: Vec<&str> = layers.iter().map(|s| s.as_str()).collect();
    let black_and_white = args["black_and_white"].as_bool().unwrap_or(false);

    let cli = &ctx.config.kicad_cli;
    cli::export_svg_pcb(cli, &board, &output, &layer_refs, black_and_white).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or(""),
            "black_and_white": black_and_white
        }))
        .unwrap(),
    ))
}

async fn handle_export_3d(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let format = args["format"].as_str().unwrap_or("step");
    let include_unspecified = args["include_unspecified"].as_bool().unwrap_or(false);

    let cli = &ctx.config.kicad_cli;
    cli::export_3d(cli, &board, &output, format, include_unspecified).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "format": format,
            "include_unspecified": include_unspecified,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

async fn handle_export_bom(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    let output = get_path(args, "output")?;
    let format = args["format"].as_str().unwrap_or("csv");
    if format != "csv" {
        let reason = format!("only 'csv' is supported, got '{format}'");
        return Ok(CallToolResult::error_kind(
            crate::mcp::error::ToolErrorKind::InvalidArgument {
                field: "format".to_string(),
                reason: reason.clone(),
            },
            format!("Argument 'format' is invalid: {reason}"),
        ));
    }
    let options = cli::BomOptions {
        fields: args["fields"].as_str(),
        labels: args["labels"].as_str(),
        group_by: args["group_by"].as_str(),
        // The schema has advertised this default since the tool shipped; the
        // handler never read it, so DNP parts landed in every BOM.
        exclude_dnp: args["exclude_dnp"].as_bool().unwrap_or(true),
    };

    let cli = &ctx.config.kicad_cli;
    cli::export_bom(cli, &schematic, &output, &options).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or(""),
            "format": format,
            "fields": options.fields,
            "exclude_dnp": options.exclude_dnp
        }))
        .unwrap(),
    ))
}

async fn handle_export_netlist(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let format = args["format"].as_str().unwrap_or("kicad");

    let cli = &ctx.config.kicad_cli;
    // kicad-cli `sch export netlist` works on both .kicad_sch and .kicad_pcb paths.
    // For PCB-specific netlist formats (IPC-D-356), delegate same way.
    cli::export_netlist(cli, &board, &output, format).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "format": format,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

fn extension_is(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

fn default_specctra_manifest_path(output_path: &Path) -> PathBuf {
    let mut name = output_path.as_os_str().to_os_string();
    name.push(".konnect.json");
    PathBuf::from(name)
}

fn existing_export_targets(paths: &[&Path]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| path.exists())
        .map(|path| path.display().to_string())
        .collect()
}

fn write_specctra_export_pair(
    output_path: &Path,
    dsn: &str,
    manifest_output_path: &Path,
    manifest: &str,
    order_seed: u64,
) -> anyhow::Result<()> {
    if let Some(parent) = output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create DSN output directory {}", parent.display()))?;
    }
    if let Some(parent) = manifest_output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create manifest output directory {}", parent.display()))?;
    }

    // Pass 35: a seed permutes the job's listing order (0: canonical, the
    // text unchanged); the manifest records the seed, then the DSN's hash.
    let seeded;
    let dsn = if order_seed == 0 {
        dsn
    } else {
        seeded = crate::specctra::native::seeded_dsn(dsn, order_seed);
        seeded.as_str()
    };
    let manifest = &manifest_with_dsn_hash(&manifest_with_order_seed(manifest, order_seed), dsn);
    // Both writes are create-new and individually atomic. If the second write
    // loses a race, remove only the exact DSN this call just created so callers
    // never receive half of a routing job.
    konnect_sexp::write_new_atomic(output_path, dsn)
        .with_context(|| format!("create DSN {}", output_path.display()))?;
    if let Err(error) = konnect_sexp::write_new_atomic(manifest_output_path, manifest) {
        let cleanup = std::fs::remove_file(output_path);
        if let Err(cleanup_error) = cleanup {
            return Err(anyhow::anyhow!(error)).context(format!(
                "create manifest {} failed and cleanup of newly-created DSN {} also failed: {cleanup_error}",
                manifest_output_path.display(),
                output_path.display()
            ));
        }
        return Err(anyhow::anyhow!(error))
            .with_context(|| format!("create manifest {}", manifest_output_path.display()));
    }
    Ok(())
}

fn resolve_native_bridge_mode(args: &serde_json::Value) -> &str {
    args["native_bridge_mode"].as_str().unwrap_or("disable")
}

/// Export through KiCad's own Specctra exporter (see `specctra::native`).
async fn export_specctra_with_kicad(
    ctx: &ToolContext,
    board_path: &Path,
    output_path: &Path,
    manifest_output_path: &Path,
    source_snapshot: &str,
    strict_reason: &str,
    group: Option<&crate::specctra::native::RoutingGroup>,
    saved_file: bool,
    order_seed: u64,
) -> anyhow::Result<CallToolResult> {
    let python = crate::specctra::native::kicad_python(&ctx.config.kicad_cli);
    let native = match crate::specctra::native::export(&python, board_path, source_snapshot, group).await
    {
        Ok(native) => native,
        Err(error) => {
            let reason = format!("{error:#}");
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError {
                    reason: reason.clone(),
                },
                format!(
                    "Specctra export refused: the strict exporter refused ({strict_reason}) \
                     and KiCad's exporter failed: {reason}"
                ),
            ));
        }
    };
    // The board must not have changed while KiCad's exporter ran on the copy.
    let stable = if saved_file {
        konnect_sexp::writer::read_consistent(board_path).map_err(|e| e.to_string())
    } else {
        let board_for_stability = board_path.to_path_buf();
        let addr = ctx.config.ipc_address.clone();
        with_ipc(addr, move |client| {
            let document = client.find_open_board(&board_for_stability)?;
            client.save_document_to_string_in(document)
        })
        .await?
    };
    if stable.as_deref() != Ok(source_snapshot) {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: vec![board_path.display().to_string()],
            },
            "KiCad board changed during the Specctra export; retry from a stable editor revision",
        ));
    }

    let (output, manifest_path) = (output_path.to_path_buf(), manifest_output_path.to_path_buf());
    let manifest = if saved_file {
        match serde_json::from_str::<serde_json::Value>(&native.bundle.manifest) {
            Ok(serde_json::Value::Object(mut map)) => {
                map.insert("source_basis".into(), serde_json::json!("saved_file"));
                serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap_or_else(|_| native.bundle.manifest.clone())
            }
            _ => native.bundle.manifest.clone(),
        }
    } else {
        native.bundle.manifest.clone()
    };
    let (dsn, manifest) = (native.bundle.dsn.clone(), manifest);
    task::spawn_blocking(move || write_specctra_export_pair(&output, &dsn, &manifest_path, &manifest, order_seed))
        .await
        .map_err(|error| anyhow::anyhow!("Specctra output writer panicked: {error}"))??;

    let mut warnings = Vec::new();
    if !native.left_to_planes.is_empty() {
        warnings.push(format!(
            "Plane nets {} are on solid plane layers and were left out of the routing job; the \
             refilled planes connect every pad that has a via or pour down to them.",
            serde_json::to_string(&native.left_to_planes).unwrap_or_default()
        ));
    }
    let fan_open: Vec<&crate::tools::plane_status::PlanePad> = native.plane_pads_unconnected.iter().filter(|p| !crate::tools::plane_status::is_excepted_open(p.state)).collect();
    if !fan_open.is_empty() {
        let names: Vec<String> = fan_open.iter().take(12).map(|p| format!("{} ({})", p.pad, p.net)).collect();
        warnings.push(format!(
            "{} pad(s) of the nets left to their planes have no way down yet ({}{}): the router \
             does not route them, so they stay unconnected. Fan them out first (fanout_to_plane; \
             a no_site pad names what blocks its via) or declare an intent exception and route \
             them with route_path.",
            fan_open.len(),
            names.join(", "),
            if fan_open.len() > 12 { ", …" } else { "" }
        ));
    }
    if !native.kept_for_partial_planes.is_empty() {
        warnings.push(format!(
            "Nets {} have a local pour on a power-typed layer that cannot serve their pads: they \
             are routed as ordinary nets on the signal layers, and the pour is kept (see \
             plane_status.nets[].disposition_reason).",
            serde_json::to_string(&native.kept_for_partial_planes).unwrap_or_default()
        ));
    }
    if !native.kept_nets_already_joined.is_empty() {
        warnings.push(format!(
            "Plane nets {} are kept for a mixed or outer pour, but the pour already joins all their \
             other pads, so they are left out of this job: the router would lay the whole net over \
             the pour. If a route cuts the pour, apply_specctra_ses sees the net open and rejects that route.",
            serde_json::to_string(&native.kept_nets_already_joined).unwrap_or_default()
        ));
    }
    // Pass 28, Low 5: a net already joined by its pour left the job; only
    // the others are said to stay in it.
    let mixed_in_job: Vec<&String> = native.kept_for_mixed_planes.iter().filter(|n| !native.kept_nets_already_joined.contains(n)).collect();
    if !mixed_in_job.is_empty() {
        warnings.push(format!(
            "Plane nets {} have their inner pour on a 'mixed' layer, which the router may \
             cross; they stay in the routing job and are routed as traces so the pads stay \
             connected even where other routes split the pour.",
            serde_json::to_string(&mixed_in_job).unwrap_or_default()
        ));
    }
    if !mixed_in_job.is_empty() {
        warnings.push(
            "Kept plane nets are joined by router traces where routes cut their pour. After \
             the import and a zone refill, run check_design_intent: its plane check counts the \
             pour's pieces per layer and reports the narrowest track on the net (give the net \
             current_a to have that width checked)."
                .to_string(),
        );
    }
    if !native.removed_planes.is_empty() {
        warnings.push(
            "Zones were removed from the routing job (Freerouting cannot route through Specctra \
             planes). Nets left to their planes are not in the job; every other zone net is \
             routed as an ordinary net. Refill zones after the SES import."
                .to_string(),
        );
    }
    for issue in &native.plane_fill_issues {
        warnings.push(format!(
            "{} ({}): no route joins it, since the net is not in the routing job.",
            issue["detail"].as_str().unwrap_or(""),
            issue["action"].as_str().unwrap_or("")
        ));
    }
    for layer in &native.retyped_signal_layers {
        warnings.push(format!(
            "Inner layer {} is typed signal in the board but carries the plane of {}; the DSN types it \
             power, so the router does not route on it{}. If it is a plane, type it power in Board \
             Setup; if it is a routing layer with a flood, type it mixed.",
            layer["layer"].as_str().unwrap_or(""),
            layer["plane_nets"],
            match layer["other_net_tracks"].as_u64() {
                Some(n) if n > 0 => format!(" (it holds {n} track(s) of other nets)"),
                _ => String::new(),
            }
        ));
    }
    if let Some(group) = &native.group {
        warnings.push(format!(
            "Grouped export: only the {} group net(s) are in the routing job. The {} other \
             net(s) and all existing copper are fixed obstacles, so the session holds only the \
             group's new copper. The router sees other nets' pads with the default class \
             clearance; the import's DRC checks the real rules per net.",
            group.nets.len(),
            group.nets_held_fixed
        ));
        if !group.not_in_job.is_empty() {
            warnings.push(format!(
                "{} requested net(s) are not in the routing job; see group.not_in_job.",
                group.not_in_job.len()
            ));
        }
    }
    if !native.widened_classes.is_empty() {
        warnings.push(format!(
            "{} net(s) got a DSN class of their own at the width their .kicad_dru minimum asks \
             (wider than their net class), so the router lays them at the width the import's DRC \
             checks: {}.",
            native.widened_classes.len(),
            native.widened_classes.iter().map(|w| format!("{} {} um (class {} um)", w.net, w.width_um, w.was_um)).collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(floor) = &native.clearance_floor {
        warnings.push(format!(
            "The DSN clearance of {} was below the .kicad_dru's board-wide spacing floor ('{}', {} mm) and was raised to it, so the router keeps what the import's DRC checks (clearance_floor).",
            floor.raised.iter().map(|(owner, was)| format!("{owner} ({was} um)")).collect::<Vec<_>>().join(", "),
            floor.rule,
            floor.mm
        ));
    }
    if native.custom_rules {
        warnings.push(
            "The board's .kicad_dru custom rules are not in the DSN, except track-width \
             minimums that name a net (widened_classes); the router does not see the rest. \
             The SES import runs DRC with them."
                .to_string(),
        );
    }
    let next_step: String = {
                let mut steps: Vec<String> = Vec::new();
                let excepted: Vec<String> = native.plane_pads_unconnected.iter().filter(|p| crate::tools::plane_status::is_excepted_open(p.state)).map(|p| format!("{} ({}{})", p.pad, p.net, if p.state == "excepted_island" { ", an isolated island" } else { "" })).collect();
                if !excepted.is_empty() {
                    steps.push(format!(
                        "{} pad(s) under an intent exception are not joined to their net yet ({}): no copper, or copper that reaches no plane fill or joined pad; their net is left to its plane, so the router is not given them; route each on as its exception says with route_path.",
                        excepted.len(),
                        excepted.join(", ")
                    ));
                }
                let fan_open = native.plane_pads_unconnected.iter().filter(|p| !crate::tools::plane_status::is_excepted_open(p.state)).count();
                if fan_open > 0 {
                    steps.push(format!(
                        "{fan_open} plane pad(s) will stay unconnected after routing (plane_status.unconnected_pads): fan them out (fanout_to_plane) before or after routing; the router is not given them."
                    ));
                }
                for issue in &native.plane_fill_issues {
                    steps.push(format!("{} (plane_fill_issues).", issue["detail"].as_str().unwrap_or("")));
                }
                if !native.kept_plane_pads_unconnected.is_empty() {
                    // Outer-only plane nets cannot be fanned out (final check, Low).
                    let outer: std::collections::BTreeSet<&str> = native.plane_status["nets"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|n| n["disposition"] == "kept_no_inner_plane")
                        .filter_map(|n| n["net"].as_str())
                        .collect();
                    let (out_pads, in_pads): (Vec<_>, Vec<_>) = native.kept_plane_pads_unconnected.iter().partition(|p| outer.contains(p.net.as_str()));
                    if !in_pads.is_empty() {
                        steps.push(format!(
                            "{} open pad(s) of plane nets kept in the job (kept_plane_pads_unconnected) are left out of the routing job: routes that join plane pads by traces are rejected by apply_specctra_ses; fan them out (fanout_to_plane), or declare an intent exception with its source.",
                            in_pads.len()
                        ));
                    }
                    if !out_pads.is_empty() {
                        steps.push(format!(
                            "{} open pad(s) of plane nets with only an outer-layer pour are left out of the routing job; fanout_to_plane cannot reach an outer pour: join each to the pour with route_path (a track and a via), or declare the no_plane intent exception with its source.",
                            out_pads.len()
                        ));
                    }
                }
                // No demand: lead with the actions, not the router (review Low).
                if native.nets_to_route.is_empty() {
                    let none = "No routing demand: the board's copper already joins the pins of every net in the job (nets_to_route is empty), so there is nothing to autoroute.";
                    if steps.is_empty() {
                        format!("{none} Run check_routability or run_drc to confirm.")
                    } else {
                        format!("{none} Next: {}", steps.join(" "))
                    }
                } else if steps.is_empty() {
                    format!("route_specctra_dsn, then apply_specctra_ses (accept 'per_net'): {} net(s) to route.", native.nets_to_route.len())
                } else {
                    format!("route_specctra_dsn, then apply_specctra_ses (accept 'per_net'): {} net(s) to route; also: {}", native.nets_to_route.len(), steps.join(" "))
                }
            };
    Ok(CallToolResult::text(
        json!({
            "success": true,
            "next_step": next_step,
            "method": "kicad_native_pcbnew",
            "strict_exporter_refusal": strict_reason,
            "board": board_path,
            "output": output_path,
            "manifest_output_path": manifest_output_path,
            "source_sha256": native.bundle.source_sha256,
            "component_count": native.bundle.component_count,
            "pad_count": native.bundle.pad_count,
            "net_count": native.bundle.net_count,
            "routing_class_count": native.bundle.class_count,
            "copper_layers": native.copper_layers,
            "power_layers_not_routed": native.power_layers,
            "removed_planes": native.removed_planes,
            "left_to_planes": native.left_to_planes,
            "kept_for_mixed_planes": native.kept_for_mixed_planes,
            "kept_for_partial_planes": native.kept_for_partial_planes,
            "plane_pads_unconnected": native.plane_pads_unconnected.len(),
            "plane_status": native.plane_status,
            "widened_classes": native.widened_classes,
            "clearance_floor": native.clearance_floor,
            "plane_fill_issues": native.plane_fill_issues,
            "kept_plane_pads_unconnected": native.kept_plane_pads_unconnected,
            "kept_nets_already_joined": native.kept_nets_already_joined,
            "nets_to_route": native.nets_to_route,
            "retyped_signal_layers": native.retyped_signal_layers,
            "group": native.group,
            // Pass 35: the routing-order sample this job is (0: canonical).
            "order_seed": order_seed,
            "warnings": warnings,
            "capabilities": {
                "dsn_export_available": true,
                "source_revision_bound": true,
                "supported_profile": "kicad_native"
            }
        })
        .to_string(),
    ))
}

/// The routing group from `nets` and `net_classes`; `None` when neither is
/// given. Empty arrays and blank names are refused.
fn routing_group_argument(
    args: &serde_json::Value,
) -> Result<Option<crate::specctra::native::RoutingGroup>, CallToolResult> {
    let mut group = crate::specctra::native::RoutingGroup::default();
    for (field, target) in [("nets", &mut group.nets), ("net_classes", &mut group.classes)] {
        let value = &args[field];
        if value.is_null() {
            continue;
        }
        let Some(items) = value.as_array() else {
            return Err(invalid_export_argument(field, "must be an array of names"));
        };
        if items.is_empty() {
            return Err(invalid_export_argument(field, "must name at least one; omit it for the whole board"));
        }
        for item in items {
            match item.as_str().map(str::trim) {
                Some(name) if !name.is_empty() => {
                    target.insert(name.to_string());
                }
                _ => return Err(invalid_export_argument(field, "every entry must be a non-empty name")),
            }
        }
    }
    Ok((!group.nets.is_empty() || !group.classes.is_empty()).then_some(group))
}

async fn handle_export_specctra_dsn(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let mut replaced: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut exported: Option<String> = None;
    let result = export_specctra_dsn_impl(args, ctx, &mut replaced, &mut exported).await;
    // Review L2: the earlier job was set aside, not deleted: a failed
    // re-export puts it back; a successful one drops it.
    let failed = result.as_ref().map(|r| r.is_error).unwrap_or(true);
    for (original, backup) in &replaced {
        if failed {
            let _ = std::fs::remove_file(original);
            let _ = std::fs::rename(backup, original);
        } else {
            let _ = std::fs::remove_file(backup);
        }
    }
    let mut result = result?;
    if result.is_error {
        return Ok(result);
    }
    if let Some(crate::mcp::protocol::ToolContent::Text { text }) = result.content.first_mut() {
        if let Ok(mut body) = serde_json::from_str::<serde_json::Value>(text) {
            // Pass 31 (board run #12): say that an earlier job of this tool's was replaced.
            if !replaced.is_empty() {
                body["replaced_previous_job"] = serde_json::json!(true);
            }
            // Pass 35: the job in the route log (when the board has one).
            log_export(args, exported.as_deref(), &mut body);
            *text = body.to_string();
        }
    }
    Ok(result)
}

/// Pass 35: an `export` event in the board's route log (started here when
/// the board has none yet, review L6), with the job's scope, seed,
/// DSN hash and the board it read. An earlier export of the very same job
/// (same board state, scope and seed) is named in the reply
/// (`repeated_job`): Freerouting is deterministic for one job text, so the
/// same job gives the same result.
fn log_export(args: &serde_json::Value, exported: Option<&str>, body: &mut serde_json::Value) {
    use crate::tools::route_log;
    let (Some(board), Some(output)) = (args["board"].as_str(), body["output"].as_str()) else { return };
    let board = PathBuf::from(board);
    // Review L6: an export before any pre-check or import starts the log
    // (as apply_specctra_ses's import does), so its repeat is flagged too.
    let seed = body["order_seed"].as_u64().unwrap_or(0);
    let nets: Vec<String> = body["group"]["nets"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
    let job = if body["group"].is_object() { "group" } else { "board" };
    let job_sha256 = std::fs::read(output).ok().map(|bytes| {
        use sha2::{Digest, Sha256};
        Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>()
    });
    let earlier = route_log::read(&board).into_iter().rev().find(|e| {
        e.kind == "export" && e.exported_sha256.is_some() && e.exported_sha256.as_deref() == exported && e.job.as_deref() == Some(job) && e.nets == nets && e.order_seed.unwrap_or(0) == seed
    });
    if let Some(e) = earlier {
        body["repeated_job"] = serde_json::json!({
            "order_seed": seed,
            "exported_at_unix": e.at_unix,
            "note": "this exact job (this board state, scope and order_seed) was exported before (route log): Freerouting is deterministic for one job text, so routing it again gives the same result; for a new sample export with another order_seed (check_routability's tiebreak names the next one)",
        });
    }
    let event = route_log::Event {
        kind: "export".into(),
        nets,
        order_seed: Some(seed),
        job: Some(job.to_string()),
        exported_sha256: exported.map(str::to_string),
        job_sha256,
        ..Default::default()
    };
    if let Err(error) = route_log::append(&board, event) {
        body["route_log_note"] = serde_json::json!(format!("the route log could not be written ({error:#})"));
    }
}

#[cfg(test)]
mod export_log_tests {
    use super::*;
    use crate::tools::route_log;
    use serde_json::json;

    /// Pass 35: an export is logged (starting the route log when there is
    /// none, review L6) with its scope, nets, seed and the board state it read; the same job again
    /// (state, scope, nets, seed) is flagged `repeated_job`, another seed or
    /// scope or board state is not.
    #[test]
    fn an_export_is_logged_and_a_repeat_of_one_job_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("X.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb)").unwrap();
        let out = dir.path().join("job.dsn");
        std::fs::write(&out, "(pcb job)").unwrap();
        let args = json!({"board": board, "output": out});
        let body = |seed: u64, group: Option<&[&str]>| {
            let mut b = json!({"output": out, "order_seed": seed});
            if let Some(nets) = group {
                b["group"] = json!({"nets": nets});
            }
            b
        };
        // Review L6: no route log yet: the export starts it, and its
        // repeat (the first job of the loop below) is flagged.
        assert!(!route_log::exists(&board));
        let mut b = body(0, None);
        log_export(&args, Some("S1"), &mut b);
        assert!(route_log::exists(&board) && b.get("repeated_job").is_none());
        let mut runs = Vec::new();
        for (state, seed, group) in [("S1", 0, None), ("S1", 1, None), ("S1", 0, Some(&["/A"][..])), ("S2", 0, None), ("S1", 1, None), ("S1", 0, Some(&["/A"][..]))] {
            let mut b = body(seed, group);
            log_export(&args, Some(state), &mut b);
            runs.push(b.get("repeated_job").map(|r| r["order_seed"].as_u64().unwrap()));
        }
        assert_eq!(runs, vec![Some(0), None, None, None, Some(1), Some(0)]);
        let events: Vec<route_log::Event> = route_log::read(&board).into_iter().filter(|e| e.kind == "export").skip(1).collect();
        assert_eq!(events.len(), 6);
        assert_eq!(events[2].job.as_deref(), Some("group"));
        assert_eq!(events[2].nets, vec!["/A".to_string()]);
        assert_eq!(events[1].order_seed, Some(1));
        assert_eq!(events[0].exported_sha256.as_deref(), Some("S1"));
        let want: String = {
            use sha2::{Digest, Sha256};
            Sha256::digest(b"(pcb job)").iter().map(|b| format!("{b:02x}")).collect()
        };
        assert_eq!(events[0].job_sha256.as_deref(), Some(want.as_str()));
        assert!(events.iter().all(|e| e.board_sha256.is_none()), "an export reads the board; it is no board state of the log");
    }

    #[test]
    fn order_seed_argument_and_manifest() {
        assert_eq!(order_seed_argument(&json!({})).unwrap(), 0);
        assert_eq!(order_seed_argument(&json!({"order_seed": 9})).unwrap(), 9);
        assert!(order_seed_argument(&json!({"order_seed": -1})).is_err());
        let m = r#"{"schema": 1, "board_path": "/x"}"#;
        assert_eq!(manifest_with_order_seed(m, 0), m);
        let v: serde_json::Value = serde_json::from_str(&manifest_with_order_seed(m, 5)).unwrap();
        assert_eq!(v["order_seed"], 5);
        assert_eq!(v["board_path"], "/x");
    }
}

/// The DSN and manifest at these paths are an earlier export of this board
/// by this tool: the manifest names the board and records the DSN's sha256
/// (written since Pass 31), and the DSN on disk has that hash. Anything else
/// is not Konnect's to replace.
pub(crate) fn own_previous_job(dsn: &Path, manifest: &Path, board: &Path) -> bool {
    let (Ok(dsn_text), Ok(manifest_text)) = (std::fs::read_to_string(dsn), std::fs::read_to_string(manifest)) else { return false };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&manifest_text) else { return false };
    let Ok(board) = board.canonicalize() else { return false };
    manifest["board_path"].as_str() == Some(board.display().to_string().as_str())
        && manifest["dsn_sha256"].as_str() == Some(crate::tools::route_log::sha256_hex(&dsn_text).as_str())
}

/// Pass 35: the manifest with the job's `order_seed` when it is not the
/// canonical 0 (a canonical export's manifest is unchanged). Not JSON
/// (tests): unchanged.
pub(crate) fn manifest_with_order_seed(manifest: &str, order_seed: u64) -> String {
    if order_seed == 0 {
        return manifest.to_string();
    }
    match serde_json::from_str::<serde_json::Value>(manifest) {
        Ok(serde_json::Value::Object(mut map)) => {
            map.insert("order_seed".into(), serde_json::json!(order_seed));
            serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap_or_else(|_| manifest.to_string())
        }
        _ => manifest.to_string(),
    }
}

/// Pass 35: `order_seed` from the arguments: absent is 0 (canonical).
fn order_seed_argument(args: &serde_json::Value) -> Result<u64, CallToolResult> {
    match &args["order_seed"] {
        serde_json::Value::Null => Ok(0),
        value => value
            .as_u64()
            .filter(|s| *s <= crate::specctra::native::MAX_ORDER_SEED)
            .ok_or_else(|| invalid_export_argument("order_seed", format!("must be an integer from 0 to {}", crate::specctra::native::MAX_ORDER_SEED))),
    }
}

/// The manifest with the DSN's sha256, so a later export can tell its own
/// job from a file it must not replace. Not JSON (tests): unchanged.
pub(crate) fn manifest_with_dsn_hash(manifest: &str, dsn: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(manifest) {
        Ok(serde_json::Value::Object(mut map)) => {
            map.insert("dsn_sha256".into(), serde_json::json!(crate::tools::route_log::sha256_hex(dsn)));
            serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap_or_else(|_| manifest.to_string())
        }
        _ => manifest.to_string(),
    }
}

async fn export_specctra_dsn_impl(
    args: &serde_json::Value,
    ctx: &ToolContext,
    replaced: &mut Vec<(PathBuf, PathBuf)>,
    exported: &mut Option<String>,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let output_path = get_path(args, "output")?;
    let manifest_output_path = args["manifest_output_path"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_specctra_manifest_path(&output_path));
    let native_bridge_mode = resolve_native_bridge_mode(args);
    let exporter = args["exporter"].as_str().unwrap_or("auto");
    if !matches!(exporter, "auto" | "strict" | "kicad") {
        return Ok(invalid_export_argument(
            "exporter",
            "must be 'auto', 'strict', or 'kicad'",
        ));
    }
    let group = match routing_group_argument(args) {
        Ok(group) => group,
        Err(refusal) => return Ok(refusal),
    };
    let order_seed = match order_seed_argument(args) {
        Ok(seed) => seed,
        Err(refusal) => return Ok(refusal),
    };
    if group.is_some() && exporter == "strict" {
        return Ok(invalid_export_argument(
            "exporter",
            "a grouped export ('nets' or 'net_classes') uses KiCad's exporter; use 'auto' or 'kicad'",
        ));
    }

    if !extension_is(&board_path, "kicad_pcb") {
        return Ok(invalid_export_argument(
            "board",
            "must have the .kicad_pcb extension",
        ));
    }
    if !extension_is(&output_path, "dsn") {
        return Ok(invalid_export_argument(
            "output",
            "must have the .dsn extension",
        ));
    }
    if output_path == manifest_output_path {
        return Ok(invalid_export_argument(
            "manifest_output_path",
            "must not name the DSN output path",
        ));
    }
    if !matches!(native_bridge_mode, "prefer" | "require" | "disable") {
        return Ok(invalid_export_argument(
            "native_bridge_mode",
            "must be 'prefer', 'require', or 'disable'",
        ));
    }
    let mut conflicts = existing_export_targets(&[&output_path, &manifest_output_path]);
    if conflicts.len() == 2 && own_previous_job(&output_path, &manifest_output_path, &board_path) {
        for path in [&output_path, &manifest_output_path] {
            let backup = path.with_file_name(format!("{}.konnect-previous", path.file_name().and_then(|n| n.to_str()).unwrap_or("job")));
            std::fs::rename(path, &backup).with_context(|| format!("set the earlier job {} aside", path.display()))?;
            replaced.push((path.clone(), backup));
        }
        conflicts.clear();
    }
    if !conflicts.is_empty() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: conflicts.clone(),
            },
            format!(
                "Specctra export is non-destructive; remove or choose new output paths: {} (only a DSN and manifest pair this tool wrote for this board, unchanged since, is replaced)",
                conflicts.join(", ")
            ),
        ));
    }
    let board_path = board_path
        .canonicalize()
        .with_context(|| format!("resolve board {}", board_path.display()))?;
    let custom_rules_path = board_path.with_extension("kicad_dru");
    if custom_rules_path.is_file() && exporter == "strict" {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::HandlerError {
                reason: format!(
                    "custom DRC rules are outside the first supported routing profile: {}",
                    custom_rules_path.display()
                ),
            },
            format!(
                "Specctra export refused: custom DRC rules are outside the first supported routing profile ({})",
                custom_rules_path.display()
            ),
        ));
    }
    let board_for_ipc = board_path.clone();
    let addr = ctx.config.ipc_address.clone();
    let export = with_ipc(addr, move |client| {
        let document = client.find_open_board(&board_for_ipc)?;
        let before = client.save_document_to_string_in(document.clone())?;
        let rules = client.get_effective_routing_rules_in(document.clone())?;
        let after = client.save_document_to_string_in(document)?;
        if before != after {
            anyhow::bail!(
                "KiCad board changed while routing rules were captured; retry from a stable editor revision"
            );
        }
        Ok((before, rules))
    })
    .await?;
    let (source_snapshot, rules) = match export {
        Ok(captured) => {
            *exported = Some(crate::tools::route_log::sha256_hex(&captured.0));
            captured
        }
        Err(reason) => {
            // Pass 31 (board run #14): KiCad closed or holding no editor for
            // the board: export the saved file with KiCad's own exporter.
            let probe = crate::tools::with_bound_board_ipc_classified(ctx, &board_path, |_, _| Ok(())).await?;
            // Pass 33 and final check N2: the startup-race rule every
            // saved-file gate uses (bounded in time; a project manager that
            // answers "no PCB editor" is not starting this board).
            let answer = match &probe {
                Ok(crate::tools::BoardBinding::Unserved { absence: crate::tools::BoardEditorAbsence::NoPcbEditor, .. }) => Some(crate::tools::pcb_board::KiCadAnswer::NoPcbEditor),
                Ok(crate::tools::BoardBinding::Unserved { .. }) => Some(crate::tools::pcb_board::KiCadAnswer::Inconclusive),
                Err(konnect_ipc::IpcFailure::Unreachable(_)) => Some(crate::tools::pcb_board::KiCadAnswer::NoAnswer),
                Err(konnect_ipc::IpcFailure::Target { error, .. }) if crate::tools::pcb_board::kicad_still_loading(error) => Some(crate::tools::pcb_board::KiCadAnswer::NoBoardDocument),
                Err(konnect_ipc::IpcFailure::Target { error, .. }) if error.proves_not_open() => Some(crate::tools::pcb_board::KiCadAnswer::OtherBoards),
                _ => None,
            };
            if let Some(refusal) = answer.and_then(|a| crate::tools::pcb_board::startup_race_refusal(ctx, &board_path, "Specctra export", a)) {
                return Ok(refusal);
            }
            let closed = match probe {
                Ok(crate::tools::BoardBinding::Unserved { .. }) | Err(konnect_ipc::IpcFailure::Unreachable(_)) => true,
                Err(konnect_ipc::IpcFailure::Target { error, .. }) => error.proves_not_open(),
                _ => false,
            };
            if !closed || exporter == "strict" {
                return Ok(CallToolResult::error_kind(
                    ToolErrorKind::HandlerError {
                        reason: reason.clone(),
                    },
                    format!("Specctra export refused: {reason}{}", if closed { " (with KiCad closed only KiCad's exporter runs: use exporter 'auto' or 'kicad')" } else { "" }),
                ));
            }
            let snapshot = konnect_sexp::writer::read_consistent(&board_path)
                .map_err(|e| anyhow::anyhow!("read {}: {e}", board_path.display()))?;
            *exported = Some(crate::tools::route_log::sha256_hex(&snapshot));
            let mut result = export_specctra_with_kicad(
                ctx,
                &board_path,
                &output_path,
                &manifest_output_path,
                &snapshot,
                "KiCad is closed: the saved board file is exported",
                group.as_ref(),
                true,
                order_seed,
            )
            .await?;
            // Review L1: only a successful export carries the saved-file note.
            if result.is_error {
                return Ok(result);
            }
            if let Some(crate::mcp::protocol::ToolContent::Text { text }) = result.content.first_mut() {
                if let Ok(mut body) = serde_json::from_str::<serde_json::Value>(text) {
                    body["basis"] = serde_json::json!("saved_file");
                    body["basis_note"] = serde_json::json!(if !matches!(crate::tools::live_board::editor_lock(&board_path), crate::tools::live_board::EditorLock::Absent) {
                        "KiCad's editor lock for this board is present but no KiCad answers: the saved file may be older than an editor's unsaved work"
                    } else {
                        "exported from the saved file; apply_specctra_ses accepts this job once KiCad holds this same board (the file unchanged since the export)"
                    });
                    *text = body.to_string();
                }
            }
            return Ok(result);
        }
    };
    // The strict exporter first, unless the caller asked for KiCad's or the
    // board carries custom rules (which only KiCad's exporter can ignore with
    // a warning; the strict profile refuses them).
    let strict = if group.is_some() {
        Err("grouped export ('nets' or 'net_classes')".to_string())
    } else if exporter == "kicad" || custom_rules_path.is_file() {
        Err("custom DRC rules or exporter 'kicad'".to_string())
    } else {
        crate::specctra::export_dsn(&board_path, &source_snapshot, &rules)
            .map_err(|error| format!("{error:#}"))
    };
    let baseline = match strict {
        Ok(baseline) => baseline,
        Err(reason) if exporter == "strict" => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError {
                    reason: reason.clone(),
                },
                format!("Specctra export refused: {reason}"),
            ));
        }
        Err(strict_reason) => {
            return export_specctra_with_kicad(
                ctx,
                &board_path,
                &output_path,
                &manifest_output_path,
                &source_snapshot,
                &strict_reason,
                group.as_ref(),
                false,
                order_seed,
            )
            .await;
        }
    };
    // Preserve the method string shipped with the Rust exporter so existing
    // callers do not break when the optional native path is introduced.
    let mut method = "kicad_ipc_snapshot";
    let mut bridge_pid = None;
    let mut bridge_protocol_version = None;
    let mut bridge_diagnostics = Vec::new();
    let export = if native_bridge_mode == "disable" {
        baseline
    } else {
        let attempt = crate::native_specctra_bridge::try_export(&board_path).await;
        bridge_diagnostics = attempt.diagnostics;
        if let Some(native) = attempt.export {
            let board_for_stability = board_path.clone();
            let addr = ctx.config.ipc_address.clone();
            let stable = with_ipc(addr, move |client| {
                let document = client.find_open_board(&board_for_stability)?;
                client.save_document_to_string_in(document)
            })
            .await?;
            let stable = match stable {
                Ok(stable) => stable,
                Err(reason) => {
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::HandlerError {
                            reason: reason.clone(),
                        },
                        format!("Specctra export refused after native bridge call: {reason}"),
                    ));
                }
            };
            if stable != source_snapshot {
                return Ok(CallToolResult::error_kind(
                    ToolErrorKind::Conflict {
                        paths: vec![board_path.display().to_string()],
                    },
                    "KiCad board changed during native Specctra export; retry from a stable editor revision",
                ));
            }
            match crate::specctra::adopt_native_dsn(baseline.clone(), native.dsn) {
                Ok(adopted) => {
                    method = "kicad10_native_actionplugin";
                    bridge_pid = Some(native.plugin_pid);
                    bridge_protocol_version = Some(native.protocol_version);
                    adopted
                }
                Err(error) if native_bridge_mode == "prefer" => {
                    bridge_diagnostics.push(format!(
                        "native DSN semantic validation failed; used Rust fallback: {error:#}"
                    ));
                    baseline
                }
                Err(error) => {
                    return Ok(CallToolResult::error(format!(
                        "KiCad native Specctra export was required but its semantic validation failed: {error:#}"
                    )));
                }
            }
        } else if native_bridge_mode == "require" {
            return Ok(CallToolResult::error(format!(
                "KiCad 10 native Specctra bridge was required but unavailable: {}",
                bridge_diagnostics.join("; ")
            )));
        } else {
            baseline
        }
    };

    let output_for_write = output_path.clone();
    let manifest_for_write = manifest_output_path.clone();
    let dsn_for_write = export.dsn.clone();
    let manifest_text_for_write = export.manifest.clone();
    task::spawn_blocking(move || {
        write_specctra_export_pair(
            &output_for_write,
            &dsn_for_write,
            &manifest_for_write,
            &manifest_text_for_write,
            order_seed,
        )
    })
    .await
    .map_err(|error| anyhow::anyhow!("Specctra output writer panicked: {error}"))??;

    Ok(CallToolResult::text(
        json!({
            "success": true,
            "method": method,
            "native_bridge_mode": native_bridge_mode,
            "native_bridge_pid": bridge_pid,
            "native_bridge_protocol_version": bridge_protocol_version,
            "native_bridge_diagnostics": bridge_diagnostics,
            "board": board_path,
            "output": output_path,
            "manifest_output_path": manifest_output_path,
            "source_sha256": export.source_sha256,
            "component_count": export.component_count,
            "pad_count": export.pad_count,
            "net_count": export.net_count,
            "routing_class_count": export.class_count,
            "order_seed": order_seed,
            "capabilities": {
                "dsn_export_available": true,
                "ses_import_available": false,
                "freerouting_bridge_available": false,
                "source_revision_bound": true,
                "supported_profile": "two_layer_front_side_circle_rect_no_existing_routing_or_zones"
            }
        })
        .to_string(),
    ))
}


/// Set the SVG root's viewBox (and its mm width/height) and put a background
/// rectangle under everything. KiCad's layer colours are made for a dark
/// background; a transparent PNG reads poorly.
fn frame_board_svg(svg: &str, view: Option<(f64, f64, f64, f64)>) -> anyhow::Result<(String, (f64, f64, f64, f64))> {
    let root_start = svg.find("<svg").context("SVG has no root element")?;
    let root_end = root_start + svg[root_start..].find('>').context("unterminated SVG root")?;
    let root = &svg[root_start..root_end];
    let attr = |name: &str| -> Option<String> {
        let at = root.find(&format!("{name}=\""))? + name.len() + 2;
        Some(root[at..at + root[at..].find('"')?].to_string())
    };
    let current: Vec<f64> = attr("viewBox")
        .context("SVG root has no viewBox")?
        .split_whitespace()
        .filter_map(|v| v.parse().ok())
        .collect();
    anyhow::ensure!(current.len() == 4, "unexpected SVG viewBox");
    let vb = view.unwrap_or((current[0], current[1], current[2], current[3]));
    let mut new_root = root.to_string();
    for (name, value) in [
        ("viewBox", format!("{:.4} {:.4} {:.4} {:.4}", vb.0, vb.1, vb.2, vb.3)),
        ("width", format!("{:.4}mm", vb.2)),
        ("height", format!("{:.4}mm", vb.3)),
    ] {
        if let Some(old) = attr(name) {
            new_root = new_root.replacen(&format!("{name}=\"{old}\""), &format!("{name}=\"{value}\""), 1);
        }
    }
    let background = format!(
        "\n<rect x=\"{:.4}\" y=\"{:.4}\" width=\"{:.4}\" height=\"{:.4}\" fill=\"#0b1626\"/>",
        vb.0, vb.1, vb.2, vb.3
    );
    Ok((format!("{}{}>{}{}", &svg[..root_start], new_root, background, &svg[root_end + 1..]), vb))
}

async fn handle_render_board_png(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    use base64::Engine;
    let board = get_path(args, "board")?;
    let layers: Vec<String> = args["layers"]
        .as_array()
        .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_else(|| ["F.Cu", "B.Cu", "F.SilkS", "Edge.Cuts"].iter().map(|s| s.to_string()).collect());
    let width_px = args["width_px"].as_u64().unwrap_or(1200).clamp(64, 4096) as u32;
    // "overlay": outlines, labels, nets and model-fit colours (Pass 36).
    let overlay = match super::board_overlay::parse(args) {
        Ok(o) => o,
        Err(e) => return Ok(e),
    };
    let source = match crate::tools::board_source::BoardSource::from_args(args) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let read = crate::tools::board_source::read_board(ctx, &board, source, "board render", |client, document| {
        client.save_document_to_string_in(document)
    })
    .await?;
    let (snapshot, from) = match read {
        crate::tools::board_source::BoardRead::Live(text) => (text, "live".to_string()),
        crate::tools::board_source::BoardRead::Saved(saved) => (
            std::fs::read_to_string(&board).with_context(|| format!("read {}", board.display()))?,
            format!("saved file ({})", saved.detail()),
        ),
        crate::tools::board_source::BoardRead::Refused(result) => return Ok(result),
    };
    let tree = konnect_sexp::parse_sexp(&snapshot).context("parse board")?;
    let Some((bx0, by0, bx1, by1)) = konnect_sexp::board::board_outline_bbox(&tree) else {
        return Ok(invalid_export_argument("board", "the board has no readable Edge.Cuts outline to frame"));
    };
    let dir = tempfile::tempdir()?;
    let stem = board.file_stem().context("board has no name")?;
    let copy = dir.path().join(stem).with_extension("kicad_pcb");
    std::fs::write(&copy, &snapshot)?;
    if board.with_extension("kicad_pro").is_file() {
        std::fs::copy(board.with_extension("kicad_pro"), copy.with_extension("kicad_pro"))?;
    }
    let svg_path = dir.path().join("board.svg");
    // kicad-cli paints layers in the order given, later on top. Draw back to
    // front so a B.Cu pour cannot hide the front copper and silkscreen.
    let depth = |layer: &str| match layer {
        l if l.starts_with("B.") => 0,
        l if l.starts_with("In") => 1,
        "F.Cu" => 2,
        "F.Paste" | "F.Mask" | "F.Adhes" => 3,
        "F.SilkS" | "F.Silkscreen" | "F.Fab" | "F.CrtYd" | "F.Courtyard" => 4,
        _ => 5,
    };
    let mut layers = layers;
    layers.sort_by_key(|l| depth(l));
    let layer_refs: Vec<&str> = layers.iter().map(String::as_str).collect();
    cli::export_svg_pcb_board_area(&ctx.config.kicad_cli, &copy, &svg_path, &layer_refs).await?;
    let svg = std::fs::read_to_string(&svg_path)?;
    // The board-area SVG puts the outline's top-left at (0, 0); KiCad trims
    // the edge-line width evenly, so centre the difference.
    let (_, full) = frame_board_svg(&svg, None)?;
    let origin = (bx0 + ((bx1 - bx0) - full.2) / 2.0, by0 + ((by1 - by0) - full.3) / 2.0);
    let region = args.get("region").filter(|r| !r.is_null()).map(|r| {
        (r["x0"].as_f64(), r["y0"].as_f64(), r["x1"].as_f64(), r["y1"].as_f64())
    });
    let view = match region {
        None => None,
        Some((Some(x0), Some(y0), Some(x1), Some(y1))) if x1 > x0 && y1 > y0 => {
            Some((x0 - origin.0, y0 - origin.1, x1 - x0, y1 - y0))
        }
        Some(_) => return Ok(invalid_export_argument("region", "needs x0 < x1 and y0 < y1, in board mm")),
    };
    let (mut framed, vb) = frame_board_svg(&svg, view)?;
    let mut overlay_meta = serde_json::Value::Null;
    if let Some(opts) = &overlay {
        let mut verdicts = std::collections::HashMap::new();
        let mut fit_summary = serde_json::Value::Null;
        let mut fit_notes = serde_json::Value::Null;
        let mut attribution = serde_json::Value::Null;
        if opts.model_fit {
            let footprints = super::model_fit::read_footprints(&tree);
            let board_dir = board.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
            let vars = opts.model_vars.clone();
            let rows = task::spawn_blocking(move || {
                let mut cache = super::model_fit::ShapeCache::new();
                super::model_fit::fit_rows(&footprints, &board_dir, &vars, None, &mut cache)
            })
            .await?;
            for r in &rows {
                // A footprint's worst model decides its colour (rows are worst first).
                verdicts.entry(r.reference.clone()).or_insert(r.verdict);
            }
            fit_summary = super::model_fit::summary_json(&rows);
            fit_notes = json!(super::model_fit::headline(&rows));
            let a = super::model_fit::attribution_of(&rows);
            if !a.is_empty() {
                attribution = json!(a);
            }
        }
        let px_per_mm = width_px as f64 / vb.2;
        let (fragment, legend) = super::board_overlay::build(&tree, origin, vb, px_per_mm, opts, &verdicts);
        framed = super::board_overlay::insert(&framed, &fragment);
        overlay_meta = json!({ "legend": legend, "model_fit": fit_summary });
        if !fit_notes.is_null() {
            overlay_meta["model_fit_headline"] = fit_notes;
        }
        if !attribution.is_null() {
            overlay_meta["attribution"] = attribution;
        }
    }
    let rendered = match konnect_render::svg_to_png(framed.as_bytes(), width_px) {
        Ok(r) => r,
        Err(e) => return Ok(CallToolResult::error(format!("render failed: {e:#}"))),
    };
    let meta = json!({
        "board": board,
        "source": from,
        "layers": layers,
        "region_mm": { "x0": r3(vb.0 + origin.0), "y0": r3(vb.1 + origin.1), "x1": r3(vb.0 + vb.2 + origin.0), "y1": r3(vb.1 + vb.3 + origin.1) },
        "width_px": rendered.width_px,
        "height_px": rendered.height_px,
        "px_per_mm": r3(rendered.width_px as f64 / vb.2),
        "note": "pixel (px, py) is board (x0 + px / px_per_mm, y0 + py / px_per_mm)",
        "overlay": overlay_meta
    });
    Ok(CallToolResult {
        content: vec![
            crate::mcp::protocol::ToolContent::Text { text: meta.to_string() },
            crate::mcp::protocol::ToolContent::Image {
                data: base64::engine::general_purpose::STANDARD.encode(&rendered.png),
                mime_type: "image/png".into(),
            },
        ],
        is_error: false,
    })
}

fn r3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

async fn handle_export_position_file(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let format = args["format"].as_str().unwrap_or("csv");
    let side = args["side"].as_str().unwrap_or("both");
    let units = args["units"].as_str().unwrap_or("mm");

    if let Err((field, reason)) = validate_position_values(format, side, units) {
        return Ok(invalid_export_argument(field, reason));
    }

    let cli = &ctx.config.kicad_cli;
    cli::export_position_file(cli, &board, &output, format, units, side).await?;

    let mut result = json!({
        "success": true,
        "format": format,
        "side": side,
        "output": output.to_str().unwrap_or("")
    });
    if format != "gerber" {
        result["units"] = json!(units);
    }
    Ok(CallToolResult::text(
        serde_json::to_string(&result).unwrap(),
    ))
}

async fn handle_export_dxf(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output_dir = get_path(args, "output_dir")?;
    // Required here, unlike `export_pdf`/`export_svg` where it is genuinely
    // optional. An omitted `layers` became an empty vec, and `cli.rs` only
    // passes `--layers` when the list is non-empty — so the flag vanished from
    // the kicad-cli command line and kicad-cli applied its own default layer
    // set. Files appeared in `output_dir` and the tool reported success for an
    // export nobody specified (#218).
    let layers: Vec<String> = match require_array(args, "layers") {
        Ok(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Err(e) => return Ok(e),
    };
    let layer_refs: Vec<&str> = layers.iter().map(|s| s.as_str()).collect();

    tokio::fs::create_dir_all(&output_dir).await?;

    let cli = &ctx.config.kicad_cli;
    cli::export_dxf(cli, &board, &output_dir, &layer_refs).await?;

    let mut files = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&output_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            files.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    files.sort();

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output_dir": output_dir.to_str().unwrap_or(""),
            "files": files
        }))
        .unwrap(),
    ))
}

async fn handle_export_gencad(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;

    let cli = &ctx.config.kicad_cli;
    cli::export_gencad(cli, &board, &output).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

async fn handle_export_ipc2581(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let units = args["units"].as_str().unwrap_or("mm");
    let compress = args["compress"].as_bool().unwrap_or(false);

    let cli = &ctx.config.kicad_cli;
    cli::export_ipc2581(cli, &board, &output, units, compress).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "units": units,
            "compressed": compress,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

async fn handle_export_odb(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let units = args["units"].as_str().unwrap_or("mm");
    let compression = args["compression"].as_str().unwrap_or("zip");

    let cli = &ctx.config.kicad_cli;
    cli::export_odb(cli, &board, &output, units, compression).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "units": units,
            "compression": compression,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

async fn handle_refill_zones(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    match super::drc::refill(ctx, &board).await? {
        Ok(()) => Ok(CallToolResult::text(
            serde_json::to_string(&json!({
                "success": true,
                "method": "ipc",
                "zones_refilled": true,
                "saved": false,
                "board": board.to_str().unwrap_or("")
            }))
            .unwrap(),
        )),
        Err(error) => Ok(error),
    }
}

async fn handle_get_drc_violations(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let severity_filter = args["severity"].as_str().unwrap_or("warning");
    let min_rank = severity_rank(severity_filter);

    let (report, provenance) = match super::drc::run(ctx, &board, args).await? {
        Ok(result) => result,
        Err(error) => return Ok(error),
    };

    // Optionally write report
    if let Some(out_path) = args["output"].as_str() {
        let publication = async {
            let json = serde_json::to_string_pretty(&report)?;
            super::drc::write_report(out_path, &json).await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(error) = publication {
            return super::drc::report_write_failure(&provenance, &board, out_path, error);
        }
    }

    let filtered: Vec<_> = report
        .all()
        .filter(|v| severity_rank(&v.severity) >= min_rank)
        .collect();

    let summary = json!({
        "total": report.all().count(),
        "source": provenance.source,
        "live_board_synced": provenance.live_board_synced,
        "zones_refilled": provenance.zones_refilled,
        "zone_refill_source": provenance.zone_refill_source,
        "design_rule_violations": report.violations.len(),
        "unconnected_items": report.unconnected_items.as_ref().map(Vec::len),
        "schematic_parity": report.schematic_parity.as_ref().map(Vec::len),
        "categories_not_reported": report.missing_categories(),
        "schematic_parity_diagnostic": report.schematic_parity_diagnostic,
        "filtered_count": filtered.len(),
        "severity_filter": severity_filter,
        "violations": filtered.iter().map(|v| json!({
            "severity": v.severity,
            "rule": v.rule,
            "description": v.description,
            "pos": v.pos.as_ref().map(|p| json!({ "x": p.x, "y": p.y })),
            "items": v.items
        })).collect::<Vec<_>>()
    });

    Ok(CallToolResult::text(
        serde_json::to_string(&summary).unwrap(),
    ))
}

#[cfg(test)]
mod new_export_format_tests {
    //! Tests for `export_dxf`/`export_gencad`/`export_ipc2581`/`export_odb`.
    //!
    //! These handlers shell out to `kicad-cli`, which isn't available in CI
    //! (see ROADMAP.md's "mocked IPC endpoint" item — no kicad-cli mock exists
    //! yet either), so we can only test what's reachable without it:
    //! argument validation (missing required args fail before ever touching
    //! `kicad-cli`) and that a missing/unconfigured `kicad-cli` binary produces
    //! a clean error instead of a panic.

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

    #[test]
    fn specctra_manifest_defaults_beside_dsn() {
        assert_eq!(
            default_specctra_manifest_path(Path::new("build/clock.dsn")),
            PathBuf::from("build/clock.dsn.konnect.json")
        );
    }

    #[test]
    fn rust_specctra_export_is_the_default_path() {
        assert_eq!(resolve_native_bridge_mode(&json!({})), "disable");
        assert_eq!(
            resolve_native_bridge_mode(&json!({ "native_bridge_mode": "prefer" })),
            "prefer"
        );
    }

    #[test]
    fn specctra_pair_writer_removes_partial_dsn_if_manifest_creation_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dsn = dir.path().join("board.dsn");
        let manifest = dir.path().join("board.dsn.konnect.json");
        std::fs::write(&manifest, "owned by another process").expect("seed conflict");

        let error = write_specctra_export_pair(&dsn, "(pcb board)", &manifest, "{}", 0)
            .expect_err("existing manifest must be preserved");

        assert!(error.to_string().contains("create manifest"));
        assert!(!dsn.exists(), "a failed pair must not leave a DSN behind");
        assert_eq!(
            std::fs::read_to_string(manifest).unwrap(),
            "owned by another process"
        );
    }

    #[tokio::test]
    async fn specctra_export_reports_existing_output_as_structured_conflict() {
        let dir = tempfile::tempdir().expect("tempdir");
        let board = dir.path().join("board.kicad_pcb");
        let output = dir.path().join("board.dsn");
        std::fs::write(&board, "(kicad_pcb)").expect("board fixture");
        std::fs::write(&output, "do not replace").expect("seed conflict");

        let result =
            handle_export_specctra_dsn(&json!({ "board": board, "output": output }), &test_ctx())
                .await
                .expect("conflict is an MCP result");

        assert!(result.is_error);
        assert_eq!(
            crate::mcp::error::extract_error_kind(&result).as_deref(),
            Some("conflict")
        );
        assert_eq!(std::fs::read_to_string(output).unwrap(), "do not replace");
    }

    #[tokio::test]
    async fn strict_specctra_export_refuses_custom_rule_file_before_ipc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let board = dir.path().join("board.kicad_pcb");
        let rules = dir.path().join("board.kicad_dru");
        let output = dir.path().join("board.dsn");
        std::fs::write(&board, "(kicad_pcb)").expect("board fixture");
        std::fs::write(&rules, "(rule custom)").expect("custom rules fixture");

        let result =
            // Only the strict exporter refuses custom rules; 'auto' hands the
            // board to KiCad's exporter, which leaves them to the import's DRC.
            handle_export_specctra_dsn(
                &json!({ "board": board, "output": output, "exporter": "strict" }),
                &test_ctx(),
            )
            .await
            .expect("unsupported profile is an MCP result");

        assert!(result.is_error);
        assert!(!output.exists());
        let text = match result.content.first().unwrap() {
            crate::mcp::protocol::ToolContent::Text { text } => text,
            _ => panic!("expected text result"),
        };
        assert!(text.contains("custom DRC rules"), "{text}");
    }

    #[tokio::test]
    async fn export_dxf_missing_board_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "output_dir": "out", "layers": ["Edge.Cuts"] });
        assert!(handle_export_dxf(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_dxf_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output_dir": dir.path().join("out").to_str().unwrap(),
            "layers": ["Edge.Cuts", "F.Cu"]
        });
        // kicad_cli is "" in test_ctx, so spawning must fail — but as a
        // returned error, not a panic.
        assert!(handle_export_dxf(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_gencad_missing_output_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "board": "board.kicad_pcb" });
        assert!(handle_export_gencad(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_gencad_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output": dir.path().join("board.cad").to_str().unwrap()
        });
        assert!(handle_export_gencad(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_ipc2581_missing_board_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "output": "board.xml" });
        assert!(handle_export_ipc2581(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_ipc2581_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output": dir.path().join("board.xml").to_str().unwrap(),
            "units": "mm",
            "compress": true
        });
        assert!(handle_export_ipc2581(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_odb_missing_output_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "board": "board.kicad_pcb" });
        assert!(handle_export_odb(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_odb_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output": dir.path().join("board_odb.zip").to_str().unwrap(),
            "units": "mm",
            "compression": "zip"
        });
        assert!(handle_export_odb(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_bom_rejects_a_format_kicad_cannot_produce() {
        let ctx = test_ctx();
        let result = handle_export_bom(
            &json!({
                "schematic": "/tmp/design.kicad_sch",
                "output": "/tmp/bom.xlsx",
                "format": "xlsx"
            }),
            &ctx,
        )
        .await
        .expect("validation does not spawn kicad-cli");

        assert!(result.is_error);
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text error, got {other:?}"),
        };
        let error: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["error"]["field"], "format");
    }
}

/// `export_dxf` declares `layers` required and defaulted it to an empty list.
/// `cli.rs` only passes `--layers` when the list is non-empty, so the flag
/// vanished from the kicad-cli command line entirely and kicad-cli applied its
/// own default layer set — a different export than the one asked for, reported
/// as success (#218).
///
/// `export_pdf` and `export_svg` share the same reading code but declare
/// `layers` optional, and must keep accepting its absence.
#[cfg(test)]
mod required_layers_tests {
    use super::*;
    use crate::tools::ServerConfig;
    use serde_json::json;
    use std::sync::Arc;

    fn ctx() -> Arc<ToolContext> {
        Arc::new(ToolContext::new(
            ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            Arc::new(crate::router::ToolRouter::new()),
        ))
    }

    fn schema_requires(tool_name: &str, key: &str) -> bool {
        tools()
            .into_iter()
            .find(|t| t.name == tool_name)
            .unwrap_or_else(|| panic!("{tool_name} is registered"))
            .input_schema["required"]
            .as_array()
            .map(|r| r.iter().any(|v| v.as_str() == Some(key)))
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn export_dxf_refuses_a_missing_layers_argument() {
        assert!(schema_requires("export_dxf", "layers"));
        let dir = tempfile::tempdir().unwrap();
        let def = tools()
            .into_iter()
            .find(|t| t.name == "export_dxf")
            .expect("registered");
        let result = (def.handler)(
            &json!({
                "board": dir.path().join("b.kicad_pcb").display().to_string(),
                "output_dir": dir.path().join("out").display().to_string(),
            }),
            ctx(),
        )
        .await
        .expect("no anyhow");

        assert!(result.is_error);
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(parsed["error"]["kind"], "invalid_argument");
        assert_eq!(parsed["error"]["field"], "layers");
        assert!(
            !dir.path().join("out").exists(),
            "a refused export must not create its output directory"
        );
    }

    /// The neighbouring exporters read `layers` the same way but do not require
    /// it. Requiring it there would break every caller that omits it today.
    #[test]
    fn export_pdf_and_svg_keep_layers_optional() {
        for tool_name in ["export_pdf", "export_svg", "export_gerber"] {
            assert!(
                !schema_requires(tool_name, "layers"),
                "{tool_name} must keep `layers` optional"
            );
        }
    }
}

#[cfg(test)]
mod fabrication_option_tests {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use serde_json::json;
    use std::sync::Arc;

    fn ctx() -> ToolContext {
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

    #[test]
    fn default_gerbers_include_only_manufacturing_layers() {
        // KiCad 9 output from the IPC test fixture, including the real layer
        // table order and every documentation-only layer this filter excludes.
        let board = include_str!("../../../konnect-ipc/tests/fixtures/live_ipc.kicad_pcb");
        assert_eq!(
            standard_gerber_layers(board).unwrap(),
            [
                "F.Cu",
                "B.Cu",
                "F.SilkS",
                "B.SilkS",
                "F.Mask",
                "B.Mask",
                "Edge.Cuts"
            ]
        );
    }

    #[test]
    fn public_schemas_describe_the_options_that_reach_kicad() {
        let gerber = tools()
            .into_iter()
            .find(|tool| tool.name == "export_gerber")
            .unwrap();
        assert!(gerber.input_schema["properties"]["layers"]["description"]
            .as_str()
            .unwrap()
            .contains("auto-select"));

        let position = tools()
            .into_iter()
            .find(|tool| tool.name == "export_position_file")
            .unwrap();
        assert_eq!(
            position.input_schema["properties"]["units"]["enum"],
            json!(["mm", "in"])
        );
        assert_eq!(
            position.input_schema["properties"]["side"]["enum"],
            json!(["front", "back", "both"])
        );
        assert!(position.description.contains("exclude_from_pos_files"));
    }

    #[tokio::test]
    async fn impossible_gerber_side_is_rejected_before_running_kicad() {
        let result = handle_export_position_file(
            &json!({
                "board": "/tmp/board.kicad_pcb",
                "output": "/tmp/positions.gbr",
                "format": "gerber",
                "side": "both",
                "units": "mm"
            }),
            &ctx(),
        )
        .await
        .unwrap();
        assert!(result.is_error);
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text error, got {other:?}"),
        };
        let error: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["error"]["field"], "side");
    }

    #[test]
    fn malformed_layer_items_name_their_index() {
        let error = optional_string_array(&json!({ "layers": ["F.Cu", 7] }), "layers")
            .expect_err("numeric layer must be rejected");
        let text = match error.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text error, got {other:?}"),
        };
        let error: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["error"]["field"], "layers[1]");
    }
}

#[cfg(test)]
mod routing_group_argument_tests {
    use super::routing_group_argument;
    use serde_json::json;

    #[test]
    fn nets_and_classes_make_a_group_and_bad_entries_are_refused() {
        assert_eq!(routing_group_argument(&json!({})).unwrap(), None);
        let group = routing_group_argument(&json!({ "nets": ["/SDA", " /SCL "], "net_classes": ["Power"] }))
            .unwrap()
            .unwrap();
        assert_eq!(group.nets.into_iter().collect::<Vec<_>>(), ["/SCL", "/SDA"]);
        assert_eq!(group.classes.into_iter().collect::<Vec<_>>(), ["Power"]);
        assert!(routing_group_argument(&json!({ "nets": [] })).is_err());
        assert!(routing_group_argument(&json!({ "nets": [""] })).is_err());
        assert!(routing_group_argument(&json!({ "net_classes": "Power" })).is_err());
    }
}
