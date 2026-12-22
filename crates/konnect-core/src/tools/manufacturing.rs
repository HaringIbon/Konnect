//! `manufacturing` toolset — Design-to-fab pipeline: export packages, cost estimation, validation.
//!
//! Orchestrates gerber export, BOM generation, and pick-and-place file creation
//! into a single manufacturing-ready package for a specific fab house.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, ToolContext, ToolDef};
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tracing::{debug, error, info};

use super::{cli, jlcpcb_midpoints, pcb_export};

// ─── Tool definitions ─────────────────────────────────────────────────────────

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "export_manufacturing_package",
            "Generate ALL files needed for PCB fabrication and assembly in one call: \
             Gerbers, drill files, BOM (fab-house format), and pick-and-place positions. \
             Targets a specific fab house (JLCPCB, PCBWay, etc.). JLCPCB assembly requires the exact board open in KiCad with IPC enabled; native pad midpoints and board exports use one stable live snapshot.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file (for BOM generation)" },
                    "output_dir": { "type": "string", "description": "Directory to write all output files" },
                    "fab_house": {
                        "type": "string",
                        "description": "Target manufacturer: 'jlcpcb' (default), 'pcbway', 'oshpark', 'generic'",
                        "default": "jlcpcb"
                    },
                    "include_assembly": {
                        "type": "boolean",
                        "description": "Include BOM + pick-and-place files for SMT assembly",
                        "default": true
                    },
                    "bom_fields": {
                        "type": "string",
                        "description": "Ordered, comma-separated BOM columns, e.g. 'Reference,Value,Footprint,MPN,${QUANTITY}'. Any schematic field name works — this is how MPN/LCSC columns reach the fab. Omit for KiCAD's default Reference,Value,Footprint,QUANTITY,DNP."
                    },
                    "bom_labels": {
                        "type": "string",
                        "description": "Ordered, comma-separated BOM column headings matching 'bom_fields'. Omit to label each column with its field name."
                    },
                    "allow_unsourced": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "JLCPCB assembly: references that may lack an LCSC number (consigned or hand-soldered parts). Every other BOM row without a valid LCSC number makes the package incomplete."
                    },
                    "bom_group_by": {
                        "type": "string",
                        "description": "Comma-separated fields whose matching references collapse into one BOM row, e.g. 'Value,Footprint'."
                    },
                    "gerber_layers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Exact Gerber layers. Omit or pass [] to auto-select enabled copper, F/B.Mask, F/B.SilkS, and Edge.Cuts while excluding documentation layers."
                    },
                    "position_side": {
                        "type": "string",
                        "enum": ["front", "back", "both"],
                        "description": "Board side(s) in the assembly position file.",
                        "default": "both"
                    },
                    "position_units": {
                        "type": "string",
                        "enum": ["mm", "in"],
                        "description": "Coordinate units in the assembly position file. JLCPCB assembly requires 'mm'.",
                        "default": "mm"
                    },
                    "jlcpcb_cpl_corrections_path": {
                        "type": "string",
                        "description": "Optional path to a versioned JLCPCB CPL correction-policy JSON file. Project footprint rules override built-in rules, and exact designator overrides take highest precedence. Used only when fab_house is 'jlcpcb'."
                    },
                    "require_checks": {
                        "type": "boolean",
                        "description": "The package is checked on the exact board text it is plotted from: KiCad's DRC with the project rules, zones refilled (0 errors, 0 unconnected) and as saved (the stored fills; a difference means the fills are stale). true (default): a failed or missing check makes the package incomplete. false: the package can be complete without them; the reply then says 'unchecked' and lists what failed. package-check.json in output_dir records complete, the warnings, the checks, the saved board file's sha256 (board_sha256, as sha256sum prints it), the content hashes of the saved file and of the plotted text, and the sha256 of every file. The Gerber zip is built only for a complete package; an incomplete one leaves INCOMPLETE-DO-NOT-UPLOAD.txt instead.",
                        "default": true
                    },
                    "allow_unsaved_changes": {
                        "type": "boolean",
                        "description": "When the board is open in KiCad, the package is plotted from KiCad's live board. If that differs in content from the saved file (unsaved changes), the package cannot be matched with the file on disk or in git. false (default): that makes the package incomplete. true: accepted and listed in notes.",
                        "default": false
                    }
                },
                "required": ["board", "output_dir"]
            }),
            |args, ctx| async move { handle_export_manufacturing_package(args, ctx).await }
        ),
        tool!(
            "validate_for_manufacturing",
            "Pre-flight check before ordering: verifies the design is ready for the target \
             fab house. Runs KiCad's DRC and checks board outline, design rules, footprints, \
             and routing evidence. Returns NOT READY — never READY — if \
             DRC reports errors or could not be run, so a READY verdict always rests on \
             evidence rather than on an absence of findings.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "fab_house": {
                        "type": "string",
                        "description": "Target manufacturer: 'jlcpcb', 'pcbway', 'oshpark'",
                        "default": "jlcpcb"
                    }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_validate_for_manufacturing(args, ctx).await }
        ),
        tool!(
            "estimate_cost",
            "Estimate the total manufacturing cost for PCB fabrication and assembly at a given fab house. \
             Counts components from board footprints and returns an itemized rough estimate: \
             PCB, components, assembly, and total.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "fab_house": {
                        "type": "string",
                        "description": "'jlcpcb' (default), 'pcbway'",
                        "default": "jlcpcb"
                    },
                    "quantity": {
                        "type": "integer",
                        "description": "Number of boards to manufacture",
                        "default": 5
                    },
                    "layers": {
                        "type": "integer",
                        "description": "Copper layer count to quote at (2, 4, 6). Defaults to the count the board file declares; when given and different, the response reports both under board.copper_layers / board.board_copper_layers and warns."
                    }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_estimate_cost(args, ctx).await }
        ),
    ]
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

async fn handle_export_manufacturing_package(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output_dir = get_path(args, "output_dir")?;
    let fab_house = args["fab_house"].as_str().unwrap_or("jlcpcb");
    let include_assembly = args["include_assembly"].as_bool().unwrap_or(true);
    let is_jlcpcb = fab_house == "jlcpcb";
    let schematic = args["schematic"].as_str().map(PathBuf::from);
    let requested_gerber_layers = match pcb_export::optional_string_array(args, "gerber_layers") {
        Ok(layers) => layers,
        Err(error) => return Ok(error),
    };
    let position_side = args["position_side"].as_str().unwrap_or("both");
    let position_units = args["position_units"].as_str().unwrap_or("mm");
    let jlcpcb_cpl_corrections_path = if args.get("jlcpcb_cpl_corrections_path").is_some() {
        Some(get_path(args, "jlcpcb_cpl_corrections_path")?)
    } else {
        None
    };
    if let Err((field, reason)) =
        pcb_export::validate_position_values("csv", position_side, position_units)
    {
        let public_field = match field {
            "side" => "position_side",
            "units" => "position_units",
            other => other,
        };
        return Ok(invalid_manufacturing_argument(public_field, reason));
    }
    if is_jlcpcb && include_assembly && position_units != "mm" {
        return Ok(invalid_manufacturing_argument(
            "position_units",
            "JLCPCB CPL coordinates must use millimetres",
        ));
    }
    if jlcpcb_cpl_corrections_path.is_some() && (!is_jlcpcb || !include_assembly) {
        return Ok(invalid_manufacturing_argument(
            "jlcpcb_cpl_corrections_path",
            "requires fab_house='jlcpcb' and include_assembly=true",
        ));
    }

    // Establish native geometry before creating/publishing any output. Keep the
    // staging owner alive for every CLI board export, not just CPL.
    let snapshot = if is_jlcpcb && include_assembly {
        match super::with_board_ipc_classified(ctx, &board, jlcpcb_midpoints::capture).await? {
            Ok(snapshot) => Some(snapshot),
            Err(error) => return Ok(midpoint_failure(error)),
        }
    } else {
        None
    };
    let gerber_layers = if requested_gerber_layers.is_empty() {
        let board_source = match &snapshot {
            Some(snapshot) => snapshot.contents.clone(),
            None => tokio::fs::read_to_string(&board).await?,
        };
        pcb_export::standard_gerber_layers(&board_source)?
    } else {
        requested_gerber_layers
    };
    let snapshot_directory = if snapshot.is_some() {
        Some(tempfile::tempdir()?)
    } else {
        None
    };
    let export_board = if let (Some(snapshot), Some(directory)) = (&snapshot, &snapshot_directory) {
        let staged = directory
            .path()
            .join(board.file_name().context("board missing filename")?);
        tokio::fs::write(&staged, &snapshot.contents).await?;
        let project = board.with_extension("kicad_pro");
        if project.try_exists()? {
            tokio::fs::copy(project, staged.with_extension("kicad_pro")).await?;
        }
        staged
    } else {
        board.clone()
    };

    info!(
        board = %board.display(),
        output_dir = %output_dir.display(),
        fab_house = %fab_house,
        include_assembly = include_assembly,
        "[BETA] Generating manufacturing package"
    );

    tokio::fs::create_dir_all(&output_dir).await?;

    let cli_path = &ctx.config.kicad_cli;
    let mut files_generated = Vec::new();
    let mut verified_paths = Vec::new();
    let mut warnings = Vec::new();
    let mut notes_unchecked: Vec<String> = Vec::new();

    // Review G-M2: the package is tied to checks of the exact board text it
    // is plotted from, and to that text's hash.
    let require_checks = args["require_checks"].as_bool().unwrap_or(true);
    let export_text = tokio::fs::read_to_string(&export_board).await.with_context(|| format!("read {}", export_board.display()))?;
    // Review H-L1: three hashes, each named for what it is of. The plotted
    // text's content hash (canonical tokens, `route_log::sha256_hex`) ties the
    // checks to the files; `board_sha256` is the saved file's bytes, so it
    // matches `sha256sum` of the file on disk or in a git checkout; the saved
    // file's content hash tells "KiCad holds unsaved changes" from "same
    // board" (the live text and the saved file of one state hash the same).
    let plotted_sha256 = crate::tools::route_log::sha256_hex(&export_text);
    let saved_bytes = tokio::fs::read(&board).await.with_context(|| format!("read {}", board.display()))?;
    let board_sha256 = bytes_sha256(&saved_bytes);
    let saved_content_sha256 = crate::tools::route_log::sha256_hex(&String::from_utf8_lossy(&saved_bytes));
    drop(saved_bytes);
    let allow_unsaved_changes = args["allow_unsaved_changes"].as_bool().unwrap_or(false);
    let checks = package_checks(cli_path, &board, &export_text).await;
    let mut check_failures = checks.failures();
    if require_checks {
        warnings.extend(check_failures.iter().cloned());
    } else {
        notes_unchecked.extend(check_failures.iter().cloned());
    }
    let mut cpl_designators = None;
    let mut bom_designators = None;
    let mut cpl_orientation_evidence = None;
    let mut cpl_not_placed: Vec<NotPlaced> = Vec::new();
    let mut bom_not_placed_removed: Vec<String> = Vec::new();

    // 1. Export Gerbers
    let gerber_dir = output_dir.join("gerbers");
    tokio::fs::create_dir_all(&gerber_dir).await?;
    let gerber_layer_refs = gerber_layers.iter().map(String::as_str).collect::<Vec<_>>();
    match cli::export_gerber(cli_path, &export_board, &gerber_dir, &gerber_layer_refs).await {
        Ok(gerber_files) => {
            info!(files = gerber_files.len(), "[BETA] Gerber export succeeded");
            verified_paths.extend(gerber_files.iter().cloned());
            files_generated.push(json!({
                "type": "gerber",
                "path": gerber_dir.to_str().unwrap_or(""),
                "layers": gerber_layers.clone(),
                "files": gerber_files.iter().map(|path| path.to_str().unwrap_or("")).collect::<Vec<_>>()
            }));
        }
        Err(e) => {
            error!(error = %e, "[BETA] Gerber export failed");
            warnings.push(format!("Gerber export failed: {}", e));
        }
    }

    // 2. Export drill files, into the gerber directory so a fab receives the
    //    plated and non-plated Excellon files alongside the layers they belong
    //    to. `--output` is a directory; the old `output_dir.join("drill.drl")`
    //    made KiCad create a directory named drill.drl, so the package
    //    advertised a "drill" file that was really an empty-looking folder and
    //    the real Excellon output never appeared in the file list at all.
    match cli::export_drill(cli_path, &export_board, &gerber_dir).await {
        Ok(drill_files) => {
            info!(files = drill_files.len(), "[BETA] Drill export succeeded");
            verified_paths.extend(drill_files.iter().cloned());
            for file in &drill_files {
                files_generated.push(json!({
                    "type": "drill",
                    "path": file.to_str().unwrap_or("")
                }));
            }
        }
        Err(e) => {
            error!(error = %e, "[BETA] Drill export failed");
            warnings.push(format!("Drill export failed: {e}"));
        }
    }

    // 3. Assembly files (BOM + pick-and-place)
    if include_assembly {
        // Pick-and-place (position file). KiCad's native CSV is retained for
        // generic callers. JLCPCB receives a structurally parsed CPL with the
        // exact vendor column contract instead of a header text replacement.
        let project_name = board
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("board");
        let pos_path = if is_jlcpcb {
            output_dir.join(format!("CPL-{project_name}.csv"))
        } else {
            output_dir.join("positions.csv")
        };
        let position_result = if is_jlcpcb {
            export_jlcpcb_cpl(
                cli_path,
                &export_board,
                &pos_path,
                position_side,
                jlcpcb_cpl_corrections_path.as_deref(),
                &snapshot
                    .as_ref()
                    .context("JLCPCB snapshot missing")?
                    .midpoints,
            )
            .await
            .map(Some)
        } else {
            cli::export_position_file(
                cli_path,
                &board,
                &pos_path,
                "csv",
                position_units,
                position_side,
            )
            .await
            .map(|()| None)
        };
        match position_result {
            Ok(export) => {
                info!("[BETA] Position file export succeeded");
                if let Some(export) = export {
                    cpl_designators = Some(export.designators);
                    cpl_orientation_evidence = Some(export.orientation_evidence.clone());
                    cpl_not_placed = export.not_placed;
                }
                verified_paths.push(pos_path.clone());
                let mut generated = json!({
                    "type": "pick_and_place",
                    "path": pos_path.to_str().unwrap_or(""),
                    "format": "csv",
                    "units": position_units,
                    "side": position_side
                });
                if let Some(evidence) = &cpl_orientation_evidence {
                    generated["placement_orientation"] = json!(evidence);
                }
                files_generated.push(generated);
            }
            Err(e) => {
                error!(error = %e, "[BETA] Position file export failed");
                warnings.push(format!("Position file export failed: {e:#}"));
            }
        }

        // BOM
        if let Some(ref sch) = schematic {
            let bom_path = if is_jlcpcb {
                output_dir.join(format!("BOM-{project_name}.csv"))
            } else {
                output_dir.join("bom.csv")
            };
            // Without bom_fields the package gets kicad-cli's fixed
            // Reference,Value,Footprint,QUANTITY,DNP set — no MPN, no supplier
            // part number, nothing a fab can source a part from.
            // JLCPCB's template columns by default, grouped so two parts with
            // different LCSC numbers never share a row.
            let jlc_default = is_jlcpcb && args["bom_fields"].as_str().is_none();
            let bom_options = cli::BomOptions {
                fields: args["bom_fields"]
                    .as_str()
                    .or(jlc_default.then_some("Value,Reference,Footprint,LCSC")),
                labels: args["bom_labels"]
                    .as_str()
                    .or(jlc_default.then_some("Comment,Designator,Footprint,LCSC Part #")),
                group_by: args["bom_group_by"]
                    .as_str()
                    .or(jlc_default.then_some("Value,Footprint,LCSC")),
                exclude_dnp: is_jlcpcb,
            };
            let bom_result = if is_jlcpcb {
                cli::export_bom_with_ref_range_delimiter(cli_path, sch, &bom_path, &bom_options, "")
                    .await
            } else {
                cli::export_bom(cli_path, sch, &bom_path, &bom_options).await
            };
            match bom_result {
                Ok(()) => {
                    let parsed = if is_jlcpcb {
                        let mut source = tokio::fs::read_to_string(&bom_path).await?;
                        // Footprints that are not placements leave the BOM
                        // too, so they neither need an LCSC number nor make
                        // the CPL look short.
                        match drop_unplaced_bom_designators(&source, &cpl_not_placed) {
                            Ok((Some(rewritten), removed)) => {
                                match cli::publish_verified_bytes(&bom_path, rewritten.as_bytes(), "JLCPCB BOM").await {
                                    Ok(()) => {
                                        source = rewritten;
                                        bom_not_placed_removed = removed;
                                    }
                                    Err(e) => warnings.push(format!("JLCPCB BOM rewrite failed: {e:#}")),
                                }
                            }
                            Ok((None, _)) => {}
                            Err(e) => warnings.push(format!("JLCPCB BOM placement filter failed: {e:#}")),
                        }
                        let allowed: BTreeSet<String> = args["allow_unsourced"]
                            .as_array()
                            .map(|refs| refs.iter().filter_map(|r| r.as_str().map(str::to_string)).collect())
                            .unwrap_or_default();
                        // Review E-M4, E-L2, E-L4: the LCSC column, the parts
                        // taken out of the BOM, and every number checked as
                        // assign_lcsc_parts checks it.
                        let db = super::integration::resolve_db_path(&json!({}), ctx);
                        let (src, sch_path, not_placed, removed, allowed_refs) =
                            (source.clone(), sch.clone(), cpl_not_placed.clone(), bom_not_placed_removed.clone(), allowed.clone());
                        match tokio::task::spawn_blocking(move || jlcpcb_bom_checks(&src, &sch_path, &db, &not_placed, &removed, &allowed_refs)).await {
                            Ok(problems) => warnings.extend(problems),
                            Err(e) => warnings.push(format!("JLCPCB BOM checks stopped: {e}")),
                        }
                        jlcpcb_bom_designators(&source).map(Some)
                    } else {
                        Ok(None)
                    };
                    match parsed {
                        Ok(designators) => {
                            info!("[BETA] BOM export succeeded");
                            bom_designators = designators;
                            verified_paths.push(bom_path.clone());
                            files_generated.push(json!({
                                "type": "bom",
                                "path": bom_path.to_str().unwrap_or(""),
                                "format": "csv",
                                "fields": bom_options.fields
                            }));
                        }
                        Err(e) => {
                            error!(error = %e, "[BETA] JLCPCB BOM validation failed");
                            warnings.push(format!("JLCPCB BOM validation failed: {e:#}"));
                        }
                    }
                }
                Err(e) => {
                    error!(error = %e, "[BETA] BOM export failed");
                    warnings.push(format!("BOM export failed: {}", e));
                }
            }
        } else {
            warnings.push("No schematic provided — BOM not generated. Pass 'schematic' for full assembly package.".to_string());
        }

        if is_jlcpcb {
            if let (Some(cpl), Some(bom)) = (&cpl_designators, &bom_designators) {
                if let Some(mismatch) = jlcpcb_designator_mismatch(cpl, bom, &cpl_not_placed) {
                    warnings.push(mismatch);
                }
            }
        }
    }

    // Review 2b2 L-4: kicad-cli plotted from the file, not from the text
    // that was checked and hashed; the file must still be that text, or
    // the package is not the checked board.
    let after = tokio::fs::read_to_string(&export_board).await.map(|t| crate::tools::route_log::sha256_hex(&t));
    if after.as_ref().ok() != Some(&plotted_sha256) {
        let line = format!(
            "the board file changed while the package was made (checked and hashed {plotted_sha256}, now {}): the files may not be the checked board. Export again with the board left alone",
            after.as_ref().map_or_else(|e| format!("unreadable: {e}"), String::clone)
        );
        warnings.push(line.clone());
        check_failures.push(line);
    }
    // Review H-L1: the stamp names the saved file; it must still be that file.
    let saved_after = tokio::fs::read(&board).await.map(|b| bytes_sha256(&b));
    if let Some(warning) = saved_file_changed_warning(snapshot.is_some(), &board_sha256, &saved_after) {
        warnings.push(warning);
    }
    // A package of the live board that differs from the saved file cannot be
    // matched with the file in git. The caller may accept it, by name.
    let live_matches_saved = snapshot.as_ref().map(|_| plotted_sha256 == saved_content_sha256);
    let mut notes_package: Vec<String> = Vec::new();
    match unsaved_changes(live_matches_saved, allow_unsaved_changes) {
        Some(Ok(note)) => notes_package.push(note),
        Some(Err(warning)) => warnings.push(warning),
        None => {}
    }

    // JLCPCB's PCB order takes one zip of the Gerber and drill files. Built
    // only from this run's verified files, so a stale file in the directory
    // cannot ride along, and only for a package with no warning at all
    // (review H-M2: the zip is the file a person uploads; round 2c built it
    // before the BOM, LCSC and board-changed checks, so an INCOMPLETE package
    // kept one).
    let stem = board.file_stem().and_then(|s| s.to_str()).unwrap_or("board");
    let zip_path = output_dir.join(format!("gerbers-{stem}.zip"));
    if is_jlcpcb && warnings.is_empty() {
        let members: Vec<PathBuf> = verified_paths.iter().filter(|p| p.starts_with(&gerber_dir)).cloned().collect();
        match write_zip(&zip_path, &members) {
            Ok(()) => {
                verified_paths.push(zip_path.clone());
                files_generated.push(json!({
                    "type": "gerber_zip",
                    "path": zip_path.to_str().unwrap_or(""),
                    "members": members.len()
                }));
            }
            Err(e) => warnings.push(format!("Gerber zip failed: {e:#}")),
        }
    }
    // Review E-L8, H-M2: no zip of an earlier run, and none of this run,
    // beside the files of an incomplete package.
    if !warnings.is_empty() && zip_path.exists() {
        match std::fs::remove_file(&zip_path) {
            Ok(()) => notes_package.push(format!("No Gerber zip: the package is incomplete; the earlier {} was removed", zip_path.display())),
            Err(e) => warnings.push(format!("the package is incomplete and the earlier {} could not be removed ({e}): do not upload it", zip_path.display())),
        }
    } else if !warnings.is_empty() && is_jlcpcb {
        notes_package.push("No Gerber zip: the package is incomplete".to_string());
    }

    // Derive the public file list only from artifacts the CLI boundary already
    // verified as regular and non-empty. A stale or empty directory entry can
    // no longer make an incomplete package look successful (#252).
    let mut all_files = verified_paths
        .iter()
        .map(|path| {
            path.strip_prefix(&output_dir)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect::<Vec<_>>();
    all_files.sort();
    all_files.dedup();

    let complete = warnings.is_empty();
    let checked = check_failures.is_empty();
    let unsaved_accepted = unsaved_changes_accepted(live_matches_saved, allow_unsaved_changes);

    // Review H-M2: an incomplete package says so in the folder itself, not
    // only in this reply; a complete one removes an earlier marker. Review
    // R3-L6: in the gerbers/ folder too, so that folder zipped by hand
    // carries it.
    let marker = output_dir.join(INCOMPLETE_MARKER);
    let gerber_marker = gerber_dir.join(INCOMPLETE_MARKER);
    let marker_written = if complete {
        for m in [&marker, &gerber_marker] {
            if m.exists() {
                if let Err(e) = std::fs::remove_file(m) {
                    notes_package.push(format!("the earlier {} could not be removed ({e})", m.display()));
                }
            }
        }
        None
    } else {
        let text = format!(
            "INCOMPLETE manufacturing package: do not upload these files.\n\nBoard: {}\nsha256 of the saved board file: {board_sha256}\n\nWarnings:\n{}\n",
            board.display(),
            warnings.iter().map(|w| format!("- {w}")).collect::<Vec<_>>().join("\n")
        );
        let mut written = None;
        for m in [&marker, &gerber_marker] {
            if !m.parent().is_some_and(|d| d.is_dir()) {
                continue;
            }
            match std::fs::write(m, &text) {
                Ok(()) => {
                    written.get_or_insert_with(|| m.to_string_lossy().to_string());
                }
                Err(e) => notes_package.push(format!("{} could not be written ({e})", m.display())),
            }
        }
        written
    };

    // The stamp: which board, which checks, which files (review G-M2, H-M2).
    let file_sha256: serde_json::Map<String, serde_json::Value> = all_files
        .iter()
        .map(|f| {
            let hash = std::fs::read(output_dir.join(f)).map(|b| bytes_sha256(&b)).unwrap_or_else(|e| format!("unreadable: {e}"));
            (f.clone(), json!(hash))
        })
        .collect();
    let check_file = output_dir.join("package-check.json");
    let stamp = json!({
        "complete": complete,
        "board": board,
        "board_sha256": board_sha256,
        "board_content_sha256": saved_content_sha256,
        "plotted_content_sha256": plotted_sha256,
        "live_matches_saved": live_matches_saved,
        // Review R3-L2: a package of unsaved live changes, taken by the
        // caller's choice, says so where it is read later.
        "unsaved_changes_accepted": unsaved_accepted,
        "board_sha256_is_of": board_sha256_is_of(live_matches_saved),
        "notes": &notes_package,
        "board_source": if snapshot.is_some() { "stable_live_ipc_snapshot" } else { "saved_file" },
        "require_checks": require_checks,
        "checked": checked,
        "checks": checks.json(),
        "warnings": &warnings,
        "files": &all_files,
        "file_sha256": file_sha256,
    });
    let check_file_written = match std::fs::write(&check_file, serde_json::to_string_pretty(&stamp)?) {
        Ok(()) => Some(check_file.to_string_lossy().to_string()),
        Err(error) => {
            notes_unchecked.push(format!("package-check.json could not be written ({error})"));
            None
        }
    };

    // Non-blocking: what the package changed on its own, for the caller to
    // see without making the package incomplete.
    let mut notes = bom_removal_notes(&cpl_not_placed, &bom_not_placed_removed);
    notes.extend(notes_unchecked.iter().cloned());
    notes.extend(notes_package.iter().cloned());
    let summary = format!(
        "{} for {}. {} verified non-empty files. {}{}",
        if complete && unsaved_accepted {
            "Complete package of the LIVE board with unsaved changes (accepted: allow_unsaved_changes; board_sha256 is the saved file, not what was plotted)"
        } else if complete && checked {
            "Complete package, checked"
        } else if complete {
            "Complete package, UNCHECKED (require_checks false)"
        } else {
            "INCOMPLETE package"
        },
        fab_house.to_uppercase(),
        all_files.len(),
        if warnings.is_empty() {
            "No warnings.".to_string()
        } else {
            format!("{} warnings.", warnings.len())
        },
        if bom_not_placed_removed.is_empty() {
            String::new()
        } else {
            format!(
                " Removed from the BOM as not placements (see notes): {}.",
                bom_not_placed_removed.join(", ")
            )
        }
    );

    info!(
        complete = complete,
        files = all_files.len(),
        warnings = warnings.len(),
        "[BETA] Manufacturing package finished"
    );

    let next_steps = if complete {
        let upload = format!(
                "Upload only the verified paths listed in `files` from {} to {}'s order page. Gerbers go in the PCB order; BOM and CPL/positions go in the assembly order.",
                output_dir.display(),
                fab_house.to_uppercase()
            );
        if is_jlcpcb && include_assembly {
            format!(
                "{upload} Then inspect every component in JLCPCB Component Placements. Correction rules reduce known orientation mismatches; they do not replace the mandatory visual placement preview."
            )
        } else {
            upload
        }
    } else {
        "Do not upload this package. Resolve every warning and export again.".to_string()
    };
    let body = serde_json::to_string(&json!({
        "complete": complete,
        "fab_house": fab_house,
        "output_dir": output_dir.to_str().unwrap_or(""),
        "files": all_files,
        "files_generated": files_generated,
        "gerber_layers": gerber_layers,
        "position_units": if include_assembly { Some(position_units) } else { None },
        "position_side": if include_assembly { Some(position_side) } else { None },
        "placement_orientation": cpl_orientation_evidence,
        "not_placed": not_placed_report(&cpl_not_placed, &bom_not_placed_removed),
        "notes": notes,
        "board_source": if snapshot.is_some() { "stable_live_ipc_snapshot" } else { "saved_file" },
        "project_settings_source": "saved_kicad_pro_if_present",
        "warnings": warnings,
        "board_sha256": board_sha256,
        "board_content_sha256": saved_content_sha256,
        "plotted_content_sha256": plotted_sha256,
        "live_matches_saved": live_matches_saved,
        "unsaved_changes_accepted": unsaved_accepted,
        "checked": checked,
        "require_checks": require_checks,
        "checks": checks.json(),
        "check_file": check_file_written,
        "incomplete_marker": marker_written,
        "summary": summary,
        "next_steps": next_steps
    }))
    .unwrap();
    Ok(if complete {
        CallToolResult::text(body)
    } else {
        CallToolResult::error(body)
    })
}

/// Review G-M2: KiCad's DRC of the exact board text the package is
/// plotted from, with the project's rules, once with zones refilled (what
/// a fab would want) and once as saved (the fills the Gerbers carry).
#[derive(Debug, Default)]
pub(crate) struct PackageChecks {
    /// Why the checks could not run, when they could not.
    pub error: Option<String>,
    /// Refilled: error-severity violations, unconnected items (None when
    /// kicad-cli did not report the category), warnings.
    pub refilled: Option<(usize, Option<usize>, usize)>,
    /// As saved: error-severity violations and unconnected items.
    pub as_saved: Option<(usize, Option<usize>)>,
    /// Review 2b2 L-3: the two DRC runs found different things (any
    /// violation or unconnected item, by rule and the items it names), not
    /// only different counts.
    pub findings_differ: bool,
    /// Review H-M3: refilled, the violations counted as errors although
    /// KiCad gave them a lower severity (a fab floor, or a copper fault the
    /// write gate always blocks), by (KiCad rule key, custom rule name).
    pub promoted: Vec<RuleCount>,
    /// Refilled, the warnings not counted, by rule: which to accept stays
    /// with the caller.
    pub warnings_by_rule: Vec<RuleCount>,
}

/// Violations of one KiCad rule key and one custom rule (when KiCad names
/// one in the description).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RuleCount {
    pub rule: String,
    pub custom_rule: Option<String>,
    pub count: usize,
}

impl RuleCount {
    fn json(&self) -> serde_json::Value {
        json!({"rule": self.rule, "custom_rule": self.custom_rule, "count": self.count})
    }
}

/// The custom rule KiCad names in a violation's description
/// (`… (rule 'fab: jlcpcb via hole to via hole' min 0.2000 mm; …)`).
fn custom_rule_of(v: &cli::DrcViolation) -> Option<String> {
    let at = v.description.find("rule '")? + "rule '".len();
    let end = v.description[at..].find('\'')?;
    Some(v.description[at..at + end].to_string())
}

/// Review H-M3: what the package gate counts as an error. KiCad's error
/// severity; a copper fault the write gate always blocks
/// (`pcb_routing::ALWAYS_BLOCKING`); a violation of a fab floor rule.
fn gate_error(v: &cli::DrcViolation) -> bool {
    crate::tools::pcb_routing::blocks(v) || custom_rule_of(v).is_some_and(|r| crate::tools::design_intent::is_fab_floor_rule(&r))
}

fn by_rule<'a>(violations: impl Iterator<Item = &'a cli::DrcViolation>) -> Vec<RuleCount> {
    let mut counts: std::collections::BTreeMap<(String, Option<String>), usize> = Default::default();
    for v in violations {
        *counts.entry((v.rule.clone(), custom_rule_of(v))).or_insert(0) += 1;
    }
    counts.into_iter().map(|((rule, custom_rule), count)| RuleCount { rule, custom_rule, count }).collect()
}

/// What a DRC report found, comparable between two runs on the same text:
/// each violation and unconnected item as (category, severity, rule, the
/// items it names by uuid, or by description and position when KiCad
/// names no uuid), sorted.
fn findings(report: &cli::DrcReport) -> Vec<String> {
    let key = |category: &str, v: &cli::DrcViolation| {
        let items: Vec<String> = v
            .items
            .iter()
            .map(|i| i.uuid.clone().unwrap_or_else(|| format!("{}@{:?}", i.description, i.pos.as_ref().map(|p| (p.x, p.y)))))
            .collect();
        format!("{category}|{}|{}|{}|{}", v.severity, v.rule, v.description, items.join(","))
    };
    let mut out: Vec<String> = report.violations.iter().map(|v| key("violation", v)).chain(report.unconnected_items.iter().flatten().map(|v| key("unconnected", v))).collect();
    out.sort();
    out
}

impl PackageChecks {
    /// `stale` when the saved fills give a different DRC result than
    /// KiCad's refill (other counts, or other violations or unconnected
    /// items at equal counts); `no_difference_found` otherwise (DRC cannot
    /// prove the fills are current, only find where they matter).
    pub(crate) fn fills(&self) -> Option<&'static str> {
        let ((e, u, _), (se, su)) = (self.refilled?, self.as_saved?);
        Some(if (e, u) == (se, su) && !self.findings_differ { "no_difference_found" } else { "stale" })
    }

    /// What keeps the package from being checked, one line each.
    pub(crate) fn failures(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(error) = &self.error {
            out.push(format!("unchecked: KiCad's DRC could not run on the exported board ({error})"));
            return out;
        }
        if let Some((errors, unconnected, _)) = self.refilled {
            if errors > 0 {
                let promoted = if self.promoted.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", of them counted as errors although KiCad reports a lower severity: {}",
                        self.promoted.iter().map(|r| format!("{} {}{}", r.count, r.rule, r.custom_rule.as_ref().map(|c| format!(" ('{c}')")).unwrap_or_default())).collect::<Vec<_>>().join(", ")
                    )
                };
                out.push(format!("checks: KiCad's DRC (zones refilled, project rules) finds {errors} error(s){promoted}; run_drc for the list"));
            }
            match unconnected {
                Some(0) => {}
                Some(n) => out.push(format!("checks: {n} unconnected item(s) after refill")),
                None => out.push("unchecked: kicad-cli did not report unconnected items".to_string()),
            }
        }
        if self.fills() == Some("stale") {
            let (se, su) = self.as_saved.unwrap_or_default();
            out.push(format!(
                "checks: the board's zone fills are stale: as saved (the fills the Gerbers carry) DRC gives {se} error(s) and {} unconnected, refilled {} error(s) and {} unconnected{}. Refill the zones (refill_zones, then save) and export again",
                su.map_or("unknown".to_string(), |n| n.to_string()),
                self.refilled.map_or(0, |r| r.0),
                self.refilled.and_then(|r| r.1).map_or("unknown".to_string(), |n| n.to_string()),
                if self.findings_differ && self.refilled.map(|r| (r.0, r.1)) == self.as_saved { ", the same counts but other violations or unconnected items" } else { "" },
            ));
        }
        out
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        json!({
            "ran": self.error.is_none(),
            "error": self.error,
            "drc_refilled": self.refilled.map(|(e, u, w)| json!({
                "errors": e,
                "unconnected": u,
                "warnings": w,
                "counted_as_errors_by_rule": self.promoted.iter().map(RuleCount::json).collect::<Vec<_>>(),
                "warnings_by_rule": self.warnings_by_rule.iter().map(RuleCount::json).collect::<Vec<_>>(),
            })),
            "errors_counted": "KiCad's errors, violations of a fab floor rule (fab: …, all but silkscreen) and the copper faults the write gate always blocks (shorting_items, tracks_crossing, clearance, hole_clearance), whatever their severity; other warnings are listed by rule, not counted",
            "drc_as_saved": self.as_saved.map(|(e, u)| json!({"errors": e, "unconnected": u})),
            "fills": self.fills(),
            "rules": "the project's .kicad_pro and .kicad_dru beside the board",
        })
    }

    pub(crate) fn from_reports(refilled: &cli::DrcReport, as_saved: &cli::DrcReport) -> Self {
        let errors = |r: &cli::DrcReport| r.violations.iter().filter(|v| gate_error(v)).count();
        let warnings = refilled.violations.iter().filter(|v| v.severity == "warning" && !gate_error(v)).count();
        let unconnected = |r: &cli::DrcReport| r.unconnected_items.as_ref().map(Vec::len);
        PackageChecks {
            error: None,
            refilled: Some((errors(refilled), unconnected(refilled), warnings)),
            as_saved: Some((errors(as_saved), unconnected(as_saved))),
            findings_differ: findings(refilled) != findings(as_saved),
            promoted: by_rule(refilled.violations.iter().filter(|v| v.severity != "error" && gate_error(v))),
            warnings_by_rule: by_rule(refilled.violations.iter().filter(|v| v.severity == "warning" && !gate_error(v))),
        }
    }
}

async fn package_checks(cli_path: &str, board: &Path, text: &str) -> PackageChecks {
    let refilled = crate::tools::pcb_routing::drc_with_project_rules(cli_path, board, text, true).await;
    let as_saved = crate::tools::pcb_routing::drc_with_project_rules(cli_path, board, text, false).await;
    match (refilled, as_saved) {
        (Ok((r, _)), Ok((s, _))) => PackageChecks::from_reports(&r, &s),
        (Err(e), _) | (_, Err(e)) => PackageChecks { error: Some(format!("{e:#}")), ..Default::default() },
    }
}

fn midpoint_failure(error: konnect_ipc::IpcFailure) -> CallToolResult {
    use crate::mcp::error::ToolErrorKind;
    use konnect_ipc::IpcFailure;
    let message = format!("JLCPCB assembly requires native midpoint geometry from the exact board open in KiCad with IPC enabled; no package was exported. {error}");
    match error {
        IpcFailure::Target { error, .. } => super::ipc_target_error_result(&error),
        IpcFailure::Unreachable(reason) => CallToolResult::error_kind(
            ToolErrorKind::EditorUnavailable {
                editor: "pcbnew".into(),
                reason,
            },
            message,
        ),
        // This path only reads; an unanswered read does not imply a mutation.
        other => CallToolResult::error_kind(
            ToolErrorKind::HandlerError {
                reason: format!("native_midpoint_unavailable: {other}"),
            },
            message,
        ),
    }
}

pub(super) async fn export_jlcpcb_cpl(
    cli_path: &str,
    board: &Path,
    output: &Path,
    side: &str,
    project_policy_path: Option<&Path>,
    midpoints: &std::collections::BTreeMap<String, jlcpcb_midpoints::Midpoint>,
) -> anyhow::Result<JlcpcbCplExport> {
    let staging = tempfile::tempdir_in(
        output
            .parent()
            .context("JLCPCB CPL output has no parent directory")?,
    )?;
    let native = staging.path().join("kicad-positions.csv");
    cli::export_position_file_excluding_dnp(cli_path, board, &native, "csv", "mm", side).await?;
    let source = tokio::fs::read_to_string(&native).await?;
    // JLCPCB places only what its BOM lists: a footprint excluded from the
    // BOM (fiducials, logos, test pads) is not a placement either.
    let board_text = tokio::fs::read_to_string(board).await?;
    let not_placed = not_placed_footprints(&board_text);
    let source = drop_cpl_rows(&source, &not_in_bom(&not_placed));
    let policies = JlcpcbCorrectionPolicies::load(project_policy_path).await?;
    let (source, geometry) = jlcpcb_midpoints::convert_positions(&source, midpoints)?;
    let mut export = jlcpcb_cpl_from_kicad_csv(&source, &policies)?;
    export.orientation_evidence.geometry = geometry;
    export.not_placed = not_placed;
    cli::publish_verified_bytes(output, &export.bytes, "JLCPCB CPL").await?;
    Ok(export)
}

/// Footprint attributes that keep a footprint out of the JLCPCB CPL.
/// `exclude_from_pos_files` and `dnp` are dropped by KiCad's exporter itself
/// (Konnect passes `--exclude-dnp`); `exclude_from_bom` is dropped by
/// [`drop_cpl_rows`], because JLCPCB places only BOM lines.
const NOT_PLACED_ATTRIBUTES: [&str; 3] = ["exclude_from_pos_files", "exclude_from_bom", "dnp"];

/// Every footprint that is not a placement, by reference.
///
/// `board_only` alone does not make one: KiCad's position file keeps such a
/// footprint (`GenPositionData` never tests it), and a real part placed in
/// the PCB editor without a symbol must still surface as "missing from BOM".
/// It counts only alongside another exclusion attribute (it is then listed
/// as a reason too) or on a footprint with no pads at all (a logo or a
/// graphic), reported as `board_only` + `no_pads` and dropped from the CPL.
fn not_placed_footprints(board: &str) -> Vec<NotPlaced> {
    let Ok(tree) = konnect_sexp::parse_sexp(board) else { return Vec::new() };
    let mut out = konnect_sexp::board::footprints(&tree)
        .into_iter()
        .filter_map(|fp| {
            let attr = fp.find("attr").and_then(|a| a.children()).unwrap_or_default();
            let mut reasons = NOT_PLACED_ATTRIBUTES
                .into_iter()
                .filter(|wanted| attr.iter().any(|n| n.as_str() == Some(wanted)))
                .collect::<Vec<_>>();
            if attr.iter().any(|n| n.as_str() == Some("board_only")) {
                if !reasons.is_empty() {
                    reasons.push("board_only");
                } else if fp.find("pad").is_none() {
                    reasons.extend(["board_only", "no_pads"]);
                }
            }
            if reasons.is_empty() {
                return None;
            }
            let reference = fp
                .find_all("property")
                .into_iter()
                .find(|p| p.get(1).and_then(konnect_sexp::SexpNode::as_str) == Some("Reference"))
                .and_then(|p| p.get(2))
                .and_then(konnect_sexp::SexpNode::as_str)?
                .to_string();
            Some(NotPlaced { reference, reasons })
        })
        .collect::<Vec<_>>();
    out.sort_by(|a, b| a.reference.cmp(&b.reference));
    out
}

/// References the CPL must drop itself: KiCad's exporter keeps footprints
/// marked `exclude_from_bom`, and pad-less `board_only` ones.
fn not_in_bom(not_placed: &[NotPlaced]) -> BTreeSet<String> {
    not_placed
        .iter()
        .filter(|fp| fp.reasons.iter().any(|r| matches!(*r, "exclude_from_bom" | "no_pads")))
        .map(|fp| fp.reference.clone())
        .collect()
}

/// Take the designators of footprints that are not placements out of a
/// JLCPCB BOM, so the package is complete without them and JLCPCB is not
/// asked to source a part it cannot place (a pads-only Tag-Connect, a
/// mounting hole). A row that carries an LCSC number is left alone: a sourced
/// part that is not placed is a real inconsistency, and the BOM/CPL check
/// still reports it. Returns the rewritten BOM (None when unchanged) and the
/// designators removed.
fn drop_unplaced_bom_designators(
    source: &str,
    not_placed: &[NotPlaced],
) -> anyhow::Result<(Option<String>, Vec<String>)> {
    let refs = not_placed.iter().map(|fp| fp.reference.as_str()).collect::<BTreeSet<_>>();
    if refs.is_empty() {
        return Ok((None, Vec::new()));
    }
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(source.as_bytes());
    let headers = reader.headers()?.clone();
    let reference = headers
        .iter()
        .position(|h| matches!(h, "Designator" | "Reference" | "Refs"))
        .context("JLCPCB BOM has no Designator/Reference/Refs column")?;
    let lcsc = headers.iter().position(|h| {
        let h = h.to_ascii_lowercase();
        h.starts_with("lcsc") || h.starts_with("jlcpcb part")
    });
    let quantity = headers.iter().position(|h| {
        let h = h.to_ascii_lowercase();
        h == "qty" || h == "quantity"
    });
    let mut writer = csv::WriterBuilder::new()
        .quote_style(csv::QuoteStyle::Always)
        .from_writer(Vec::new());
    writer.write_record(&headers)?;
    let mut removed = Vec::new();
    for row in reader.records() {
        let row = row?;
        let sourced = lcsc
            .and_then(|i| row.get(i))
            .map(str::trim)
            .is_some_and(|n| !n.is_empty() && n != "~");
        let designators = row
            .get(reference)
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .collect::<Vec<_>>();
        let (gone, kept): (Vec<&str>, Vec<&str>) =
            designators.iter().partition(|r| refs.contains(*r) && !sourced);
        if gone.is_empty() {
            writer.write_record(&row)?;
            continue;
        }
        removed.extend(gone.iter().map(|r| r.to_string()));
        if kept.is_empty() {
            continue;
        }
        let mut fields = row.iter().map(str::to_string).collect::<Vec<_>>();
        fields[reference] = kept.join(",");
        if let Some(q) = quantity {
            if fields[q].trim().parse::<usize>().ok() == Some(designators.len()) {
                fields[q] = kept.len().to_string();
            }
        }
        writer.write_record(&fields)?;
    }
    if removed.is_empty() {
        return Ok((None, removed));
    }
    let bytes = writer.into_inner().map_err(|e| anyhow::anyhow!("write JLCPCB BOM: {e}"))?;
    Ok((Some(String::from_utf8(bytes)?), removed))
}

/// KiCad's position CSV without the rows of `refs` (first column).
fn drop_cpl_rows(csv: &str, refs: &BTreeSet<String>) -> String {
    if refs.is_empty() {
        return csv.to_string();
    }
    csv.lines()
        .enumerate()
        .filter(|(i, line)| {
            *i == 0 || {
                let first = line.split(',').next().unwrap_or("").trim().trim_matches('"');
                !refs.contains(first)
            }
        })
        .map(|(_, line)| format!("{line}\n"))
        .collect()
}

const BUILT_IN_JLCPCB_CORRECTIONS: &str = include_str!("jlcpcb_cpl_corrections_v1.json");

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JlcpcbCorrectionPolicy {
    schema_version: u64,
    policy_id: String,
    provenance: String,
    #[serde(default)]
    footprint_rules: Vec<JlcpcbCorrectionRule>,
    #[serde(default)]
    component_overrides: Vec<JlcpcbComponentOverride>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JlcpcbCorrectionRule {
    id: String,
    footprint_prefix: String,
    #[serde(default)]
    rotation_degrees: f64,
    #[serde(default)]
    offset_x_mm: f64,
    #[serde(default)]
    offset_y_mm: f64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JlcpcbComponentOverride {
    id: String,
    designator: String,
    #[serde(default)]
    rotation_degrees: f64,
    #[serde(default)]
    offset_x_mm: f64,
    #[serde(default)]
    offset_y_mm: f64,
}

#[derive(Debug)]
struct JlcpcbCorrectionPolicies {
    built_in: JlcpcbCorrectionPolicy,
    project: Option<JlcpcbCorrectionPolicy>,
}

impl JlcpcbCorrectionPolicies {
    async fn load(project_path: Option<&Path>) -> anyhow::Result<Self> {
        let built_in = parse_jlcpcb_correction_policy(BUILT_IN_JLCPCB_CORRECTIONS, "built-in")?;
        let project = if let Some(path) = project_path {
            let source = tokio::fs::read_to_string(path)
                .await
                .with_context(|| format!("read JLCPCB correction policy {}", path.display()))?;
            Some(parse_jlcpcb_correction_policy(
                &source,
                &path.display().to_string(),
            )?)
        } else {
            None
        };
        Ok(Self { built_in, project })
    }

    fn matching_rule<'a>(&'a self, designator: &str, footprint: &str) -> Option<MatchedRule<'a>> {
        if let Some(project) = &self.project {
            if let Some(rule) = project
                .component_overrides
                .iter()
                .find(|rule| rule.designator == designator)
            {
                return Some(MatchedRule::Component {
                    policy: project,
                    rule,
                });
            }
            if let Some(rule) = project
                .footprint_rules
                .iter()
                .find(|rule| footprint.starts_with(&rule.footprint_prefix))
            {
                return Some(MatchedRule::Footprint {
                    policy: project,
                    rule,
                });
            }
        }
        self.built_in
            .footprint_rules
            .iter()
            .find(|rule| footprint.starts_with(&rule.footprint_prefix))
            .map(|rule| MatchedRule::Footprint {
                policy: &self.built_in,
                rule,
            })
    }
}

enum MatchedRule<'a> {
    Component {
        policy: &'a JlcpcbCorrectionPolicy,
        rule: &'a JlcpcbComponentOverride,
    },
    Footprint {
        policy: &'a JlcpcbCorrectionPolicy,
        rule: &'a JlcpcbCorrectionRule,
    },
}

impl MatchedRule<'_> {
    fn values(&self) -> (&str, &str, &str, f64, f64, f64) {
        match self {
            Self::Component { policy, rule } => (
                &policy.policy_id,
                &rule.id,
                "component_override",
                rule.rotation_degrees,
                rule.offset_x_mm,
                rule.offset_y_mm,
            ),
            Self::Footprint { policy, rule } => (
                &policy.policy_id,
                &rule.id,
                "footprint_rule",
                rule.rotation_degrees,
                rule.offset_x_mm,
                rule.offset_y_mm,
            ),
        }
    }
}

fn parse_jlcpcb_correction_policy(
    source: &str,
    description: &str,
) -> anyhow::Result<JlcpcbCorrectionPolicy> {
    let policy: JlcpcbCorrectionPolicy = serde_json::from_str(source)
        .with_context(|| format!("parse JLCPCB correction policy {description}"))?;
    if policy.schema_version != 1 {
        bail!(
            "JLCPCB correction policy {description} uses unsupported schema_version {}",
            policy.schema_version
        );
    }
    if policy.policy_id.trim().is_empty() || policy.provenance.trim().is_empty() {
        bail!("JLCPCB correction policy {description} requires policy_id and provenance");
    }
    let mut ids = BTreeSet::new();
    for rule in &policy.footprint_rules {
        if rule.id.trim().is_empty() || rule.footprint_prefix.trim().is_empty() {
            bail!(
                "JLCPCB correction policy {description} has an empty rule id or footprint_prefix"
            );
        }
        if !ids.insert(rule.id.as_str()) {
            bail!(
                "JLCPCB correction policy {description} has duplicate rule id '{}'",
                rule.id
            );
        }
        validate_finite_correction(
            description,
            &rule.id,
            rule.rotation_degrees,
            rule.offset_x_mm,
            rule.offset_y_mm,
        )?;
    }
    let mut designators = BTreeSet::new();
    for rule in &policy.component_overrides {
        if rule.id.trim().is_empty() || rule.designator.trim().is_empty() {
            bail!("JLCPCB correction policy {description} has an empty override id or designator");
        }
        if !ids.insert(rule.id.as_str()) {
            bail!(
                "JLCPCB correction policy {description} has duplicate rule id '{}'",
                rule.id
            );
        }
        if !designators.insert(rule.designator.as_str()) {
            bail!(
                "JLCPCB correction policy {description} has duplicate override for '{}'",
                rule.designator
            );
        }
        validate_finite_correction(
            description,
            &rule.id,
            rule.rotation_degrees,
            rule.offset_x_mm,
            rule.offset_y_mm,
        )?;
    }
    Ok(policy)
}

fn validate_finite_correction(
    description: &str,
    id: &str,
    rotation: f64,
    offset_x: f64,
    offset_y: f64,
) -> anyhow::Result<()> {
    if [rotation, offset_x, offset_y]
        .iter()
        .any(|value| !value.is_finite())
    {
        bail!("JLCPCB correction rule '{id}' in {description} contains a non-finite value");
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
struct JlcpcbOrientationEvidence {
    status: &'static str,
    physical_validation: bool,
    geometry: Vec<jlcpcb_midpoints::Midpoint>,
    policies: Vec<JlcpcbPolicyEvidence>,
    applied_corrections: Vec<JlcpcbAppliedCorrection>,
    unmatched_footprints: Vec<JlcpcbUnmatchedFootprint>,
    note: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct JlcpcbPolicyEvidence {
    policy_id: String,
    schema_version: u64,
    provenance: String,
    precedence: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct JlcpcbAppliedCorrection {
    designator: String,
    footprint: String,
    side: String,
    policy_id: String,
    rule_id: String,
    match_kind: String,
    rotation_before_degrees: f64,
    rotation_after_degrees: f64,
    x_before_mm: f64,
    x_after_mm: f64,
    y_before_mm: f64,
    y_after_mm: f64,
}

#[derive(Clone, Debug, Serialize)]
struct JlcpcbUnmatchedFootprint {
    designator: String,
    footprint: String,
    side: String,
}

#[derive(Debug)]
pub(super) struct JlcpcbCplExport {
    pub(super) bytes: Vec<u8>,
    designators: BTreeSet<String>,
    orientation_evidence: JlcpcbOrientationEvidence,
    /// Footprints the CPL leaves out on purpose, with the attribute that
    /// says so.
    not_placed: Vec<NotPlaced>,
}

/// A footprint that is not a placement: its attributes keep it out of the
/// position file (KiCad's `PLACE_FILE_EXPORTER::GenPositionData`, doc DB
/// `kicad-10-0-8-place-file-exporter`) or out of the JLCPCB CPL (no BOM line
/// to place it from).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct NotPlaced {
    pub(super) reference: String,
    pub(super) reasons: Vec<&'static str>,
}

/// Translate KiCad 10's native position CSV into JLCPCB's documented CPL
/// contract: Designator, Mid X, Mid Y, Layer, Rotation. Parsing and writing as
/// CSV preserves quoted commas and non-ASCII values even though Val/Package do
/// not belong in the vendor file.
fn jlcpcb_cpl_from_kicad_csv(
    source: &str,
    policies: &JlcpcbCorrectionPolicies,
) -> anyhow::Result<JlcpcbCplExport> {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(source.as_bytes());
    let headers = reader.headers()?.clone();
    let column = |name: &str| {
        headers
            .iter()
            .position(|header| header == name)
            .with_context(|| format!("KiCad position CSV is missing '{name}'"))
    };
    let reference = column("Ref")?;
    let pos_x = column("PosX")?;
    let pos_y = column("PosY")?;
    let rotation = column("Rot")?;
    let side = column("Side")?;
    let package = column("Package")?;

    let mut writer = csv::WriterBuilder::new().from_writer(Vec::new());
    writer.write_record(["Designator", "Mid X", "Mid Y", "Layer", "Rotation"])?;
    let mut designators = BTreeSet::new();
    let mut applied_corrections = Vec::new();
    let mut unmatched_footprints = Vec::new();
    for row in reader.records() {
        let row = row?;
        let field = |index: usize, name: &str| {
            row.get(index)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .with_context(|| format!("KiCad position row is missing '{name}'"))
        };
        let designator = field(reference, "Ref")?;
        let footprint = field(package, "Package")?
            .rsplit(':')
            .next()
            .context("footprint basename is missing")?;
        let x_source = field(pos_x, "PosX")?;
        let y_source = field(pos_y, "PosY")?;
        let angle_source = field(rotation, "Rot")?;
        let mut x = x_source
            .parse::<f64>()
            .with_context(|| format!("invalid PosX for {designator}: {x_source}"))?;
        let mut y = y_source
            .parse::<f64>()
            .with_context(|| format!("invalid PosY for {designator}: {y_source}"))?;
        let angle = angle_source
            .parse::<f64>()
            .with_context(|| format!("invalid Rot for {designator}: {angle_source}"))?;
        let layer = match field(side, "Side")?.to_ascii_lowercase().as_str() {
            "top" | "front" => "top",
            "bottom" | "back" => "bottom",
            other => bail!("invalid Side for {designator}: {other}"),
        };
        if !designators.insert(designator.to_string()) {
            bail!("duplicate CPL designator '{designator}'");
        }
        let before_x = x;
        let before_y = y;
        let matched = policies.matching_rule(designator, footprint);
        let corrected_angle = if let Some(rule) = matched {
            let (policy_id, rule_id, match_kind, rotation_delta, offset_x, offset_y) =
                rule.values();
            x += offset_x;
            y += offset_y;
            let corrected = if layer == "bottom" {
                (180.0 - (angle - rotation_delta)).rem_euclid(360.0)
            } else {
                (angle + rotation_delta).rem_euclid(360.0)
            };
            applied_corrections.push(JlcpcbAppliedCorrection {
                designator: designator.to_string(),
                footprint: footprint.to_string(),
                side: layer.to_string(),
                policy_id: policy_id.to_string(),
                rule_id: rule_id.to_string(),
                match_kind: match_kind.to_string(),
                rotation_before_degrees: angle,
                rotation_after_degrees: corrected,
                x_before_mm: before_x,
                x_after_mm: x,
                y_before_mm: before_y,
                y_after_mm: y,
            });
            corrected
        } else {
            unmatched_footprints.push(JlcpcbUnmatchedFootprint {
                designator: designator.to_string(),
                footprint: footprint.to_string(),
                side: layer.to_string(),
            });
            if layer == "bottom" {
                (180.0 - angle).rem_euclid(360.0)
            } else {
                angle.rem_euclid(360.0)
            }
        };
        writer.write_record([
            designator.to_string(),
            format!("{x:.6}"),
            format!("{y:.6}"),
            layer.to_string(),
            format!("{corrected_angle:.6}"),
        ])?;
    }
    if designators.is_empty() {
        bail!("KiCad position CSV contains no components");
    }
    writer.flush()?;
    let mut policy_evidence = Vec::new();
    if let Some(project) = &policies.project {
        policy_evidence.push(JlcpcbPolicyEvidence {
            policy_id: project.policy_id.clone(),
            schema_version: project.schema_version,
            provenance: project.provenance.clone(),
            precedence: "project component override, then project footprint first-match",
        });
    }
    policy_evidence.push(JlcpcbPolicyEvidence {
        policy_id: policies.built_in.policy_id.clone(),
        schema_version: policies.built_in.schema_version,
        provenance: policies.built_in.provenance.clone(),
        precedence: "built-in footprint first-match after project policy",
    });
    Ok(JlcpcbCplExport {
        bytes: writer.into_inner()?,
        designators,
        not_placed: Vec::new(),
        orientation_evidence: JlcpcbOrientationEvidence {
            status: "PREVIEW_REQUIRED",
            physical_validation: false,
            geometry: Vec::new(),
            policies: policy_evidence,
            applied_corrections,
            unmatched_footprints,
            note: "Structural export does not prove physical placement orientation. Inspect every component in JLCPCB Component Placements before ordering.",
        },
    })
}

fn jlcpcb_bom_designators(source: &str) -> anyhow::Result<BTreeSet<String>> {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(source.as_bytes());
    let headers = reader.headers()?.clone();
    let reference = headers
        .iter()
        .position(|header| matches!(header, "Designator" | "Reference" | "Refs"))
        .context("JLCPCB BOM has no Designator/Reference/Refs column")?;
    let mut designators = BTreeSet::new();
    for row in reader.records() {
        let row = row?;
        let group = row
            .get(reference)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .context("JLCPCB BOM contains an empty designator group")?;
        for designator in group.split(',').map(str::trim) {
            if designator.contains('-') {
                bail!(
                    "JLCPCB BOM contains compressed designator range '{designator}'; pass an empty KiCad reference-range delimiter"
                );
            }
            if designator.is_empty() || !designators.insert(designator.to_string()) {
                bail!("JLCPCB BOM contains an empty or duplicate designator '{designator}'");
            }
        }
    }
    if designators.is_empty() {
        bail!("JLCPCB BOM contains no designators");
    }
    Ok(designators)
}

/// The file an incomplete package leaves in its folder (review H-M2).
pub(crate) const INCOMPLETE_MARKER: &str = "INCOMPLETE-DO-NOT-UPLOAD.txt";

/// SHA-256 of a file's bytes, as `sha256sum` prints it.
/// Review H-L1: a live package whose board differs from the saved file
/// (`live_matches_saved: Some(false)`) is a warning (incomplete), or a note
/// when the caller accepted it (`allow_unsaved_changes`). `None` when the
/// live board matches or no live board was read.
fn unsaved_changes(live_matches_saved: Option<bool>, allow_unsaved_changes: bool) -> Option<std::result::Result<String, String>> {
    if live_matches_saved != Some(false) {
        return None;
    }
    let line = "the live board in KiCad differs in content from the saved file (unsaved changes): the package is of the live board and does not match the file on disk or in git. Save the board in KiCad and export again, or pass allow_unsaved_changes: true to accept a package of the live board".to_string();
    Some(if allow_unsaved_changes { Ok(format!("{line} (accepted: allow_unsaved_changes)")) } else { Err(line) })
}

/// Review H-L1: a package plotted from a live snapshot names the saved file
/// in its stamp; a saved file that changed meanwhile is a warning. (Without
/// a snapshot the saved file is the plotted board, checked on its own.)
fn saved_file_changed_warning(live_snapshot: bool, board_sha256: &str, saved_after: &std::io::Result<String>) -> Option<String> {
    if live_snapshot && saved_after.as_ref().ok().map(String::as_str) != Some(board_sha256) {
        Some(format!(
            "the saved board file changed while the package was made (sha256 {board_sha256}, now {}): the stamp may not name the file in git. Export again with the board left alone",
            saved_after.as_ref().map_or_else(|e| format!("unreadable: {e}"), String::clone)
        ))
    } else {
        None
    }
}

/// Review R3-L2: the caller took a package of the live board with unsaved
/// changes (recorded in the stamp and the reply).
fn unsaved_changes_accepted(live_matches_saved: Option<bool>, allow_unsaved_changes: bool) -> bool {
    live_matches_saved == Some(false) && allow_unsaved_changes
}

/// Review R3-L2: what the stamp's `board_sha256` is the hash of.
fn board_sha256_is_of(live_matches_saved: Option<bool>) -> &'static str {
    if live_matches_saved == Some(false) {
        "the saved file, NOT the plotted board (unsaved live changes): plotted_content_sha256 is the plotted board"
    } else {
        "the saved file, which is the plotted board"
    }
}

fn bytes_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn write_zip(zip_path: &Path, members: &[PathBuf]) -> anyhow::Result<()> {
    use std::io::Write;
    if members.is_empty() {
        bail!("no Gerber or drill files to zip");
    }
    let tmp = zip_path.with_extension("zip.tmp");
    let build = || -> anyhow::Result<()> {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&tmp)?);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for member in members {
            let name = member.file_name().and_then(|n| n.to_str()).context("non-UTF-8 file name")?;
            archive.start_file(name, options)?;
            archive.write_all(&std::fs::read(member)?)?;
        }
        archive.finish()?;
        std::fs::rename(&tmp, zip_path)?;
        Ok(())
    };
    // Review E-L8: a failed zip leaves no `.zip.tmp` behind.
    build().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Every JLCPCB BOM row must carry an LCSC number (`C` and digits), unless
/// all its designators are allowed to be unsourced. One warning per kind of
/// problem, listing the designators, so the package fails closed.
fn jlcpcb_bom_sourcing(source: &str, allowed: &BTreeSet<String>) -> anyhow::Result<Vec<String>> {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(source.as_bytes());
    let headers = reader.headers()?.clone();
    let reference = headers
        .iter()
        .position(|h| matches!(h, "Designator" | "Reference" | "Refs"))
        .context("JLCPCB BOM has no Designator/Reference/Refs column")?;
    let Some(lcsc) = headers.iter().position(|h| {
        let h = h.to_ascii_lowercase();
        h.starts_with("lcsc") || h.starts_with("jlcpcb part")
    }) else {
        return Ok(vec![
            "JLCPCB BOM has no LCSC column: omit bom_fields for JLCPCB's template, or include the LCSC field; run assign_lcsc_parts to fill it".to_string(),
        ]);
    };
    let (mut missing, mut malformed) = (Vec::new(), Vec::new());
    for row in reader.records() {
        let row = row?;
        let refs: Vec<String> = row
            .get(reference)
            .unwrap_or("")
            .split(',')
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect();
        if !refs.is_empty() && refs.iter().all(|r| allowed.contains(r)) {
            continue;
        }
        let number = row.get(lcsc).unwrap_or("").trim();
        if number.is_empty() || number == "~" {
            missing.extend(refs);
        } else if !(number.len() > 1
            && number.starts_with(['C', 'c'])
            && number[1..].chars().all(|c| c.is_ascii_digit()))
        {
            malformed.push(format!("{} ('{number}')", refs.join(",")));
        }
    }
    let mut problems = Vec::new();
    if !missing.is_empty() {
        problems.push(format!(
            "JLCPCB BOM rows without an LCSC number: {} — run assign_lcsc_parts, or list consigned parts in allow_unsourced",
            missing.join(", ")
        ));
    }
    if !malformed.is_empty() {
        problems.push(format!("JLCPCB BOM LCSC numbers that are not 'C' and digits: {}", malformed.join("; ")));
    }
    Ok(problems)
}

fn jlcpcb_designator_mismatch(
    cpl: &BTreeSet<String>,
    bom: &BTreeSet<String>,
    not_placed: &[NotPlaced],
) -> Option<String> {
    let missing_from_bom = cpl.difference(bom).cloned().collect::<Vec<_>>();
    let missing_from_cpl = bom.difference(cpl).cloned().collect::<Vec<_>>();
    if missing_from_bom.is_empty() && missing_from_cpl.is_empty() {
        return None;
    }
    let mut message = format!(
        "JLCPCB BOM/CPL designators do not match: missing from BOM [{}]; missing from CPL [{}]",
        missing_from_bom.join(", "),
        missing_from_cpl.join(", ")
    );
    // A sourced BOM row whose footprint is marked not-placed stays in the BOM
    // (see `drop_unplaced_bom_designators`); say which attribute hides it.
    let explained = missing_from_cpl
        .iter()
        .filter_map(|r| not_placed.iter().find(|fp| &fp.reference == r))
        .map(|fp| format!("{} ({})", fp.reference, fp.reasons.join(", ")))
        .collect::<Vec<_>>();
    if !explained.is_empty() {
        message.push_str(&format!(
            ". Sourced BOM rows whose footprint is not a placement: {} — clear the footprint attribute to have it placed, or remove the LCSC number",
            explained.join("; ")
        ));
    }
    Some(message)
}

/// Every check of the final JLCPCB BOM (after non-placements left it): the
/// LCSC column's format, consent for each part taken out (E-L2), and each
/// number checked against its part in the JLCPCB database (E-M4, E-L4).
/// Blocking (SQLite); also run by the scratch-board harness test.
fn jlcpcb_bom_checks(source: &str, schematic: &Path, db: &Path, not_placed: &[NotPlaced], removed: &[String], allowed: &BTreeSet<String>) -> Vec<String> {
    let mut warnings = match jlcpcb_bom_sourcing(source, allowed) {
        Ok(problems) => problems,
        Err(e) => vec![format!("JLCPCB BOM sourcing check failed: {e:#}")],
    };
    warnings.extend(bom_removal_warnings(not_placed, removed, allowed));
    let checked = if db.exists() {
        super::lcsc_assign::sourcing(schematic, db, 1).map_err(|e| format!("{e:#}"))
    } else {
        Err(format!("no JLCPCB database at {} (run download_jlcpcb_database)", db.display()))
    };
    match jlcpcb_bom_numbers(source) {
        Ok(numbers) => warnings.extend(jlcpcb_part_checks(&numbers, allowed, &checked)),
        Err(e) => warnings.push(format!("JLCPCB BOM part check failed: {e:#}")),
    }
    warnings
}

/// Designator → the LCSC number of its BOM row (rows with a number only).
fn jlcpcb_bom_numbers(source: &str) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let mut reader = csv::ReaderBuilder::new().trim(csv::Trim::All).from_reader(source.as_bytes());
    let headers = reader.headers()?.clone();
    let reference = headers
        .iter()
        .position(|h| matches!(h, "Designator" | "Reference" | "Refs"))
        .context("JLCPCB BOM has no Designator/Reference/Refs column")?;
    let mut out = std::collections::BTreeMap::new();
    let Some(lcsc) = headers.iter().position(|h| {
        let h = h.to_ascii_lowercase();
        h.starts_with("lcsc") || h.starts_with("jlcpcb part")
    }) else {
        return Ok(out);
    };
    for row in reader.records() {
        let row = row?;
        let number = row.get(lcsc).unwrap_or("").trim();
        if number.is_empty() || number == "~" {
            continue;
        }
        for r in row.get(reference).unwrap_or("").split(',').map(str::trim).filter(|r| !r.is_empty()) {
            out.insert(r.to_string(), number.to_string());
        }
    }
    Ok(out)
}

/// Review E-L2: a designator taken out of the JLCPCB BOM makes the package
/// incomplete unless the caller listed it in `allow_unsourced` (consent that
/// it is not assembled). Every such designator was in the schematic's BOM
/// export (in BOM, not DNP) while its footprint is not a placement, so board
/// and schematic disagree about it; the warning says so with the board's
/// attributes.
fn bom_removal_warnings(not_placed: &[NotPlaced], removed_from_bom: &[String], allowed: &BTreeSet<String>) -> Vec<String> {
    let unconsented: Vec<String> = removed_from_bom
        .iter()
        .filter(|r| !allowed.contains(*r))
        .map(|r| {
            let reasons = not_placed.iter().find(|fp| &fp.reference == r).map(|fp| fp.reasons.join(", ")).unwrap_or_default();
            format!("{r} (board: {reasons})")
        })
        .collect();
    if unconsented.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "Parts taken out of the JLCPCB BOM because their footprint is not a placement, while the schematic has them in the BOM and not DNP (board and schematic disagree): {} — list each in allow_unsourced to confirm it is not assembled, or fix the footprint attribute or the symbol (DNP / exclude from BOM)",
        unconsented.join("; ")
    )]
}

/// Review E-M4, E-L4: each BOM designator's LCSC number as assign_lcsc_parts
/// checks it. A number that fails its check, or whose package or identity
/// could not be compared and that no person confirmed, makes the package
/// incomplete; so do a missing database and sheets that were not scanned.
/// Designators in `allow_unsourced` are not checked.
fn jlcpcb_part_checks(numbers: &std::collections::BTreeMap<String, String>, allowed: &BTreeSet<String>, checked: &Result<super::lcsc_assign::Sourcing, String>) -> Vec<String> {
    let sourcing = match checked {
        Ok(s) => s,
        Err(reason) => {
            return vec![format!(
                "The BOM's LCSC numbers were not checked against their parts ({reason}): only their format was. Fix that and export again"
            )];
        }
    };
    let (mut unchecked, mut failed, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
    for (r, bom_number) in numbers.iter().filter(|(r, _)| !allowed.contains(*r)) {
        // The BOM's number must be the one checked (the schematic's field);
        // a row without a number is the format check's warning.
        let Some(d) = sourcing.by_reference.get(r).filter(|d| d["lcsc"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(bom_number))) else {
            unknown.push(format!("{r} {bom_number}"));
            continue;
        };
        let number = bom_number.as_str();
        let items = |key: &str| d[key].as_array().map(|a| a.iter().filter_map(serde_json::Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default();
        match d["status"].as_str() {
            Some("unchecked") => unchecked.push(format!("{r} {number} ({})", items("unchecked"))),
            Some("problem" | "rejected") => failed.push(format!("{r} {number} ({})", items("problems"))),
            _ => {}
        }
    }
    let mut out = Vec::new();
    if !failed.is_empty() {
        out.push(format!("JLCPCB BOM LCSC numbers that fail their check: {} — fix the number with assign_lcsc_parts, or have a person confirm it there (confirm) if the comparison is wrong", failed.join(" | ")));
    }
    if !unchecked.is_empty() {
        out.push(format!("JLCPCB BOM LCSC numbers not fully checked: {} — check each part by hand and record it with assign_lcsc_parts confirm [{{reference, lcsc, by, why}}]", unchecked.join(" | ")));
    }
    if !unknown.is_empty() {
        out.push(format!("JLCPCB BOM numbers the LCSC check did not find on that symbol in the schematic's scanned sheets (not checked): {}", unknown.join(", ")));
    }
    if !sourcing.sheets_not_scanned.is_empty() {
        out.push(format!("Sheets placed more than once were not checked for LCSC numbers: {}", sourcing.sheets_not_scanned.join(", ")));
    }
    out
}

/// One note per designator taken out of the JLCPCB BOM, naming the footprint
/// attributes that made it a non-placement.
fn bom_removal_notes(not_placed: &[NotPlaced], removed_from_bom: &[String]) -> Vec<String> {
    removed_from_bom
        .iter()
        .map(|reference| {
            let reasons = not_placed
                .iter()
                .find(|fp| &fp.reference == reference)
                .map(|fp| fp.reasons.join(", "))
                .unwrap_or_default();
            format!(
                "{reference} removed from the JLCPCB BOM: its footprint is not a placement ({reasons}) and the row has no LCSC number"
            )
        })
        .collect()
}

/// The response's `not_placed` list: each footprint the CPL leaves out on
/// purpose, why, and whether it was also taken out of the BOM.
fn not_placed_report(not_placed: &[NotPlaced], removed_from_bom: &[String]) -> serde_json::Value {
    json!(not_placed
        .iter()
        .map(|fp| json!({
            "reference": fp.reference,
            "reasons": fp.reasons,
            "removed_from_bom": removed_from_bom.contains(&fp.reference),
        }))
        .collect::<Vec<_>>())
}

fn invalid_manufacturing_argument(field: &str, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        crate::mcp::error::ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason: reason.clone(),
        },
        format!("Argument '{field}' is invalid: {reason}"),
    )
}

async fn handle_validate_for_manufacturing(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let fab_house = args["fab_house"].as_str().unwrap_or("jlcpcb");

    info!(
        board = %board.display(),
        fab_house = %fab_house,
        "[BETA] Running manufacturing validation"
    );

    let content = tokio::fs::read_to_string(&board).await?;
    let tree = konnect_sexp::parser::parse_sexp(&content)?;

    let mut issues = Vec::new();

    // Check board outline
    let has_outline = content.contains("Edge.Cuts");
    if !has_outline {
        issues.push(json!({
            "severity": "error",
            "issue": "No board outline found on Edge.Cuts layer",
            "fix": "Add a board outline using add_board_outline before ordering"
        }));
    }

    // Check that footprints exist
    let fp_count = tree.find_all("footprint").len();
    if fp_count == 0 {
        issues.push(json!({
            "severity": "error",
            "issue": "No footprints found on the board",
            "fix": "Open the PCB in KiCAD and run Tools > Update PCB from Schematic (kicad-cli has no 'pcb sync' command)"
        }));
    }

    // Check layer count — structurally, from the `(layers …)` table, through
    // the same function `get_board_info` uses (#461). Counting the substring
    // `signal)` missed every `power`/`mixed`/`jumper` copper layer.
    let copper_layers = konnect_sexp::layers::copper_layer_count(&tree);
    debug!(
        copper_layers = copper_layers,
        "[BETA] Detected copper layers"
    );

    // Fab-specific checks
    let (min_trace, _min_drill, _max_layers) = match fab_house {
        "jlcpcb" => (0.127, 0.3, 32),
        "oshpark" => (0.152, 0.254, 4),
        "pcbway" => (0.1, 0.2, 32),
        _ => (0.15, 0.3, 32),
    };

    // Check design rules
    if let Some(min_tw) = find_setup_value(&content, "min_trace_width") {
        if min_tw < min_trace {
            issues.push(json!({
                "severity": "error",
                "issue": format!("Trace width {:.3}mm is below {}'s minimum ({:.3}mm)", min_tw, fab_house, min_trace),
                "fix": format!("Increase minimum trace width to {:.3}mm in design rules", min_trace)
            }));
        }
    }

    // Check for unrouted nets (ratsnest)
    let (net_count, track_count) = count_nets_and_tracks(&tree);
    if net_count > 3 && track_count == 0 {
        issues.push(json!({
            "severity": "error",
            "issue": format!("{} nets defined but no traces routed", net_count),
            "fix": "Route traces using route_trace before manufacturing"
        }));
    }

    // That heuristic only fires on a board with *zero* tracks, so a board
    // routed except for one net sailed past it — and nothing here had ever
    // consulted DRC, which is the only thing that actually knows. This tool
    // returned READY on a board with 25 DRC errors and an unrouted item
    // (#247). A readiness verdict now requires the evidence.
    let drc = cli::run_drc(&ctx.config.kicad_cli, &board, false).await;
    let drc_summary = match &drc {
        Ok(report) => {
            for violation in report.all().filter(|v| v.severity == "error") {
                issues.push(json!({
                    "severity": "error",
                    "issue": format!("DRC [{}]: {}", violation.rule, violation.description),
                    "fix": "Fix in the PCB editor, or waive the rule deliberately; \
                            run_drc lists every violation with its location"
                }));
            }
            for missing in report.missing_categories() {
                // Two different fixes hide behind a null parity count: an
                // older kicad-cli, or no schematic beside the board (#516).
                let (issue, fix) = match (missing, &report.schematic_parity_diagnostic) {
                    ("schematic_parity", Some(reason)) => (
                        format!("DRC schematic parity was not checked: {reason}"),
                        "Readiness cannot be established without it; save the project's \
                         schematic beside the board (same file stem) so kicad-cli can \
                         compare them, then re-run",
                    ),
                    _ => (
                        format!("kicad-cli did not report DRC '{missing}'"),
                        "Readiness cannot be established without it; check the \
                         kicad-cli version",
                    ),
                };
                issues.push(json!({
                    "severity": "error",
                    "issue": issue,
                    "fix": fix
                }));
            }
            json!({
                "errors": report.error_count(),
                "design_rule_violations": report.violations.len(),
                "unconnected_items": report.unconnected_items.as_ref().map(Vec::len),
                "schematic_parity": report.schematic_parity.as_ref().map(Vec::len),
            })
        }
        Err(error) => {
            issues.push(json!({
                "severity": "error",
                "issue": format!("DRC could not run: {error:#}"),
                "fix": "Without DRC this tool cannot tell a clean board from a \
                        broken one; fix the kicad-cli path and re-run"
            }));
            serde_json::Value::Null
        }
    };

    let verdict = if issues.iter().any(|i| i["severity"] == "error") {
        "NOT READY"
    } else if !issues.is_empty() {
        "NEEDS REVIEW"
    } else {
        "READY"
    };

    info!(
        verdict = verdict,
        issues = issues.len(),
        "[BETA] Manufacturing validation complete"
    );

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "verdict": verdict,
            "fab_house": fab_house,
            "board_info": {
                "footprint_count": fp_count,
                "copper_layers": copper_layers,
                "net_count": net_count,
                "track_count": track_count
            },
            // Null means DRC did not run, and an issue above says so. Never a
            // zeroed-out object: this tool must not be able to imply a clean
            // board it never checked.
            "drc": drc_summary,
            "issues": issues,
            "summary": format!(
                "{}: {} issues found. {} footprints, {} copper layers.",
                verdict, issues.len(), fp_count, copper_layers
            )
        }))
        .unwrap(),
    ))
}

async fn handle_estimate_cost(
    args: &serde_json::Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let fab_house = args["fab_house"].as_str().unwrap_or("jlcpcb");
    let quantity = args["quantity"].as_u64().unwrap_or(5) as usize;

    info!(
        board = %board.display(),
        fab_house = %fab_house,
        quantity = quantity,
        "[BETA] Estimating manufacturing cost"
    );

    let content = tokio::fs::read_to_string(&board).await?;
    let tree = konnect_sexp::parser::parse_sexp(&content)?;

    // Count components
    let fps = tree.find_all("footprint");
    let component_count = fps.len();

    // The board's own copper count comes from its `(layers …)` table, through
    // the same function `get_board_info` uses (#461). A caller may still quote
    // at a different count, but the quote then says so instead of presenting
    // the requested number as the board's.
    let board_copper_layers = konnect_sexp::layers::copper_layer_count(&tree);
    let requested_layers = args["layers"].as_u64().map(|n| n as usize);
    let copper_layers = requested_layers.unwrap_or(board_copper_layers);
    let mut warnings: Vec<String> = Vec::new();
    match requested_layers {
        Some(requested) if requested != board_copper_layers => warnings.push(format!(
            "quoted at {requested} copper layers, but the board file declares \
             {board_copper_layers}; this estimate does not describe the board as saved"
        )),
        _ => {}
    }
    if board_copper_layers == 0 {
        warnings.push(
            "the board file declares no copper layers (no `(layers …)` table was read); \
             the layer count could not be taken from the board"
                .to_string(),
        );
    }

    // Estimate board dimensions from Edge.Cuts
    let (width_mm, height_mm) = estimate_board_dimensions(&tree);

    // Rough cost estimation based on fab house pricing models
    let (pcb_cost, assembly_cost, component_est) = match fab_house {
        "jlcpcb" => {
            let pcb = match copper_layers {
                // JLCPCB prices single-sided boards on the two-layer scale.
                1 | 2 => 2.0 + (quantity as f64 - 5.0).max(0.0) * 0.40,
                4 => 7.0 + (quantity as f64 - 5.0).max(0.0) * 1.40,
                6 => 15.0 + (quantity as f64 - 5.0).max(0.0) * 3.00,
                _ => 30.0 + (quantity as f64 - 5.0).max(0.0) * 5.00,
            };
            let smt_setup = if component_count > 0 { 8.0 } else { 0.0 };
            let smt_per_board = component_count as f64 * 0.003 * quantity as f64;
            let comp_est = component_count as f64 * 0.05; // rough avg per component
            (pcb, smt_setup + smt_per_board, comp_est * quantity as f64)
        }
        "pcbway" => {
            let pcb = match copper_layers {
                1 | 2 => 5.0 + (quantity as f64 - 5.0).max(0.0) * 0.50,
                4 => 12.0 + (quantity as f64 - 5.0).max(0.0) * 2.00,
                _ => 25.0 + (quantity as f64 - 5.0).max(0.0) * 4.00,
            };
            let smt = component_count as f64 * 0.005 * quantity as f64;
            let comp_est = component_count as f64 * 0.08 * quantity as f64;
            (pcb, smt, comp_est)
        }
        _ => {
            let pcb = 10.0 + quantity as f64 * 2.0;
            (pcb, 0.0, 0.0)
        }
    };

    let total = pcb_cost + assembly_cost + component_est;

    debug!(
        pcb_cost = pcb_cost,
        assembly_cost = assembly_cost,
        component_est = component_est,
        total = total,
        "[BETA] Cost estimate calculated"
    );

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "fab_house": fab_house,
            "quantity": quantity,
            "board": {
                "width_mm": width_mm,
                "height_mm": height_mm,
                // What this estimate was priced at, and what the board itself
                // declares. They differ only when the caller passed `layers`.
                "copper_layers": copper_layers,
                "board_copper_layers": board_copper_layers,
                "component_count": component_count
            },
            "warnings": warnings,
            "cost_estimate": {
                "pcb_fabrication": format!("${:.2}", pcb_cost),
                "smt_assembly": format!("${:.2}", assembly_cost),
                "components_estimate": format!("${:.2}", component_est),
                "total_estimate": format!("${:.2}", total),
                "per_board": format!("${:.2}", total / quantity as f64)
            },
            "notes": [
                "Estimates are approximate — actual cost depends on board size, finish, and specific components",
                "Component costs are rough averages — use generate_bom with supply chain data for accurate pricing",
                format!("Based on {} quantity from {}", quantity, fab_house.to_uppercase())
            ],
            "disclaimer": "BETA: Cost estimates are indicative only. Always confirm with the fab house's online quoting tool."
        }))
        .unwrap(),
    ))
}

#[cfg(test)]
mod package_export_option_tests {
    use super::*;

    fn result_json(result: &CallToolResult) -> serde_json::Value {
        match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => {
                serde_json::from_str(text).unwrap()
            }
            other => panic!("expected text result, got {other:?}"),
        }
    }

    fn report(errors: usize, unconnected: Option<usize>) -> cli::DrcReport {
        // A warning of a rule the gate does not count (review H-M3: a
        // clearance warning counts as an error).
        let violation = |severity: &str| cli::DrcViolation { severity: severity.into(), description: "x".into(), rule: if severity == "error" { "clearance" } else { "silk_overlap" }.into(), pos: None, items: Vec::new() };
        cli::DrcReport {
            violations: (0..errors).map(|_| violation("error")).chain([violation("warning")]).collect(),
            unconnected_items: unconnected.map(|n| (0..n).map(|_| violation("error")).collect()),
            schematic_parity: None,
            ownership_diagnostic: None,
            schematic_parity_diagnostic: None,
        }
    }

    /// Review G-M2: what makes a package unchecked.
    #[test]
    fn package_checks_name_drc_errors_unconnected_and_stale_fills() {
        let clean = PackageChecks::from_reports(&report(0, Some(0)), &report(0, Some(0)));
        assert!(clean.failures().is_empty());
        assert_eq!(clean.fills(), Some("no_difference_found"));
        assert_eq!(clean.json()["drc_refilled"]["warnings"], 1);
        let stale = PackageChecks::from_reports(&report(0, Some(0)), &report(1, Some(0)));
        assert_eq!(stale.fills(), Some("stale"));
        assert!(stale.failures().iter().any(|f| f.contains("zone fills are stale")), "{:?}", stale.failures());
        let errors = PackageChecks::from_reports(&report(2, Some(0)), &report(2, Some(0)));
        assert!(errors.failures().iter().any(|f| f.contains("2 error(s)")));
        let open = PackageChecks::from_reports(&report(0, Some(3)), &report(0, Some(3)));
        assert!(open.failures().iter().any(|f| f.contains("3 unconnected")));
        let unknown = PackageChecks::from_reports(&report(0, None), &report(0, None));
        assert!(unknown.failures().iter().any(|f| f.starts_with("unchecked")));
        // Review 2b2 L-3 (kills R-M10): only the unconnected count differs.
        let unrouted = PackageChecks::from_reports(&report(0, Some(0)), &report(0, Some(2)));
        assert_eq!(unrouted.fills(), Some("stale"));
        // Equal counts, other findings: a violation on another item.
        let mut saved = report(1, Some(1));
        saved.violations[0].items.push(serde_json::from_value(json!({"description": "Zone", "pos": null, "uuid": "z-2"})).unwrap());
        let moved = PackageChecks::from_reports(&report(1, Some(1)), &saved);
        assert_eq!(moved.fills(), Some("stale"), "{moved:?}");
        assert!(moved.failures().iter().any(|f| f.contains("the same counts but other violations")), "{:?}", moved.failures());
        let mut saved = report(0, Some(1));
        saved.unconnected_items.as_mut().unwrap()[0].rule = "unconnected_items".into();
        assert_eq!(PackageChecks::from_reports(&report(0, Some(1)), &saved).fills(), Some("stale"));
        let failed = PackageChecks { error: Some("kicad-cli exited 1".into()), ..Default::default() };
        assert!(failed.failures()[0].starts_with("unchecked: KiCad's DRC could not run"));
        assert_eq!(failed.json()["ran"], false);
    }

    /// Review H-M3: the package gate counts fab floors and the write gate's
    /// copper faults as errors whatever their severity; other warnings are
    /// listed by rule and not counted.
    #[test]
    fn the_package_gate_counts_fab_floors_and_copper_faults_and_lists_other_warnings() {
        let v = |rule: &str, severity: &str, custom: Option<&str>| cli::DrcViolation {
            severity: severity.into(),
            description: custom.map_or("x".to_string(), |c| format!("Drilled hole too close to other hole (rule '{c}' min 0.2000 mm; actual 0.1500 mm)")),
            rule: rule.into(),
            pos: None,
            items: Vec::new(),
        };
        let r = cli::DrcReport {
            violations: vec![
                v("hole_to_hole", "warning", Some("fab: jlcpcb via hole to via hole")),
                v("clearance", "warning", None),
                v("silk_overlap", "warning", Some("fab: jlcpcb pad to silkscreen")),
                v("silk_overlap", "warning", Some("fab: jlcpcb pad to silkscreen")),
                v("hole_to_hole", "warning", None),
                v("track_width", "error", Some("fab: jlcpcb track width, outer")),
            ],
            unconnected_items: Some(Vec::new()),
            schematic_parity: None,
            ownership_diagnostic: None,
            schematic_parity_diagnostic: None,
        };
        let c = PackageChecks::from_reports(&r, &r);
        assert_eq!(c.refilled, Some((3, Some(0), 3)), "{c:?}");
        assert_eq!(c.promoted, vec![
            RuleCount { rule: "clearance".into(), custom_rule: None, count: 1 },
            RuleCount { rule: "hole_to_hole".into(), custom_rule: Some("fab: jlcpcb via hole to via hole".into()), count: 1 },
        ]);
        assert_eq!(c.warnings_by_rule, vec![
            RuleCount { rule: "hole_to_hole".into(), custom_rule: None, count: 1 },
            RuleCount { rule: "silk_overlap".into(), custom_rule: Some("fab: jlcpcb pad to silkscreen".into()), count: 2 },
        ]);
        let failure = c.failures().join(" ");
        assert!(failure.contains("3 error(s)") && failure.contains("hole_to_hole ('fab: jlcpcb via hole to via hole')"), "{failure}");
        let j = c.json();
        assert_eq!(j["drc_refilled"]["warnings_by_rule"][1]["count"], 2, "{j:#}");
        assert_eq!(j["drc_refilled"]["counted_as_errors_by_rule"][0]["rule"], "clearance", "{j:#}");
    }

    /// Review 2b2 L-4: the board file changes between the checks and the
    /// plots (a fake kicad-cli edits it when asked to plot): the package is
    /// incomplete and unchecked, with both hashes named.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_board_changed_during_the_export_makes_the_package_incomplete() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("p.kicad_pcb");
        let text = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)))\n";
        std::fs::write(&board, text).unwrap();
        let cli = dir.path().join("fake-kicad-cli");
        std::fs::write(
            &cli,
            format!(
                "#!/usr/bin/env python3\nimport sys, json\nargs = sys.argv[1:]\nif 'drc' in args:\n    json.dump({{'violations': [], 'unconnected_items': [], 'schematic_parity': []}}, open(args[args.index('--output') + 1], 'w'))\n    sys.exit(0)\np = {:?}\nt = open(p).read().rstrip()\nopen(p, 'w').write(t[:-1] + ' (gr_text \"moved\" (at 1 1) (layer \"F.Cu\")))\\n')\nsys.exit(1)\n",
                board.display().to_string()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ctx = ToolContext::new(
            crate::tools::ServerConfig { kicad_cli: cli.display().to_string(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: false, eager_toolsets: false },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        );
        let out = dir.path().join("package");
        let args = json!({"board": board, "output_dir": out, "fab_house": "generic", "include_assembly": false, "gerber_layers": ["F.Cu"]});
        let result = handle_export_manufacturing_package(&args, &ctx).await.unwrap();
        let body = result_json(&result);
        assert!(result.is_error, "{body:#}");
        assert_eq!(body["checked"], false, "{body:#}");
        let line = body["warnings"].as_array().unwrap().iter().filter_map(|w| w.as_str()).find(|w| w.contains("changed while the package was made")).unwrap_or_else(|| panic!("{body:#}")).to_string();
        assert!(line.contains(&crate::tools::route_log::sha256_hex(text)), "{line}");
        assert!(line.contains(&crate::tools::route_log::sha256_hex(&std::fs::read_to_string(&board).unwrap())), "{line}");
    }

    async fn export_with_real_cli(board_text: &str, require_checks: Option<bool>) -> (bool, serde_json::Value, std::path::PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("p.kicad_pcb");
        std::fs::write(&board, board_text).unwrap();
        let ctx = ToolContext::new(
            crate::tools::ServerConfig {
                kicad_cli: std::env::var("KICAD_CLI").unwrap_or_else(|_| "kicad-cli".into()),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        );
        let out = dir.path().join("package");
        let mut args = json!({"board": board, "output_dir": out, "fab_house": "generic", "include_assembly": false});
        if let Some(required) = require_checks {
            args["require_checks"] = json!(required);
        }
        let result = handle_export_manufacturing_package(
            &args,
            &ctx,
        )
        .await
        .unwrap();
        (result.is_error, result_json(&result), out, dir)
    }

    /// Review G-M2 with C-L5, by KiCad 10.0.8's kicad-cli: a pour filled
    /// before a track was added (a saved-file track move without refill)
    /// makes the package incomplete with "stale"; the same board refilled
    /// is complete and checked; the board hash is stamped.
    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn the_package_is_tied_to_drc_and_fill_checks_of_its_board_hash() {
        let current = include_str!("../../tests/fixtures/package_check/current.kicad_pcb");
        let (err, body, out, _dir) = export_with_real_cli(current, Some(true)).await;
        assert!(!err, "{body:#}");
        assert_eq!(body["checked"], true, "{body:#}");
        assert_eq!(body["checks"]["fills"], "no_difference_found");
        // Review H-L1: the saved file's bytes, as sha256sum prints them.
        assert_eq!(body["board_sha256"], bytes_sha256(current.as_bytes()));
        assert_eq!(body["plotted_content_sha256"], crate::tools::route_log::sha256_hex(current));
        let stamp: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(out.join("package-check.json")).unwrap()).unwrap();
        assert_eq!(stamp["board_sha256"], body["board_sha256"]);
        assert_eq!(stamp["complete"], true);
        assert!(body["summary"].as_str().unwrap().starts_with("Complete package, checked"), "{body:#}");

        let stale = include_str!("../../tests/fixtures/package_check/stale.kicad_pcb");
        // The default is to require the checks.
        let (err, body, _, _dir) = export_with_real_cli(stale, None).await;
        assert!(err, "{body:#}");
        assert_eq!(body["complete"], false);
        assert_eq!(body["checks"]["fills"], "stale", "{body:#}");
        assert!(body["warnings"].to_string().contains("zone fills are stale"), "{body:#}");
        assert!(body["next_steps"].as_str().unwrap().starts_with("Do not upload"));

        // The AI may decide to take the package unchecked; the reply says so.
        let (err, body, _, _dir) = export_with_real_cli(stale, Some(false)).await;
        assert!(!err, "{body:#}");
        assert_eq!(body["complete"], true);
        assert_eq!(body["checked"], false);
        assert!(body["summary"].as_str().unwrap().contains("UNCHECKED"), "{body:#}");
        assert!(body["notes"].to_string().contains("zone fills are stale"), "{body:#}");
    }

    #[test]
    fn package_schema_exposes_applied_gerber_and_position_options() {
        let package = tools()
            .into_iter()
            .find(|tool| tool.name == "export_manufacturing_package")
            .unwrap();
        let properties = &package.input_schema["properties"];
        assert_eq!(properties["gerber_layers"]["items"]["type"], "string");
        assert_eq!(properties["position_units"]["enum"], json!(["mm", "in"]));
        assert_eq!(
            properties["position_side"]["enum"],
            json!(["front", "back", "both"])
        );
        assert_eq!(properties["jlcpcb_cpl_corrections_path"]["type"], "string");
    }

    /// Review R3-L5 (Fable mutant X5): the saved file changing during a
    /// live export is a warning; unchanged, or no live snapshot, is not.
    #[test]
    fn a_saved_file_that_changed_during_a_live_export_is_a_warning() {
        let same: std::io::Result<String> = Ok("aa".into());
        let other: std::io::Result<String> = Ok("bb".into());
        let gone: std::io::Result<String> = Err(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"));
        assert_eq!(super::saved_file_changed_warning(true, "aa", &same), None);
        let w = super::saved_file_changed_warning(true, "aa", &other).expect("a warning");
        assert!(w.contains("saved board file changed") && w.contains("now bb"), "{w}");
        assert!(super::saved_file_changed_warning(true, "aa", &gone).is_some_and(|w| w.contains("unreadable")));
        assert_eq!(super::saved_file_changed_warning(false, "aa", &other), None, "no snapshot: the file is the plotted board");
    }

    /// Review R3-L2: an accepted package of unsaved live changes is recorded
    /// as such, and the stamp says board_sha256 is not the plotted board.
    #[test]
    fn an_accepted_unsaved_package_is_recorded_in_the_stamp() {
        assert!(super::unsaved_changes_accepted(Some(false), true));
        assert!(!super::unsaved_changes_accepted(Some(false), false), "not accepted: incomplete instead");
        assert!(!super::unsaved_changes_accepted(Some(true), true), "nothing unsaved to accept");
        assert!(!super::unsaved_changes_accepted(None, true));
        assert!(super::board_sha256_is_of(Some(false)).contains("NOT the plotted board"));
        assert!(super::board_sha256_is_of(Some(true)).contains("which is the plotted board"));
        assert!(super::board_sha256_is_of(None).contains("which is the plotted board"));
    }

    /// Review H-L1: unsaved live changes make the package incomplete unless
    /// the caller accepts them; a saved-file package is never asked.
    #[test]
    fn unsaved_live_changes_are_a_warning_unless_accepted() {
        assert!(matches!(super::unsaved_changes(Some(false), false), Some(Err(w)) if w.contains("unsaved changes")));
        assert!(matches!(super::unsaved_changes(Some(false), true), Some(Ok(n)) if n.contains("accepted: allow_unsaved_changes")));
        assert!(super::unsaved_changes(Some(true), false).is_none());
        assert!(super::unsaved_changes(None, false).is_none());
    }

    #[tokio::test]
    async fn package_is_an_error_when_cli_success_produces_no_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("live_ipc.kicad_pcb");
        // Real KiCad 9 output, as required for tests that parse board layers.
        std::fs::write(
            &board,
            include_str!("../../../konnect-ipc/tests/fixtures/live_ipc.kicad_pcb"),
        )
        .unwrap();
        let cli = crate::tools::cli::test_support::noop_cli(dir.path());
        let ctx = ToolContext::new(
            crate::tools::ServerConfig {
                kicad_cli: cli.display().to_string(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        );

        // Review E-L8: a zip from an earlier run must not stay beside a
        // failed run's files.
        std::fs::create_dir_all(dir.path().join("package")).unwrap();
        let stale = dir.path().join("package/gerbers-live_ipc.zip");
        std::fs::write(&stale, b"old").unwrap();
        let result = handle_export_manufacturing_package(
            &json!({
                "board": board.display().to_string(),
                "output_dir": dir.path().join("package").display().to_string(),
                "include_assembly": false
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error, "incomplete package must fail closed");
        let body = result_json(&result);
        assert_eq!(body["complete"], false);
        assert!(!stale.exists(), "the earlier zip is removed");
        assert!(body["notes"].to_string().contains("the earlier"), "{body}");
        assert!(dir.path().join("package").join(INCOMPLETE_MARKER).exists(), "the folder says it is incomplete");
        assert_eq!(body["files"], json!([]));
        assert!(body["warnings"].as_array().unwrap().len() >= 2, "{body}");
        assert!(body["next_steps"]
            .as_str()
            .unwrap()
            .starts_with("Do not upload"));
    }

    #[tokio::test]
    async fn jlcpcb_assembly_rejects_non_metric_positions_before_writing_output() {
        let dir = tempfile::tempdir().unwrap();
        let board = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/specctra_two_resistors_locked.kicad_pcb");
        let output = dir.path().join("package");
        let ctx = ToolContext::new(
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
        );

        let result = handle_export_manufacturing_package(
            &json!({
                "board": board,
                "output_dir": output,
                "fab_house": "jlcpcb",
                "include_assembly": true,
                "position_units": "in"
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error);
        assert!(!output.exists(), "invalid request must not create output");
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text result, got {other:?}"),
        };
        assert!(text.contains("must use millimetres"));
    }

    #[tokio::test]
    async fn jlcpcb_policy_is_rejected_when_the_export_cannot_apply_it() {
        let dir = tempfile::tempdir().unwrap();
        let board = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/specctra_two_resistors_locked.kicad_pcb");
        let output = dir.path().join("package");
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, "{}").unwrap();
        let ctx = ToolContext::new(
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
        );

        let result = handle_export_manufacturing_package(
            &json!({
                "board": board,
                "output_dir": output,
                "fab_house": "generic",
                "include_assembly": true,
                "jlcpcb_cpl_corrections_path": policy
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error);
        assert!(!output.exists(), "invalid request must not create output");
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text result, got {other:?}"),
        };
        assert!(text.contains("requires fab_house='jlcpcb'"));
    }
}

/// Review H-M2 + H-L1: the folder of an incomplete package does not look
/// ready, and the stamp says what it is of. A fake kicad-cli plots one
/// Gerber and one drill file and answers DRC with `FAKE_DRC_ERRORS` errors
/// (read from a file beside it, so parallel tests do not share it).
#[cfg(all(test, unix))]
pub(crate) mod review_h_package_tests {
    use super::*;

    /// Named after the DRC answer it gives, so the DRC cache (keyed on the
    /// CLI path) never serves another answer's report.
    pub(crate) fn fake_cli(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let spec = std::fs::read(dir.join("drc.json")).unwrap_or_default();
        let cli = dir.join(format!("fake-kicad-cli-{}", &bytes_sha256(&spec)[..12]));
        let script = r#"#!/usr/bin/env python3
import sys, json, os
args = sys.argv[1:]
here = os.path.dirname(os.path.abspath(sys.argv[0]))
def arg(name):
    return args[args.index(name) + 1]
board = args[-1]
stem = os.path.splitext(os.path.basename(board))[0]
if 'drc' in args:
    spec = json.load(open(os.path.join(here, 'drc.json'))) if os.path.exists(os.path.join(here, 'drc.json')) else []
    json.dump({'violations': spec, 'unconnected_items': [], 'schematic_parity': []}, open(arg('--output'), 'w'))
    sys.exit(0)
if 'gerbers' in args:
    open(os.path.join(arg('--output'), stem + '-F_Cu.gbr'), 'w').write('G04 fake*\n')
    sys.exit(0)
if 'drill' in args:
    open(os.path.join(arg('--output'), stem + '-PTH.drl'), 'w').write('M48\n')
    sys.exit(0)
sys.exit(1)
"#;
        std::fs::write(&cli, script).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        cli
    }

    /// DRC violations the fake reports: (rule, severity).
    pub(crate) fn set_drc(dir: &Path, violations: &[(&str, &str)]) {
        let v: Vec<serde_json::Value> = violations.iter().map(|(rule, severity)| json!({"type": rule, "severity": severity, "description": format!("{rule} violation"), "items": []})).collect();
        std::fs::write(dir.join("drc.json"), serde_json::to_string(&v).unwrap()).unwrap();
    }

    pub(crate) fn ctx(cli: &Path) -> ToolContext {
        ToolContext::new(
            crate::tools::ServerConfig { kicad_cli: cli.display().to_string(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: false, eager_toolsets: false },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        )
    }

    pub(crate) const BOARD: &str = "(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)))\n";

    pub(crate) async fn export(dir: &Path, out: &Path) -> (bool, serde_json::Value, serde_json::Value) {
        let board = dir.join("p.kicad_pcb");
        if !board.exists() {
            std::fs::write(&board, BOARD).unwrap();
        }
        let cli = fake_cli(dir);
        let args = json!({"board": board, "output_dir": out, "fab_house": "jlcpcb", "include_assembly": false, "gerber_layers": ["F.Cu"]});
        let result = handle_export_manufacturing_package(&args, &ctx(&cli)).await.unwrap();
        let text = match result.content.first() { Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(), _ => panic!() };
        let stamp = serde_json::from_str(&std::fs::read_to_string(out.join("package-check.json")).unwrap()).unwrap();
        (result.is_error, serde_json::from_str(&text).unwrap(), stamp)
    }

    #[tokio::test]
    async fn an_incomplete_package_has_no_zip_and_a_marker_and_says_so_in_its_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("fab");
        set_drc(dir.path(), &[("clearance", "error")]);
        let (err, body, stamp) = export(dir.path(), &out).await;
        assert!(err, "{body:#}");
        assert_eq!(body["complete"], false);
        assert!(!out.join("gerbers-p.zip").exists(), "no zip for an incomplete package");
        assert!(out.join(INCOMPLETE_MARKER).exists(), "the folder says it is incomplete");
        assert_eq!(body["incomplete_marker"], out.join(INCOMPLETE_MARKER).to_string_lossy().to_string());
        let marker = std::fs::read_to_string(out.join(INCOMPLETE_MARKER)).unwrap();
        assert!(marker.contains("do not upload") && marker.contains("1 error(s)"), "{marker}");
        assert_eq!(stamp["complete"], false, "{stamp:#}");
        assert_eq!(stamp["warnings"], body["warnings"]);
        assert!(!stamp["warnings"].as_array().unwrap().is_empty());
        // Hashes: the saved file's bytes (sha256sum), the content of the
        // plotted text, every file.
        assert_eq!(stamp["board_sha256"], bytes_sha256(BOARD.as_bytes()));
        assert_eq!(stamp["plotted_content_sha256"], crate::tools::route_log::sha256_hex(BOARD));
        assert_eq!(stamp["board_content_sha256"], stamp["plotted_content_sha256"]);
        assert_eq!(stamp["live_matches_saved"], serde_json::Value::Null, "no live board");
        let hashes = stamp["file_sha256"].as_object().unwrap();
        assert_eq!(hashes.len(), 2, "{stamp:#}");
        assert_eq!(hashes["gerbers/p-F_Cu.gbr"], bytes_sha256(b"G04 fake*\n"));
        assert!(body["notes"].to_string().contains("No Gerber zip"), "{body:#}");
    }

    #[tokio::test]
    async fn a_complete_package_zips_removes_the_marker_and_a_later_incomplete_run_removes_the_zip() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("fab");
        set_drc(dir.path(), &[("clearance", "error")]);
        let _ = export(dir.path(), &out).await;
        assert!(out.join(INCOMPLETE_MARKER).exists());
        assert!(out.join("gerbers").join(INCOMPLETE_MARKER).exists(), "R3-L6: the gerbers folder carries it too");
        set_drc(dir.path(), &[]);
        let (err, body, stamp) = export(dir.path(), &out).await;
        assert!(!err, "{body:#}");
        assert_eq!((body["complete"].as_bool(), stamp["complete"].as_bool()), (Some(true), Some(true)));
        assert!(out.join("gerbers-p.zip").exists());
        assert!(!out.join(INCOMPLETE_MARKER).exists(), "the earlier marker is removed");
        assert!(!out.join("gerbers").join(INCOMPLETE_MARKER).exists(), "and the one in gerbers/");
        assert!(stamp["file_sha256"].as_object().unwrap().contains_key("gerbers-p.zip"), "{stamp:#}");
        assert_eq!(body["incomplete_marker"], serde_json::Value::Null);
        assert_eq!((stamp["unsaved_changes_accepted"].as_bool(), body["unsaved_changes_accepted"].as_bool()), (Some(false), Some(false)), "{stamp:#}");
        assert!(stamp["board_sha256_is_of"].as_str().is_some_and(|t| t.contains("which is the plotted board")), "{stamp:#}");
        set_drc(dir.path(), &[("clearance", "error")]);
        let (err, body, _) = export(dir.path(), &out).await;
        assert!(err);
        assert!(!out.join("gerbers-p.zip").exists(), "the complete run's zip is gone");
        assert!(body["notes"].to_string().contains("was removed"), "{body:#}");
    }
}

#[cfg(test)]
mod jlcpcb_assembly_tests {
    use super::*;

    /// Captured verbatim from KiCad 10.0.6 using:
    /// `kicad-cli pcb export pos --format csv --units mm --side both`
    /// against the repository's real `pic_programmer.kicad_pcb` fixture.
    const KICAD_POSITIONS: &str =
        include_str!("../../tests/fixtures/positions_pic_programmer_kicad10.csv");
    const ISSUE_518_POSITIONS: &str =
        include_str!("../../tests/fixtures/positions_jlcpcb_issue518_kicad10.csv");

    fn built_in_policies() -> JlcpcbCorrectionPolicies {
        JlcpcbCorrectionPolicies {
            built_in: parse_jlcpcb_correction_policy(BUILT_IN_JLCPCB_CORRECTIONS, "test").unwrap(),
            project: None,
        }
    }

    fn csv_rows(bytes: &[u8]) -> Vec<Vec<String>> {
        csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(bytes)
            .records()
            .map(|record| record.unwrap().iter().map(str::to_string).collect())
            .collect()
    }

    #[test]
    fn real_kicad_positions_become_the_documented_jlcpcb_cpl_schema() {
        let export = jlcpcb_cpl_from_kicad_csv(KICAD_POSITIONS, &built_in_policies()).unwrap();
        let rows = csv_rows(&export.bytes);
        assert_eq!(
            rows[0],
            ["Designator", "Mid X", "Mid Y", "Layer", "Rotation"]
        );
        assert_eq!(
            rows[1],
            ["JP1", "148.082000", "-97.790000", "bottom", "180.000000"]
        );
        assert!(rows.iter().any(|row| {
            row.as_slice() == ["R10", "114.300000", "-48.260000", "top", "0.000000"]
        }));
        assert_eq!(export.designators.len(), rows.len() - 1);
        assert!(export.designators.contains("JP1"));
        assert!(export.designators.contains("R10"));
        assert_eq!(export.orientation_evidence.status, "PREVIEW_REQUIRED");
        assert!(!export.orientation_evidence.physical_validation);
    }

    #[test]
    fn malformed_or_ambiguous_position_rows_fail_instead_of_becoming_cpl() {
        let missing_column = "Ref,Package,PosX,PosY,Rot\nR1,R_0402,1,2,0\n";
        let policies = built_in_policies();
        assert!(jlcpcb_cpl_from_kicad_csv(missing_column, &policies)
            .unwrap_err()
            .to_string()
            .contains("Side"));

        let duplicate =
            "Ref,Package,PosX,PosY,Rot,Side\nR1,R_0402,1,2,0,top\nR1,R_0402,3,4,0,bottom\n";
        assert!(jlcpcb_cpl_from_kicad_csv(duplicate, &policies)
            .unwrap_err()
            .to_string()
            .contains("duplicate CPL designator"));

        let invalid_number = "Ref,Package,PosX,PosY,Rot,Side\nR1,R_0402,left,2,0,top\n";
        assert!(jlcpcb_cpl_from_kicad_csv(invalid_number, &policies)
            .unwrap_err()
            .to_string()
            .contains("invalid PosX"));
    }

    #[test]
    fn native_midpoint_conversion_precedes_explicit_user_offsets() {
        let project = parse_jlcpcb_correction_policy(
            r#"{
            "schema_version":1,"policy_id":"observed-jst-model","provenance":"test",
            "component_overrides":[{"id":"j1","designator":"J1",
            "rotation_degrees":0,"offset_x_mm":3,"offset_y_mm":4}]
        }"#,
            "test",
        )
        .unwrap();
        let policies = JlcpcbCorrectionPolicies {
            built_in: built_in_policies().built_in,
            project: Some(project),
        };
        let midpoints = std::collections::BTreeMap::from([(
            "J1".into(),
            jlcpcb_midpoints::Midpoint {
                designator: "J1".into(),
                anchor_x_mm: 15.0,
                anchor_y_mm: 6.0,
                midpoint_x_mm: 16.25,
                midpoint_y_mm: 6.0,
                algorithm: "kicad_native_board_pad_boxes_union_center",
            },
        )]);
        let source = "Ref,Val,Package,PosX,PosY,Rot,Side\nJ1,X,JST,15,-6,0,top\n";
        let (source, geometry) = jlcpcb_midpoints::convert_positions(source, &midpoints).unwrap();
        let export = jlcpcb_cpl_from_kicad_csv(&source, &policies).unwrap();
        assert_eq!(
            &csv_rows(&export.bytes)[1][1..],
            ["19.250000", "-2.000000", "top", "0.000000"]
        );
        assert_eq!(geometry[0].anchor_x_mm, 15.0);
        assert_eq!(geometry[0].midpoint_x_mm, 16.25);
    }

    #[test]
    fn built_in_rules_correct_soic_usb_c_bottom_and_normalize_angles() {
        let source = concat!(
            "Ref,Val,Package,PosX,PosY,Rot,Side\n",
            "U1,timer,Package_SO:SOIC-8_3.9x4.9mm_P1.27mm,47,-35,90,top\n",
            "J1,usb,Connector_USB:USB_C_Receptacle_HRO_TYPE-C-31-M-12,30,-26.5,0,top\n",
            "R1,10k,Resistor_SMD:R_0402_1005Metric,1,2,450,top\n",
            "U2,timer,Package_SO:SOIC-8_3.9x4.9mm_P1.27mm,5,6,90,bottom\n",
        );
        let export = jlcpcb_cpl_from_kicad_csv(source, &built_in_policies()).unwrap();
        let rows = csv_rows(&export.bytes);
        assert_eq!(rows[1][4], "0.000000");
        assert_eq!(rows[2][4], "180.000000");
        assert_eq!(rows[3][4], "90.000000");
        assert_eq!(rows[4][4], "0.000000");
        assert_eq!(export.orientation_evidence.applied_corrections.len(), 3);
        assert_eq!(export.orientation_evidence.unmatched_footprints.len(), 1);
        assert_eq!(
            export.orientation_evidence.unmatched_footprints[0].designator,
            "R1"
        );
    }

    #[test]
    fn project_component_override_precedes_project_and_built_in_footprint_rules() {
        let project = parse_jlcpcb_correction_policy(
            r#"{
              "schema_version": 1,
              "policy_id": "project-clock-v1",
              "provenance": "Project owner verified in JLCPCB placement preview",
              "footprint_rules": [{
                "id": "project-soic",
                "footprint_prefix": "SOIC-8_",
                "rotation_degrees": 90,
                "offset_x_mm": 1,
                "offset_y_mm": -2
              }],
              "component_overrides": [{
                "id": "u1-exact",
                "designator": "U1",
                "rotation_degrees": 45,
                "offset_x_mm": 3,
                "offset_y_mm": 4
              }]
            }"#,
            "project test",
        )
        .unwrap();
        let policies = JlcpcbCorrectionPolicies {
            built_in: built_in_policies().built_in,
            project: Some(project),
        };
        let source = concat!(
            "Ref,Val,Package,PosX,PosY,Rot,Side\n",
            "U1,timer,Package_SO:SOIC-8_3.9x4.9mm_P1.27mm,1,2,10,top\n",
            "U2,timer,Package_SO:SOIC-8_3.9x4.9mm_P1.27mm,1,2,10,top\n",
        );
        let export = jlcpcb_cpl_from_kicad_csv(source, &policies).unwrap();
        let rows = csv_rows(&export.bytes);
        assert_eq!(&rows[1][1..], ["4.000000", "6.000000", "top", "55.000000"]);
        assert_eq!(&rows[2][1..], ["2.000000", "0.000000", "top", "100.000000"]);
        assert_eq!(
            export.orientation_evidence.applied_corrections[0].match_kind,
            "component_override"
        );
        assert_eq!(
            export.orientation_evidence.applied_corrections[1].rule_id,
            "project-soic"
        );
    }

    #[test]
    fn malformed_or_ambiguous_correction_policies_fail_closed() {
        let unsupported = r#"{
          "schema_version": 2,
          "policy_id": "future",
          "provenance": "test"
        }"#;
        assert!(parse_jlcpcb_correction_policy(unsupported, "test")
            .unwrap_err()
            .to_string()
            .contains("unsupported schema_version"));

        let duplicate = r#"{
          "schema_version": 1,
          "policy_id": "duplicate",
          "provenance": "test",
          "component_overrides": [
            {"id":"first", "designator":"U1", "rotation_degrees":90},
            {"id":"second", "designator":"U1", "rotation_degrees":180}
          ]
        }"#;
        assert!(parse_jlcpcb_correction_policy(duplicate, "test")
            .unwrap_err()
            .to_string()
            .contains("duplicate override"));
    }

    #[test]
    fn real_issue_518_kicad_fixture_changes_only_known_package_values() {
        let export = jlcpcb_cpl_from_kicad_csv(ISSUE_518_POSITIONS, &built_in_policies()).unwrap();
        let rows = csv_rows(&export.bytes);
        let u1 = rows.iter().find(|row| row[0] == "U1").unwrap();
        let j1 = rows.iter().find(|row| row[0] == "J1").unwrap();
        let r1 = rows.iter().find(|row| row[0] == "R1").unwrap();
        assert_eq!(u1, &["U1", "47.000000", "-35.000000", "top", "0.000000"]);
        assert_eq!(j1, &["J1", "30.000000", "-26.500000", "top", "180.000000"]);
        assert_eq!(r1, &["R1", "38.000000", "-24.000000", "top", "90.000000"]);
        assert_eq!(export.designators.len(), 12);
    }

    #[test]
    fn fully_enumerated_bom_groups_match_individual_cpl_rows() {
        let bom = "\"Designator\",\"Comment\",\"Footprint\",\"LCSC Part #\"\n\"C1,C2,C3\",\"100nF\",\"C_0402\",\"C1525\"\n\"R1\",\"10k\",\"R_0402\",\"C25744\"\n";
        let bom_refs = jlcpcb_bom_designators(bom).unwrap();
        let cpl_refs = ["C1", "C2", "C3", "R1"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(jlcpcb_designator_mismatch(&cpl_refs, &bom_refs, &[]), None);
    }

    #[test]
    fn compressed_ranges_and_cross_file_mismatches_fail_closed() {
        let ranged = "Designator,Comment\nC1-C3,100nF\n";
        assert!(jlcpcb_bom_designators(ranged)
            .unwrap_err()
            .to_string()
            .contains("compressed designator range"));

        let cpl = ["C1", "C2", "U1"].into_iter().map(str::to_string).collect();
        let bom = ["C1", "C2", "R1"].into_iter().map(str::to_string).collect();
        let mismatch = jlcpcb_designator_mismatch(&cpl, &bom, &[]).unwrap();
        assert!(mismatch.contains("missing from BOM [U1]"));
        assert!(mismatch.contains("missing from CPL [R1]"));
    }

    /// This is an output-level test of KiCad's range switch, not merely an
    /// assertion about the argument vector. The checked-in schematic is a
    /// KiCad demo saved by KiCad and contains groups of one, two, and more than
    /// three identical parts across a hierarchy.
    #[tokio::test]
    #[ignore = "requires an installed KiCad 10 kicad-cli"]
    async fn real_kicad_grouped_bom_enumerates_every_reference() {
        let cli_path = std::env::var("KICAD_CLI_PATH").unwrap_or_else(|_| "kicad-cli".into());
        let schematic = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/project_ownership/complex_hierarchy.kicad_sch");
        let dir = tempfile::tempdir().unwrap();
        let enumerated = dir.path().join("enumerated.csv");
        let ranged = dir.path().join("ranged.csv");

        let options = cli::BomOptions {
            fields: Some("Reference,Value,Footprint"),
            labels: Some("Designator,Comment,Footprint"),
            group_by: Some("Value,Footprint"),
            exclude_dnp: true,
        };
        cli::export_bom_with_ref_range_delimiter(&cli_path, &schematic, &enumerated, &options, "")
            .await
            .unwrap();
        let source = tokio::fs::read_to_string(&enumerated).await.unwrap();
        let mut reader = csv::Reader::from_reader(source.as_bytes());
        let mut group_sizes = Vec::new();
        for row in reader.records() {
            let row = row.unwrap();
            let group = row.get(0).unwrap();
            assert!(!group.contains('-'), "compressed group escaped: {group}");
            group_sizes.push(group.split(',').count());
        }
        assert!(group_sizes.contains(&1));
        assert!(group_sizes.contains(&2));
        assert!(group_sizes.iter().any(|size| *size >= 3));

        cli::export_bom(&cli_path, &schematic, &ranged, &options)
            .await
            .unwrap();
        let ranged_source = tokio::fs::read_to_string(&ranged).await.unwrap();
        let ranged_refs = jlcpcb_bom_designators(&ranged_source).unwrap_err();
        assert!(ranged_refs
            .to_string()
            .contains("compressed designator range"));
    }

    /// The KiCad ECC83 demo contains board footprints excluded from both the
    /// BOM and position files. Running the real exporters proves their output
    /// populations remain identical after the JLCPCB transformations.
    #[tokio::test]
    #[ignore = "requires KiCad 10 kicad-cli and the exact ECC83 demo PCB open with IPC enabled"]
    async fn real_kicad_exclusions_leave_a_matched_bom_and_cpl() {
        let cli_path = std::env::var("KICAD_CLI_PATH").unwrap_or_else(|_| "kicad-cli".into());
        let fixture_root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../konnect-sexp/tests/fixtures");
        let schematic = fixture_root.join("variants/ecc83-pp.kicad_sch");
        let board = fixture_root.join("ecc83-pp.kicad_pcb");
        let dir = tempfile::tempdir().unwrap();
        let bom = dir.path().join("BOM-ecc83.csv");
        let cpl = dir.path().join("CPL-ecc83.csv");

        let client = konnect_ipc::KiCadIpcClient::new(
            konnect_ipc::detect_ipc_address().expect("open the exact demo PCB with IPC enabled"),
        );
        let snapshot =
            jlcpcb_midpoints::capture(&client, client.find_open_board(&board).unwrap()).unwrap();
        let staged = dir.path().join("ecc83-pp.kicad_pcb");
        std::fs::write(&staged, &snapshot.contents).unwrap();
        let cpl_export =
            export_jlcpcb_cpl(&cli_path, &staged, &cpl, "both", None, &snapshot.midpoints)
                .await
                .unwrap();
        let options = cli::BomOptions {
            fields: Some("Reference,Value,Footprint"),
            labels: Some("Designator,Comment,Footprint"),
            group_by: Some("Value,Footprint"),
            exclude_dnp: true,
        };
        cli::export_bom_with_ref_range_delimiter(&cli_path, &schematic, &bom, &options, "")
            .await
            .unwrap();
        let bom_source = tokio::fs::read_to_string(&bom).await.unwrap();
        let bom_refs = jlcpcb_bom_designators(&bom_source).unwrap();
        assert_eq!(
            jlcpcb_designator_mismatch(&cpl_export.designators, &bom_refs, &cpl_export.not_placed),
            None
        );
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Distinct nets and routed items on the board, read from the parsed tree.
///
/// Both net shapes have to be handled. KiCad ≤ 9 declares each net once at top
/// level — `(net 1 "GND")` — and items refer to it by number, `(net 1)`. KiCad
/// 10 dropped the top-level table entirely and writes the name on every item,
/// `(net "GND")`. Counting names when any are present covers both without
/// double-counting a KiCad 9 net through its declaration *and* its references.
///
/// Tracks are always direct children of `(kicad_pcb …)`, so they are counted
/// there rather than by walking: `(arc …)` also appears inside `(pts …)` of a
/// zone outline, which is not routed copper.
fn count_nets_and_tracks(tree: &konnect_sexp::SexpNode) -> (usize, usize) {
    use std::collections::HashSet;

    fn walk(node: &konnect_sexp::SexpNode, names: &mut HashSet<String>, ids: &mut HashSet<String>) {
        let Some(children) = node.children() else {
            return;
        };
        if node.head() == Some("net") {
            match children.last() {
                // (net 1 "GND") and (net "GND") both end in the quoted name.
                Some(konnect_sexp::SexpNode::Str(name)) if !name.is_empty() => {
                    names.insert(name.clone());
                }
                // (net 1) — a bare reference in a file whose table we have not
                // seen. Net 0 is the unconnected pseudo-net.
                Some(konnect_sexp::SexpNode::Atom(id)) if id != "0" => {
                    ids.insert(id.clone());
                }
                _ => {}
            }
        }
        for child in children {
            walk(child, names, ids);
        }
    }

    let mut names = HashSet::new();
    let mut ids = HashSet::new();
    walk(tree, &mut names, &mut ids);
    let net_count = if names.is_empty() {
        ids.len()
    } else {
        names.len()
    };

    let track_count =
        tree.find_all("segment").len() + tree.find_all("via").len() + tree.find_all("arc").len();

    (net_count, track_count)
}

fn find_setup_value(content: &str, key: &str) -> Option<f64> {
    let pat = format!("({} ", key);
    let pos = content.find(&pat)?;
    let after = &content[pos + pat.len()..];
    let end = after.find(')')?;
    after[..end].trim().parse().ok()
}

/// Width and height of the Edge.Cuts outline, or (0, 0) when the board has
/// no readable outline. Uses the parsed tree: the old substring scan cut each
/// `(gr_line` block at its first `)\n`, which on a KiCad-saved board falls
/// before the `(layer "Edge.Cuts")` line, so every saved board measured 0 × 0.
fn estimate_board_dimensions(tree: &konnect_sexp::parser::SexpNode) -> (f64, f64) {
    match konnect_sexp::board::board_outline_bbox(tree) {
        // Rounded to the micron: arc extrema leave float noise (50.000000000003).
        Some((x0, y0, x1, y1)) => (
            ((x1 - x0) * 1000.0).round() / 1000.0,
            ((y1 - y0) * 1000.0).round() / 1000.0,
        ),
        None => (0.0, 0.0), // Unknown
    }
}

#[cfg(test)]
mod board_dimension_tests {
    use super::*;
    use konnect_sexp::parser::parse_sexp;

    /// KiCad 10 writes each `gr_line` over several lines, with `(layer
    /// "Edge.Cuts")` after the `(stroke …)` block. The old scan stopped at the
    /// first `)\n` and never saw the layer, so this board measured 0 × 0.
    #[test]
    fn kicad_saved_outline_is_measured() {
        let board = "(kicad_pcb\n\t(version 20260206)\n\
            \t(gr_line\n\t\t(start 100 100)\n\t\t(end 150 100)\n\t\t(stroke\n\t\t\t(width 0.05)\n\t\t\t(type default)\n\t\t)\n\t\t(layer \"Edge.Cuts\")\n\t)\n\
            \t(gr_line\n\t\t(start 150 100)\n\t\t(end 150 140)\n\t\t(stroke\n\t\t\t(width 0.05)\n\t\t\t(type default)\n\t\t)\n\t\t(layer \"Edge.Cuts\")\n\t)\n\
            \t(gr_line\n\t\t(start 150 140)\n\t\t(end 100 140)\n\t\t(stroke\n\t\t\t(width 0.05)\n\t\t\t(type default)\n\t\t)\n\t\t(layer \"Edge.Cuts\")\n\t)\n\
            \t(gr_line\n\t\t(start 100 140)\n\t\t(end 100 100)\n\t\t(stroke\n\t\t\t(width 0.05)\n\t\t\t(type default)\n\t\t)\n\t\t(layer \"Edge.Cuts\")\n\t)\n\
            \t(gr_line\n\t\t(start 0 0)\n\t\t(end 400 300)\n\t\t(stroke\n\t\t\t(width 0.1)\n\t\t\t(type default)\n\t\t)\n\t\t(layer \"F.SilkS\")\n\t)\n\
            )\n";
        let tree = parse_sexp(board).unwrap();
        let (w, h) = estimate_board_dimensions(&tree);
        assert!((w - 50.0).abs() < 1e-9 && (h - 40.0).abs() < 1e-9, "{w} x {h}");
    }

    #[test]
    fn board_without_outline_is_unknown() {
        let tree = parse_sexp("(kicad_pcb (version 20260206))").unwrap();
        assert_eq!(estimate_board_dimensions(&tree), (0.0, 0.0));
    }
}

#[cfg(test)]
mod net_track_count_tests {
    use super::*;
    use konnect_sexp::parser::parse_sexp;

    /// KiCad 10 (file format 20260206) writes tab indentation, puts each
    /// `(segment …)` / `(via …)` on its own multi-line form, and has **no**
    /// top-level net table — every item names its net instead. The old
    /// substring probes (`"\n  (net "`, `"(segment "`, `"(via "`) match none of
    /// that, so a fully routed board reported net_count 0 / track_count 0 and
    /// still came back READY.
    const KICAD_10_BOARD: &str = "(kicad_pcb\n\
        \t(version 20260206)\n\
        \t(generator \"pcbnew\")\n\
        \t(segment\n\t\t(start 110 110)\n\t\t(end 120 110)\n\t\t(width 0.2)\n\t\t(layer \"F.Cu\")\n\t\t(net \"GND\")\n\t)\n\
        \t(segment\n\t\t(start 120 110)\n\t\t(end 130 120)\n\t\t(width 0.2)\n\t\t(layer \"F.Cu\")\n\t\t(net \"GND\")\n\t)\n\
        \t(via\n\t\t(at 130 120)\n\t\t(size 0.6)\n\t\t(drill 0.3)\n\t\t(net \"GND\")\n\t)\n\
        \t(segment\n\t\t(start 110 130)\n\t\t(end 120 130)\n\t\t(width 0.2)\n\t\t(layer \"B.Cu\")\n\t\t(net \"VCC\")\n\t)\n\
        )\n";

    /// KiCad ≤ 9: a top-level net table plus numeric references on the items.
    /// The same net must not be counted once for its declaration and again for
    /// every segment that mentions it.
    const KICAD_9_BOARD: &str = "(kicad_pcb\n\
        \t(version 20241229)\n\
        \t(net 0 \"\")\n\
        \t(net 1 \"GND\")\n\
        \t(net 2 \"VCC\")\n\
        \t(segment (start 110 110) (end 120 110) (width 0.2) (layer \"F.Cu\") (net 1))\n\
        \t(segment (start 120 110) (end 130 120) (width 0.2) (layer \"F.Cu\") (net 1))\n\
        \t(via (at 130 120) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net 1))\n\
        \t(segment (start 110 130) (end 120 130) (width 0.2) (layer \"B.Cu\") (net 2))\n\
        )\n";

    #[test]
    fn counts_a_kicad_10_board_with_no_top_level_net_table() {
        let tree = parse_sexp(KICAD_10_BOARD).unwrap();
        assert_eq!(count_nets_and_tracks(&tree), (2, 4));
    }

    #[test]
    fn counts_a_kicad_9_board_without_double_counting_declarations() {
        let tree = parse_sexp(KICAD_9_BOARD).unwrap();
        assert_eq!(count_nets_and_tracks(&tree), (2, 4));
    }

    #[test]
    fn the_unconnected_pseudo_net_does_not_count() {
        let tree = parse_sexp("(kicad_pcb\n\t(net 0 \"\")\n)\n").unwrap();
        assert_eq!(count_nets_and_tracks(&tree), (0, 0));
    }

    /// A zone outline may carry `(arc …)` inside its `(pts …)`; that is a
    /// polygon corner, not routed copper.
    #[test]
    fn zone_outline_arcs_are_not_routed_copper() {
        let board = "(kicad_pcb\n\
            \t(zone\n\t\t(net \"GND\")\n\t\t(polygon\n\t\t\t(pts\n\t\t\t\t(xy 0 0)\n\t\t\t\t(arc (start 1 0) (mid 2 1) (end 1 2))\n\t\t\t)\n\t\t)\n\t)\n\
            )\n";
        let tree = parse_sexp(board).unwrap();
        assert_eq!(count_nets_and_tracks(&tree), (1, 0));
    }

    // ─── End to end through the tool ─────────────────────────────────────────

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

    async fn validate(board_text: &str) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::write(&board, board_text).unwrap();
        let result = handle_validate_for_manufacturing(
            &json!({ "board": board.to_str().unwrap() }),
            &test_ctx(),
        )
        .await
        .unwrap();
        match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => {
                serde_json::from_str(text).unwrap()
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_routed_kicad_10_board_reports_its_nets_and_tracks() {
        let report = validate(KICAD_10_BOARD).await;
        assert_eq!(report["board_info"]["net_count"], json!(2));
        assert_eq!(report["board_info"]["track_count"], json!(4));
    }

    /// The symptom that surfaced this: an unrouted board came back READY on the
    /// routing check because both counts read zero, so the `net_count > 3 &&
    /// track_count == 0` guard could never fire.
    #[tokio::test]
    async fn an_unrouted_kicad_10_board_is_flagged_not_ready() {
        let board = "(kicad_pcb\n\
            \t(version 20260206)\n\
            \t(gr_line (start 0 0) (end 10 0) (layer \"Edge.Cuts\"))\n\
            \t(footprint \"R:R_0402\"\n\
            \t\t(pad \"1\" smd rect (at 0 0) (size 1 1) (net \"GND\"))\n\
            \t\t(pad \"2\" smd rect (at 1 0) (size 1 1) (net \"VCC\"))\n\
            \t)\n\
            \t(footprint \"R:R_0402\"\n\
            \t\t(pad \"1\" smd rect (at 5 0) (size 1 1) (net \"SDA\"))\n\
            \t\t(pad \"2\" smd rect (at 6 0) (size 1 1) (net \"SCL\"))\n\
            \t)\n\
            )\n";
        let report = validate(board).await;
        assert_eq!(report["board_info"]["net_count"], json!(4));
        assert_eq!(report["board_info"]["track_count"], json!(0));
        assert_eq!(report["verdict"], json!("NOT READY"));
        let issues = report["issues"].as_array().unwrap();
        assert!(
            issues.iter().any(|i| i["issue"]
                .as_str()
                .unwrap_or("")
                .contains("no traces routed")),
            "{issues:?}"
        );
    }
}

#[cfg(test)]
mod readiness_evidence_tests {
    use super::*;
    use serde_json::json;

    /// No kicad-cli, so DRC cannot run — the point of these tests.
    fn ctx_without_kicad_cli() -> ToolContext {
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

    async fn validate(board_text: &str) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::write(&board, board_text).unwrap();
        let result = handle_validate_for_manufacturing(
            &json!({ "board": board.to_str().unwrap() }),
            &ctx_without_kicad_cli(),
        )
        .await
        .unwrap();
        match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => {
                serde_json::from_str(text).unwrap()
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    /// A board that passes every check this tool performs itself.
    const CLEAN_LOOKING_BOARD: &str = "(kicad_pcb\n\
        \t(version 20260206)\n\
        \t(generator \"pcbnew\")\n\
        \t(layers\n\t\t(0 \"F.Cu\" signal)\n\t\t(31 \"B.Cu\" signal)\n\t)\n\
        \t(gr_line (start 0 0) (end 50 0) (layer \"Edge.Cuts\") (width 0.1))\n\
        \t(footprint \"R:R_0402\"\n\
        \t\t(pad \"1\" smd rect (at 5 0) (size 1 1) (net \"SDA\"))\n\
        \t)\n\
        \t(segment (start 0 0) (end 5 0) (width 0.25) (layer \"F.Cu\") (net \"SDA\"))\n\
        )\n";

    /// #247. This tool returned `READY` with zero issues on a board carrying
    /// 25 DRC errors and an unrouted item, because it never asked DRC —
    /// its only routing check fires when a board has *no* tracks at all.
    ///
    /// The test context has no kicad-cli, so DRC cannot run. Missing evidence
    /// must block the verdict: "I found nothing wrong" is not the same claim
    /// as "nothing is wrong", and only one of them justifies ordering boards.
    #[tokio::test]
    async fn readiness_needs_drc_evidence_not_just_an_absence_of_findings() {
        let report = validate(CLEAN_LOOKING_BOARD).await;

        assert_ne!(
            report["verdict"], "READY",
            "a board whose DRC was never run cannot be declared ready: {report}"
        );
        assert!(report["drc"].is_null(), "no DRC ran, so no DRC summary");
        let issues = report["issues"].as_array().unwrap();
        assert!(
            issues.iter().any(|i| i["issue"]
                .as_str()
                .unwrap_or("")
                .contains("DRC could not run")),
            "the missing evidence must be named: {issues:?}"
        );
    }
}

#[cfg(test)]
mod copper_layer_count_tests {
    //! Issue #461: `estimate_cost` and `validate_for_manufacturing` counted
    //! copper layers by finding the substring `signal)` in the file text, so a
    //! board whose inner layers are `power`/`mixed`/`jumper` planes was quoted
    //! as a two-layer board while `get_board_info` on the same file said six.
    //!
    //! The fixture is pcbnew's own serialization of a six-layer board with two
    //! `power` planes and one `mixed` layer — provenance in
    //! `tests/fixtures/six_layer_power_planes_kicad10.README.md`. The old
    //! substring count reads it as 3.

    use super::*;
    use serde_json::json;

    const SIX_LAYER: &str =
        include_str!("../../tests/fixtures/six_layer_power_planes_kicad10.kicad_pcb");

    /// Two copper layers, both `signal` — the control the old scan got right.
    const TWO_LAYER: &str = "(kicad_pcb\n\
        \t(version 20260206)\n\
        \t(generator \"pcbnew\")\n\
        \t(layers\n\t\t(0 \"F.Cu\" signal)\n\t\t(31 \"B.Cu\" signal)\n\t)\n\
        \t(gr_line (start 0 0) (end 50 0) (layer \"Edge.Cuts\") (width 0.1))\n\
        )\n";

    fn ctx() -> ToolContext {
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

    fn text_of(result: CallToolResult) -> serde_json::Value {
        match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => {
                serde_json::from_str(text).unwrap()
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    async fn estimate(board_text: &str, extra: serde_json::Value) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::write(&board, board_text).unwrap();
        let mut args =
            json!({ "board": board.to_str().unwrap(), "fab_house": "jlcpcb", "quantity": 5 });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        text_of(handle_estimate_cost(&args, &ctx()).await.unwrap())
    }

    async fn validate(board_text: &str) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::write(&board, board_text).unwrap();
        text_of(
            handle_validate_for_manufacturing(&json!({ "board": board.to_str().unwrap() }), &ctx())
                .await
                .unwrap(),
        )
    }

    /// The fixture really does defeat the substring scan; if a future KiCad
    /// resave changed that, this test would be proving nothing.
    #[test]
    fn the_fixture_defeats_a_substring_count() {
        let substring =
            SIX_LAYER.matches("signal)").count() + SIX_LAYER.matches("signal \"").count();
        assert_eq!(substring, 3, "fixture must carry non-signal copper");
        let tree = konnect_sexp::parser::parse_sexp(SIX_LAYER).unwrap();
        assert_eq!(konnect_sexp::layers::copper_layer_count(&tree), 6);
    }

    /// The reported case: a six-layer board priced as a six-layer board, with
    /// the quote's count and the board's count agreeing and no warning.
    #[tokio::test]
    async fn estimate_cost_prices_the_boards_declared_copper_count() {
        let report = estimate(SIX_LAYER, json!({})).await;
        assert_eq!(report["board"]["copper_layers"], 6, "{report}");
        assert_eq!(report["board"]["board_copper_layers"], 6);
        assert_eq!(
            report["cost_estimate"]["pcb_fabrication"], "$15.00",
            "JLCPCB six-layer price at quantity 5, not the two-layer $2.00: {report}"
        );
        assert_eq!(report["warnings"], json!([]));

        let control = estimate(TWO_LAYER, json!({})).await;
        assert_eq!(control["board"]["copper_layers"], 2);
        assert_eq!(control["cost_estimate"]["pcb_fabrication"], "$2.00");
    }

    /// A caller may quote at a different count, but the response must say the
    /// board disagrees rather than present the request as the board's fact.
    #[tokio::test]
    async fn estimate_cost_reports_a_layer_override_against_the_board() {
        let report = estimate(SIX_LAYER, json!({ "layers": 2 })).await;
        assert_eq!(report["board"]["copper_layers"], 2, "priced as asked");
        assert_eq!(
            report["board"]["board_copper_layers"], 6,
            "but the board says six"
        );
        assert_eq!(report["cost_estimate"]["pcb_fabrication"], "$2.00");
        let warnings = report["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{report}");
        let text = warnings[0].as_str().unwrap();
        assert!(
            text.contains("quoted at 2") && text.contains("declares 6"),
            "{text}"
        );

        // Asking for the count the board already has is not a discrepancy.
        let agree = estimate(SIX_LAYER, json!({ "layers": 6 })).await;
        assert_eq!(agree["warnings"], json!([]));
    }

    /// No `(layers …)` table: zero and a warning, never an invented two.
    #[tokio::test]
    async fn estimate_cost_does_not_invent_two_layers_for_a_board_without_a_table() {
        let report = estimate(
            "(kicad_pcb (version 20260206) (generator \"pcbnew\"))",
            json!({}),
        )
        .await;
        assert_eq!(report["board"]["copper_layers"], 0);
        assert_eq!(report["board"]["board_copper_layers"], 0);
        assert!(
            report["warnings"][0]
                .as_str()
                .unwrap()
                .contains("no copper layers"),
            "{report}"
        );
    }

    #[tokio::test]
    async fn validate_for_manufacturing_counts_copper_structurally() {
        let report = validate(SIX_LAYER).await;
        assert_eq!(report["board_info"]["copper_layers"], 6, "{report}");
        assert!(report["summary"]
            .as_str()
            .unwrap()
            .contains("6 copper layers"));

        let control = validate(TWO_LAYER).await;
        assert_eq!(control["board_info"]["copper_layers"], 2);
    }
}

#[cfg(test)]
mod jlcpcb_sourcing_tests {
    use super::jlcpcb_bom_sourcing;
    use std::collections::BTreeSet;

    #[test]
    fn rows_without_lcsc_fail_closed_unless_allowed() {
        let bom = "\"Comment\",\"Designator\",\"Footprint\",\"LCSC Part #\"\n\
                   \"100nF\",\"C1,C2\",\"C_0603\",\"C14663\"\n\
                   \"10k\",\"R1\",\"R_0603\",\"\"\n\
                   \"Feather\",\"J5\",\"Socket\",\"\"\n\
                   \"LED\",\"D1\",\"LED_0603\",\"LED-RED\"\n";
        let none = BTreeSet::new();
        let problems = jlcpcb_bom_sourcing(bom, &none).unwrap();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("R1, J5"));
        assert!(problems[1].contains("D1 ('LED-RED')"));
        let allowed: BTreeSet<String> = ["J5".to_string()].into();
        let problems = jlcpcb_bom_sourcing(bom, &allowed).unwrap();
        assert!(problems[0].contains("R1") && !problems[0].contains("J5"));
    }

    #[test]
    fn a_bom_without_an_lcsc_column_is_one_problem() {
        let bom = "\"Reference\",\"Value\",\"Footprint\"\n\"C1\",\"100nF\",\"C_0603\"\n";
        let problems = jlcpcb_bom_sourcing(bom, &BTreeSet::new()).unwrap();
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("no LCSC column"));
    }
}

#[cfg(test)]
mod cpl_bom_exclusion_tests {
    use super::{
        drop_cpl_rows, drop_unplaced_bom_designators, jlcpcb_bom_designators, jlcpcb_bom_sourcing,
        jlcpcb_designator_mismatch, not_in_bom, not_placed_footprints, not_placed_report, NotPlaced,
    };
    use std::collections::BTreeSet;

    #[test]
    fn fiducials_excluded_from_the_bom_leave_the_cpl() {
        let board = "(kicad_pcb
          (footprint \"Fiducial:Fiducial_1mm_Mask2mm\" (layer \"F.Cu\") (at 1 1) (property \"Reference\" \"FID1\") (attr smd exclude_from_bom))
          (footprint \"R\" (layer \"F.Cu\") (at 2 2) (property \"Reference\" \"R1\") (attr smd)))";
        let refs = not_in_bom(&not_placed_footprints(board));
        assert_eq!(refs.into_iter().collect::<Vec<_>>(), ["FID1"]);
        let csv = "Ref,Val,Package,PosX,PosY,Rot,Side\n\"FID1\",\"x\",\"f\",1,1,0,top\n\"R1\",\"1k\",\"r\",2,2,0,top\n";
        let out = drop_cpl_rows(csv, &not_in_bom(&not_placed_footprints(board)));
        assert!(!out.contains("FID1") && out.contains("R1") && out.starts_with("Ref,"), "{out}");
    }

    /// The Ethernet board's footprints, attributes as KiCad 10 writes them.
    const BOARD: &str = "(kicad_pcb
      (footprint \"Connector:Tag-Connect_TC2030-IDC-NL_2x03_P1.27mm_Vertical\" (layer \"F.Cu\") (at 5 5) (property \"Reference\" \"J3\") (attr exclude_from_pos_files exclude_from_bom))
      (footprint \"MountingHole:MountingHole_3.2mm_M3\" (layer \"F.Cu\") (at 1 1) (property \"Reference\" \"H1\") (attr exclude_from_pos_files exclude_from_bom))
      (footprint \"Logo\" (layer \"F.Cu\") (at 1 9) (property \"Reference\" \"G1\") (attr board_only))
      (footprint \"C\" (layer \"F.Cu\") (at 4 4) (property \"Reference\" \"C99\") (attr smd board_only) (pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\")))
      (footprint \"TP\" (layer \"F.Cu\") (at 6 6) (property \"Reference\" \"TP1\") (attr smd board_only exclude_from_pos_files) (pad \"1\" smd circle (at 0 0) (size 1 1) (layers \"F.Cu\")))
      (footprint \"R\" (layer \"F.Cu\") (at 3 3) (property \"Reference\" \"R2\") (attr smd dnp))
      (footprint \"R\" (layer \"F.Cu\") (at 2 2) (property \"Reference\" \"R1\") (attr smd)))";

    fn not_placed() -> Vec<NotPlaced> {
        not_placed_footprints(BOARD)
    }

    #[test]
    fn each_not_placed_footprint_carries_its_attributes() {
        let found = not_placed()
            .into_iter()
            .map(|fp| (fp.reference, fp.reasons))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            vec![
                ("G1".to_string(), vec!["board_only", "no_pads"]),
                ("H1".to_string(), vec!["exclude_from_pos_files", "exclude_from_bom"]),
                ("J3".to_string(), vec!["exclude_from_pos_files", "exclude_from_bom"]),
                ("R2".to_string(), vec!["dnp"]),
                ("TP1".to_string(), vec!["exclude_from_pos_files", "board_only"]),
            ]
        );
        // KiCad's exporter keeps board_only and exclude_from_bom rows; the
        // CPL drops them itself.
        assert_eq!(
            not_in_bom(&not_placed()).into_iter().collect::<Vec<_>>(),
            ["G1", "H1", "J3"]
        );
    }

    /// The Tag-Connect symbol is in the schematic BOM with no LCSC number;
    /// its footprint is pads only. Before: "missing from CPL [J3]" and an
    /// unsourced row, so the package read incomplete.
    #[test]
    fn a_pads_only_footprint_leaves_the_bom_and_the_package_is_complete_once_allowed() {
        let bom = "\"Comment\",\"Designator\",\"Footprint\",\"LCSC Part #\"\n\
                   \"TC2030\",\"J3\",\"Tag-Connect\",\"\"\n\
                   \"1k\",\"R1\",\"R_0402\",\"C11702\"\n";
        let (rewritten, removed) = drop_unplaced_bom_designators(bom, &not_placed()).unwrap();
        let rewritten = rewritten.expect("J3 removed");
        assert_eq!(removed, ["J3"]);
        assert!(rewritten.starts_with("\"Comment\",\"Designator\""), "{rewritten}");
        assert!(!rewritten.contains("J3") && rewritten.contains("C11702"), "{rewritten}");
        assert!(jlcpcb_bom_sourcing(&rewritten, &BTreeSet::new()).unwrap().is_empty());
        let bom_refs = jlcpcb_bom_designators(&rewritten).unwrap();
        let cpl_refs = BTreeSet::from(["R1".to_string()]);
        assert_eq!(jlcpcb_designator_mismatch(&cpl_refs, &bom_refs, &not_placed()), None);
        // Review E-L2: taking J3 out needs the caller's consent.
        let w = super::bom_removal_warnings(&not_placed(), &removed, &BTreeSet::new());
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("J3 (board: exclude_from_pos_files, exclude_from_bom)") && w[0].contains("board and schematic disagree"), "{w:?}");
        assert!(super::bom_removal_warnings(&not_placed(), &removed, &BTreeSet::from(["J3".to_string()])).is_empty());
        let notes = super::bom_removal_notes(&not_placed(), &removed);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("J3 removed from the JLCPCB BOM") && notes[0].contains("exclude_from_pos_files"), "{notes:?}");
        let report = not_placed_report(&not_placed(), &removed);
        let j3 = report.as_array().unwrap().iter().find(|e| e["reference"] == "J3").unwrap();
        assert_eq!(j3["removed_from_bom"], true);
        assert_eq!(j3["reasons"][0], "exclude_from_pos_files");
    }

    #[test]
    fn a_grouped_row_keeps_its_other_designators_and_quantity() {
        let bom = "Comment,Designator,Footprint,LCSC Part #,Quantity\n\
                   MountingHole,\"H1,H2\",M3,,2\n";
        let fps = vec![NotPlaced { reference: "H1".into(), reasons: vec!["exclude_from_pos_files"] }];
        let (rewritten, removed) = drop_unplaced_bom_designators(bom, &fps).unwrap();
        let rewritten = rewritten.unwrap();
        assert_eq!(removed, ["H1"]);
        assert!(rewritten.contains("\"H2\"") && rewritten.contains("\"1\"") && !rewritten.contains("H1"), "{rewritten}");
    }

    /// A sourced part whose footprint is excluded from placement is a real
    /// inconsistency: it stays in the BOM and the mismatch names the cause.
    #[test]
    fn a_sourced_row_with_a_not_placed_footprint_still_fails_with_the_reason() {
        let bom = "Comment,Designator,Footprint,LCSC Part #\nTC2030,J3,Tag-Connect,C123456\n1k,R1,R_0402,C11702\n";
        let (rewritten, removed) = drop_unplaced_bom_designators(bom, &not_placed()).unwrap();
        assert!(rewritten.is_none() && removed.is_empty());
        let bom_refs = jlcpcb_bom_designators(bom).unwrap();
        let cpl_refs = BTreeSet::from(["R1".to_string()]);
        let mismatch = jlcpcb_designator_mismatch(&cpl_refs, &bom_refs, &not_placed()).unwrap();
        assert!(mismatch.contains("missing from CPL [J3]"), "{mismatch}");
        assert!(mismatch.contains("J3 (exclude_from_pos_files, exclude_from_bom)"), "{mismatch}");
    }

    /// A real part placed in the PCB editor without a symbol (`board_only`
    /// with pads, no exclusion) is a placement: it stays in the CPL, and the
    /// BOM/CPL check still reports it missing from the BOM.
    #[test]
    fn a_board_only_part_with_pads_stays_a_placement() {
        let fps = not_placed();
        assert!(!fps.iter().any(|fp| fp.reference == "C99"));
        assert!(!not_in_bom(&fps).contains("C99"));
        let csv = "Ref,Val,Package,PosX,PosY,Rot,Side\n\"C99\",\"1u\",\"c\",4,4,0,top\n\"R1\",\"1k\",\"r\",2,2,0,top\n";
        assert!(drop_cpl_rows(csv, &not_in_bom(&fps)).contains("C99"));
        let cpl = BTreeSet::from(["C99".to_string(), "R1".to_string()]);
        let bom = BTreeSet::from(["R1".to_string()]);
        let mismatch = jlcpcb_designator_mismatch(&cpl, &bom, &fps).unwrap();
        assert!(mismatch.contains("missing from BOM [C99]"), "{mismatch}");
    }

    /// A pad-less `board_only` footprint (a logo) and one also marked
    /// `exclude_from_pos_files` are not placements.
    #[test]
    fn a_board_only_logo_or_excluded_footprint_is_not_a_placement() {
        let fps = not_placed();
        let refs = not_in_bom(&fps);
        assert!(refs.contains("G1"), "pad-less board_only leaves the CPL");
        assert!(!refs.contains("TP1"), "KiCad's exporter drops TP1 itself");
        assert!(fps.iter().any(|fp| fp.reference == "TP1"));
    }

    #[test]
    fn a_board_without_exclusions_leaves_the_bom_untouched() {
        let bom = "Comment,Designator,Footprint,LCSC Part #\n1k,R1,R_0402,C11702\n";
        assert_eq!(drop_unplaced_bom_designators(bom, &[]).unwrap(), (None, vec![]));
    }
}

#[cfg(test)]
mod fix2c_export_tests {
    //! Review fixes 2c: the export checks each LCSC number as
    //! assign_lcsc_parts does (E-M4), sheets not scanned (E-L4), and leaves
    //! no stale zip (E-L8).
    use super::*;
    use crate::tools::lcsc_assign::Sourcing;
    use std::collections::BTreeMap;

    fn sourcing(entries: &[(&str, Value)], sheets: &[&str]) -> Result<Sourcing, String> {
        Ok(Sourcing { by_reference: entries.iter().map(|(r, v)| (r.to_string(), v.clone())).collect(), sheets_not_scanned: sheets.iter().map(|s| s.to_string()).collect() })
    }
    use serde_json::Value;

    fn numbers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn unchecked_failed_and_unknown_numbers_each_make_the_package_incomplete() {
        let s = sourcing(&[
            ("R1", json!({"status": "ok", "lcsc": "C1"})),
            ("J1", json!({"status": "unchecked", "lcsc": "C2", "unchecked": ["package: no LCSC package is known for footprint 'X'"]})),
            ("C1", json!({"status": "problem", "lcsc": "C3", "problems": ["identity: the value '100n' (100nF) is not in the part's description 'resistor'"]})),
            ("U1", json!({"status": "ok", "lcsc": "C9"})),
        ], &[]);
        let w = jlcpcb_part_checks(&numbers(&[("R1", "C1"), ("J1", "C2"), ("C1", "C3"), ("U1", "C4"), ("X1", "C5")]), &BTreeSet::new(), &s);
        let all = w.join("\n");
        assert_eq!(w.len(), 3, "{all}");
        assert!(all.contains("J1 C2 (package: no LCSC package is known for footprint 'X')"), "{all}");
        assert!(all.contains("C1 C3 (identity: the value '100n'"), "{all}");
        assert!(all.contains("U1 C4") && all.contains("X1 C5"), "a BOM number that is not the checked one is not passed: {all}");
        assert!(!all.contains("R1"), "{all}");
        // allow_unsourced skips the check; a confirmed (ok) part passes.
        let allowed = BTreeSet::from(["J1".to_string(), "C1".to_string(), "U1".to_string(), "X1".to_string()]);
        assert!(jlcpcb_part_checks(&numbers(&[("R1", "C1"), ("J1", "C2"), ("C1", "C3"), ("U1", "C4"), ("X1", "C5")]), &allowed, &s).is_empty());
    }

    #[test]
    fn a_missing_database_or_unscanned_sheets_are_said() {
        let w = jlcpcb_part_checks(&numbers(&[("R1", "C1")]), &BTreeSet::new(), &Err("no JLCPCB database at /x".into()));
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("not checked against their parts (no JLCPCB database at /x)"), "{w:?}");
        let w = jlcpcb_part_checks(&numbers(&[("R1", "C1")]), &BTreeSet::new(), &sourcing(&[("R1", json!({"status": "ok", "lcsc": "C1"}))], &["amp.kicad_sch"]));
        assert_eq!(w, ["Sheets placed more than once were not checked for LCSC numbers: amp.kicad_sch"]);
    }

    /// The whole BOM check on a schematic and a seeded database: a right
    /// number passes, a resistor's number on the wrong value fails.
    #[test]
    fn the_bom_checks_read_the_schematic_and_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("jlc.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE components (LCSC TEXT, MFR_Part TEXT, Package TEXT, Manufacturer TEXT, Library_Type TEXT, Description TEXT, Datasheet TEXT, Price REAL, Stock INTEGER, Category TEXT);
             INSERT INTO components VALUES
              ('C25744','0402WGF1002TCE','0402','UNI-ROYAL','Basic','62.5mW 10kΩ ±1% Thick Film Resistor','',0.0005,40000000,''),
              ('C25900','0402WGF4701TCE','0402','UNI-ROYAL','Basic','62.5mW 4.7kΩ ±1% Thick Film Resistor','',0.0005,40000000,'');",
        )
        .unwrap();
        let sch = dir.path().join("t.kicad_sch");
        let text = include_str!("../../tests/fixtures/test.kicad_sch")
            .replace("(property \"Value\" \"10k\" (at 100 50 90) (effects (font (size 1.27 1.27))))", "(property \"Value\" \"10k\" (at 100 50 90) (effects (font (size 1.27 1.27))))\n    (property \"LCSC\" \"C25744\" (at 100 50 0) (effects (font (size 1.27 1.27)) hide))")
            .replace("(property \"Value\" \"4.7k\" (at 120 50 90) (effects (font (size 1.27 1.27))))", "(property \"Value\" \"4.7k\" (at 120 50 90) (effects (font (size 1.27 1.27))))\n    (property \"LCSC\" \"C25744\" (at 120 50 0) (effects (font (size 1.27 1.27)) hide))");
        std::fs::write(&sch, text).unwrap();
        let bom = "Comment,Designator,Footprint,LCSC Part #\n10k,R1,R_0402,C25744\n4.7k,R2,R_0402,C25744\n";
        let w = jlcpcb_bom_checks(bom, &sch, &db, &[], &[], &BTreeSet::new());
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("fail their check: R2 C25744 (identity: the value '4.7k'"), "{w:?}");
        let w = jlcpcb_bom_checks(bom, &sch, &dir.path().join("none.db"), &[], &[], &BTreeSet::new());
        assert!(w[0].contains("no JLCPCB database"), "{w:?}");
    }

    #[test]
    fn a_failed_zip_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("gerbers-b.zip");
        let err = write_zip(&zip, &[dir.path().join("missing.gbr")]).unwrap_err();
        assert!(format!("{err:#}").contains("No such file") || format!("{err:#}").contains("missing"), "{err:#}");
        assert!(!dir.path().join("gerbers-b.zip.tmp").exists() && !zip.exists());
    }
}

#[cfg(test)]
mod fix2c_board_harness {
    //! Review fixes 2c: the JLCPCB assembly export needs a live KiCad for the
    //! CPL midpoints, so its BOM checks are run here on saved files:
    //! `FIX2C_BOARD`, `FIX2C_SCH`, `FIX2C_DB`, `FIX2C_OUT`, optional
    //! `FIX2C_ALLOW` (comma list). Prints every warning.
    use super::*;

    #[tokio::test]
    #[ignore = "runs kicad-cli on a board given by environment variables"]
    async fn fix2c_bom_checks_on_a_saved_board() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
        let (board, sch, db, out) = (PathBuf::from(var("FIX2C_BOARD")), PathBuf::from(var("FIX2C_SCH")), PathBuf::from(var("FIX2C_DB")), PathBuf::from(var("FIX2C_OUT")));
        let allowed: BTreeSet<String> = std::env::var("FIX2C_ALLOW").unwrap_or_default().split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        std::fs::create_dir_all(&out).unwrap();
        let bom_path = out.join("BOM.csv");
        let options = cli::BomOptions {
            fields: Some("Value,Reference,Footprint,LCSC"),
            labels: Some("Comment,Designator,Footprint,LCSC Part #"),
            group_by: Some("Value,Footprint,LCSC"),
            exclude_dnp: true,
        };
        cli::export_bom_with_ref_range_delimiter("kicad-cli", &sch, &bom_path, &options, "").await.unwrap();
        let mut source = std::fs::read_to_string(&bom_path).unwrap();
        let not_placed = not_placed_footprints(&std::fs::read_to_string(&board).unwrap());
        let (rewritten, removed) = drop_unplaced_bom_designators(&source, &not_placed).unwrap();
        if let Some(r) = rewritten {
            source = r;
        }
        let warnings = jlcpcb_bom_checks(&source, &sch, &db, &not_placed, &removed, &allowed);
        println!("REMOVED_FROM_BOM {removed:?}");
        for w in &warnings {
            println!("WARNING {w}");
        }
        println!("COMPLETE {}", warnings.is_empty());
    }
}
