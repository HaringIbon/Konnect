//! `set_board_stackup`: write a fabricator's stackup into a closed board file.
//!
//! KiCad 10 does not implement `UpdateBoardStackup`, so there is no live path:
//! a board KiCad holds is refused. The board's copper layers are never added,
//! removed or renamed here; the stack given must name exactly the layers the
//! board has. The candidate is loaded by KiCad (a DRC run) and read back
//! before it replaces the file.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::layer_stack::{copper_layer_names, LayerStack};
use crate::tools::pcb_board::close_of_block;
use crate::tools::{get_path, invalid_arg, BoardAccess, ToolContext, ToolDef};
use anyhow::Context;
use serde_json::{json, Value};

/// KiCad's default solder mask thickness (`BOARD_STACKUP_ITEM`).
const DEFAULT_MASK_MM: f64 = 0.01;

pub(crate) fn tool() -> ToolDef {
    tool!(
        "set_board_stackup",
        "Write the physical stackup a fabricator will build into a closed board file: copper \
         thickness per layer, and each core or prepreg between them with thickness, material, \
         εr and loss tangent. Also sets the board thickness (their sum, solder mask included, as \
         KiCad computes it). The copper layers must be exactly the board's own, top to bottom: \
         add_layer creates inner layers first. Solder mask, paste and silkscreen entries, and edge \
         settings, are kept. KiCad must load the result before it is written; the file is \
         checkpointed first. Dry run by default. Refused while KiCad holds the board (KiCad 10 \
         has no live way to do this). Impedance widths depend on the stackup: run \
         apply_design_intent again afterwards.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                "copper": { "type": "array", "minItems": 2, "description": "Every copper layer, top to bottom", "items": {
                    "type": "object",
                    "properties": {
                        "layer": { "type": "string", "description": "'F.Cu', 'In1.Cu', …, 'B.Cu'" },
                        "thickness_mm": { "type": "number", "minimum": 0.005, "maximum": 0.5, "description": "Finished thickness; 1 oz is about 0.035" }
                    },
                    "required": ["layer", "thickness_mm"],
                    "additionalProperties": false
                } },
                "dielectrics": { "type": "array", "minItems": 1, "description": "The dielectric below each copper layer except the last, top to bottom. For several prepreg sheets in one gap give their total thickness", "items": {
                    "type": "object",
                    "properties": {
                        "type": { "type": "string", "enum": ["core", "prepreg"] },
                        "thickness_mm": { "type": "number", "minimum": 0.01, "maximum": 10 },
                        "material": { "type": "string", "minLength": 1 },
                        "epsilon_r": { "type": "number", "minimum": 1, "maximum": 20 },
                        "loss_tangent": { "type": "number", "minimum": 0, "maximum": 1 }
                    },
                    "required": ["type", "thickness_mm", "material", "epsilon_r"],
                    "additionalProperties": false
                } },
                "finish": { "type": "string", "description": "KiCad's copper finish name, e.g. 'ENIG'; default: the board's own" },
                "impedance_controlled": { "type": "boolean", "description": "Default: the board's own setting" },
                "source": { "type": "string", "minLength": 1, "description": "Where the numbers come from: the fab's stackup name or page. Returned, not stored in the board" },
                "dry_run": { "type": "boolean", "default": true }
            },
            "required": ["board", "copper", "dielectrics", "source"]
        }),
        |args, ctx| async move { handle_set_board_stackup(args, ctx).await }
    )
    .with_board_access(BoardAccess::ClosedBoardOnly)
}

#[derive(Debug, Clone, PartialEq)]
struct Dielectric {
    kind: String,
    thickness: f64,
    material: String,
    er: f64,
    loss: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Request {
    copper: Vec<(String, f64)>,
    dielectrics: Vec<Dielectric>,
    finish: Option<String>,
    impedance_controlled: Option<bool>,
}

impl Request {
    /// Read and range-check the arguments (the schema's limits again, for
    /// direct handler calls), and hold them to the board's own layers.
    fn from_args(args: &Value, board_layers: &[String]) -> Result<Self, CallToolResult> {
        let number = |v: &Value, field: &str, lo: f64, hi: f64| {
            v.as_f64()
                .filter(|n| (lo..=hi).contains(n))
                .ok_or_else(|| invalid_arg(field, &format!("must be a number from {lo} to {hi}")))
        };
        let text = |v: &Value, field: &str| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains(char::is_control))
                .map(str::to_string)
                .ok_or_else(|| invalid_arg(field, "must be a nonblank string on one line"))
        };
        let mut copper = Vec::new();
        for (i, c) in args["copper"].as_array().into_iter().flatten().enumerate() {
            copper.push((
                text(&c["layer"], &format!("copper[{i}].layer"))?,
                number(&c["thickness_mm"], &format!("copper[{i}].thickness_mm"), 0.005, 0.5)?,
            ));
        }
        let names: Vec<&str> = copper.iter().map(|c| c.0.as_str()).collect();
        if names != board_layers.iter().map(String::as_str).collect::<Vec<_>>() {
            return Err(invalid_arg(
                "copper",
                &format!("must name exactly the board's copper layers, top to bottom: {board_layers:?}; got {names:?}. add_layer adds an inner layer"),
            ));
        }
        let mut dielectrics = Vec::new();
        for (i, d) in args["dielectrics"].as_array().into_iter().flatten().enumerate() {
            let at = |f: &str| format!("dielectrics[{i}].{f}");
            let kind = text(&d["type"], &at("type"))?;
            if !matches!(kind.as_str(), "core" | "prepreg") {
                return Err(invalid_arg(&at("type"), "must be 'core' or 'prepreg'"));
            }
            dielectrics.push(Dielectric {
                kind,
                thickness: number(&d["thickness_mm"], &at("thickness_mm"), 0.01, 10.0)?,
                material: text(&d["material"], &at("material"))?,
                er: number(&d["epsilon_r"], &at("epsilon_r"), 1.0, 20.0)?,
                loss: match &d["loss_tangent"] {
                    Value::Null => None,
                    v => Some(number(v, &at("loss_tangent"), 0.0, 1.0)?),
                },
            });
        }
        if dielectrics.len() + 1 != copper.len() {
            return Err(invalid_arg(
                "dielectrics",
                &format!("{} copper layers need {} dielectrics, got {}", copper.len(), copper.len() - 1, dielectrics.len()),
            ));
        }
        Ok(Self {
            copper,
            dielectrics,
            finish: match &args["finish"] {
                Value::Null => None,
                v => Some(text(v, "finish")?),
            },
            impedance_controlled: match &args["impedance_controlled"] {
                Value::Null => None,
                v => Some(v.as_bool().ok_or_else(|| invalid_arg("impedance_controlled", "must be true or false"))?),
            },
        })
    }
}

// ─── Board text ──────────────────────────────────────────────────────────────

/// The direct children of the block opening at `open`, as (start, end) byte
/// ranges including their parentheses. Strings are skipped.
fn child_blocks(text: &str, open: usize) -> Vec<(usize, usize)> {
    let Some(close) = close_of_block(text, open) else { return Vec::new() };
    let bytes = text.as_bytes();
    let (mut out, mut i, mut quoted) = (Vec::new(), open + 1, false);
    while i < close {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            b'(' if !quoted => {
                let Some(end) = close_of_block(text, i) else { return out };
                out.push((i, end + 1));
                i = end;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

fn head(block: &str) -> &str {
    block[1..].split(|c: char| c.is_whitespace() || c == '(' || c == ')').next().unwrap_or("")
}

fn find_child(text: &str, open: usize, name: &str) -> Option<(usize, usize)> {
    child_blocks(text, open).into_iter().find(|(a, b)| head(&text[*a..*b]) == name)
}

fn num(v: f64) -> String {
    let r = (v * 1e6).round() / 1e6;
    format!("{r}")
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The `(stackup …)` block KiCad writes, keeping from `old` what the request
/// does not state. Returns it with the board thickness KiCad derives from it.
fn stackup_block(request: &Request, old: Option<&str>) -> (String, f64) {
    let children: Vec<&str> = old.map(|o| child_blocks(o, 0).into_iter().map(|(a, b)| &o[a..b]).collect()).unwrap_or_default();
    let kept_layer = |name: &str| {
        let start = format!("(layer {}", quoted(name));
        children.iter().find(|c| c.starts_with(&start)).map(|c| c.to_string())
    };
    let kept = |name: &str| children.iter().find(|c| head(c) == name).map(|c| c.to_string());
    let technical = |name: &str, kind: &str, mask: bool| {
        kept_layer(name).unwrap_or_else(|| {
            let thickness = if mask { format!("\n\t\t\t\t(thickness {})", num(DEFAULT_MASK_MM)) } else { String::new() };
            format!("(layer {}\n\t\t\t\t(type {}){thickness}\n\t\t\t)", quoted(name), quoted(kind))
        })
    };
    let mask_mm = |layer: &str| {
        konnect_sexp::parse_sexp(layer).ok().and_then(|n| n.find_f64("thickness")).unwrap_or(0.0)
    };
    let front_mask = technical("F.Mask", "Top Solder Mask", true);
    let back_mask = technical("B.Mask", "Bottom Solder Mask", true);
    let mut total = mask_mm(&front_mask) + mask_mm(&back_mask);

    let mut items = vec![technical("F.SilkS", "Top Silk Screen", false), technical("F.Paste", "Top Solder Paste", false), front_mask];
    for (i, (layer, thickness)) in request.copper.iter().enumerate() {
        total += thickness;
        items.push(format!("(layer {}\n\t\t\t\t(type \"copper\")\n\t\t\t\t(thickness {})\n\t\t\t)", quoted(layer), num(*thickness)));
        if let Some(d) = request.dielectrics.get(i) {
            total += d.thickness;
            // The colour is the board's own; the request does not state one.
            let color = kept_layer(&format!("dielectric {}", i + 1))
                .and_then(|old| child_blocks(&old, 0).into_iter().map(|(a, b)| old[a..b].to_string()).find(|c| head(c) == "color"))
                .map(|c| format!("\n\t\t\t\t{c}"))
                .unwrap_or_default();
            let loss = d.loss.map(|l| format!("\n\t\t\t\t(loss_tangent {})", num(l))).unwrap_or_default();
            items.push(format!(
                "(layer \"dielectric {}\"\n\t\t\t\t(type {}){color}\n\t\t\t\t(thickness {})\n\t\t\t\t(material {})\n\t\t\t\t(epsilon_r {}){loss}\n\t\t\t)",
                i + 1,
                quoted(&d.kind),
                num(d.thickness),
                quoted(&d.material),
                num(d.er)
            ));
        }
    }
    items.push(back_mask);
    items.push(technical("B.Paste", "Bottom Solder Paste", false));
    items.push(technical("B.SilkS", "Bottom Silk Screen", false));
    items.push(match &request.finish {
        Some(f) => format!("(copper_finish {})", quoted(f)),
        None => kept("copper_finish").unwrap_or_else(|| "(copper_finish \"None\")".into()),
    });
    items.push(match request.impedance_controlled {
        Some(on) => format!("(dielectric_constraints {})", if on { "yes" } else { "no" }),
        None => kept("dielectric_constraints").unwrap_or_else(|| "(dielectric_constraints no)".into()),
    });
    items.extend(["edge_connector", "castellated_pads", "edge_plating"].iter().filter_map(|n| kept(n)));
    let body: String = items.iter().map(|i| format!("\n\t\t\t{i}")).collect();
    (format!("(stackup{body}\n\t\t)"), total)
}

/// The board with the request's stackup and board thickness.
fn board_with_stackup(text: &str, request: &Request) -> anyhow::Result<(String, f64)> {
    let root = text.find("(kicad_pcb").context("not a KiCad board file")?;
    let setup = find_child(text, root, "setup");
    let old = setup.and_then(|(open, _)| find_child(text, open, "stackup"));
    let (block, total) = stackup_block(request, old.map(|(a, b)| &text[a..b]));
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    match (setup, old) {
        (_, Some((a, b))) => edits.push((a, b, block)),
        // KiCad writes the stackup first in `(setup`.
        (Some((open, _)), None) => {
            let at = open + "(setup".len();
            edits.push((at, at, format!("\n\t\t{block}")));
        }
        (None, None) => {
            let (_, end) = find_child(text, root, "layers").context("the board has no (layers) section")?;
            edits.push((end, end, format!("\n\t(setup\n\t\t{block}\n\t)")));
        }
    }
    let general = find_child(text, root, "general").context("the board has no (general) section")?;
    let thickness = format!("(thickness {})", num(total));
    match find_child(text, general.0, "thickness") {
        Some((a, b)) => edits.push((a, b, thickness)),
        None => {
            let at = general.0 + "(general".len();
            edits.push((at, at, format!("\n\t\t{thickness}")));
        }
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = text.to_string();
    for (a, b, new) in edits {
        out.replace_range(a..b, &new);
    }
    Ok((out, total))
}

/// Whether the candidate reads back as the stack asked for.
fn read_back_matches(text: &str, request: &Request, total: f64) -> anyhow::Result<bool> {
    let tree = konnect_sexp::parse_sexp(text).context("parse the new board")?;
    let Some(stack) = LayerStack::from_board(&tree) else { return Ok(false) };
    let near = |a: f64, b: f64| (a - b).abs() < 1e-5;
    let copper = stack.copper.len() == request.copper.len()
        && stack.copper.iter().zip(&request.copper).all(|(a, b)| a.0 == b.0 && near(a.1, b.1));
    let gaps = stack.gaps.len() == request.dielectrics.len()
        && stack.gaps.iter().zip(&request.dielectrics).all(|(a, b)| near(a.thickness_mm, b.thickness) && near(a.er, b.er));
    let board = tree.find("general").and_then(|g| g.find_f64("thickness")).is_some_and(|t| near(t, total));
    Ok(copper && gaps && board)
}

async fn handle_set_board_stackup(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let source = match args["source"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => return Ok(invalid_arg("source", "say where the stackup comes from")),
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let file = board.canonicalize().unwrap_or_else(|_| board.clone());
    // KiCad's own copy would overwrite the file, and may already differ from it.
    if let Some(hold) = crate::tools::pcb_board::saved_file_hold(ctx, &file, "stackup").await? {
        use crate::tools::pcb_board::SavedFileHold;
        if let SavedFileHold::Other(refusal) = hold {
            return Ok(refusal);
        }
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict { paths: vec![file.display().to_string()] },
            "set_board_stackup refused: KiCad holds this board (or left its editor lock). Save and close it in KiCad, or change the stackup in Board Setup > Board Stackup",
        ));
    }
    let before = match konnect_sexp::writer::read_consistent(&file) {
        Ok(text) => text,
        Err(e) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::FileNotFound { path: file.display().to_string() },
                format!("set_board_stackup: {} cannot be read ({e})", file.display()),
            ))
        }
    };
    let tree = konnect_sexp::parse_sexp(&before).context("parse the board")?;
    let request = match Request::from_args(args, &copper_layer_names(&tree)) {
        Ok(r) => r,
        Err(refusal) => return Ok(refusal),
    };
    let thickness_before = tree.find("general").and_then(|g| g.find_f64("thickness"));
    let had_stackup = tree.find("setup").and_then(|s| s.find("stackup")).is_some();
    let (after, total) = board_with_stackup(&before, &request)?;
    if !read_back_matches(&after, &request, total)? {
        anyhow::bail!("the new stackup did not read back as requested; nothing was written");
    }
    // KiCad must load it: a DRC run opens the whole board.
    if let Err(e) = crate::tools::pcb_routing::drc_with_project_rules(&ctx.config.kicad_cli, &file, &after, false).await {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::HandlerError { reason: format!("{e:#}") },
            format!("set_board_stackup refused: kicad-cli could not check the board with the new stackup, so nothing was written: {e:#}"),
        ));
    }
    let mut body = json!({
        "board": file,
        "dry_run": dry_run,
        "source": source,
        "copper_layer_count": request.copper.len(),
        "replaced_existing_stackup": had_stackup,
        "board_thickness_mm": { "before": thickness_before, "after": (total * 1e6).round() / 1e6 },
        "kicad_loads_it": true,
        "changed": after != before,
    });
    if dry_run {
        body["next_step"] = json!("call again with dry_run false to write it");
        return Ok(CallToolResult::json(&body));
    }
    if after == before {
        body["next_step"] = json!("the board already has this stackup; nothing was written");
        return Ok(CallToolResult::json(&body));
    }
    // KiCad may have opened the board during the check.
    if crate::tools::pcb_board::saved_file_hold(ctx, &file, "stackup").await?.is_some() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict { paths: vec![file.display().to_string()] },
            "set_board_stackup refused: KiCad opened this board during the check; nothing was written",
        ));
    }
    let checkpoint = crate::tools::board_history::write_checkpoint(&board, &before, "before-stackup", "saved file")?;
    match konnect_sexp::writer::write_atomic_if_unchanged(&file, &before, &after) {
        Ok(()) => {}
        Err(konnect_sexp::SexpError::Conflict { .. }) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::Conflict { paths: vec![file.display().to_string()] },
                "set_board_stackup refused: the board file changed while it was checked; nothing was written",
            ))
        }
        Err(e) => return Err(e.into()),
    }
    body["written"] = json!(file);
    body["checkpoint_before"] = json!(checkpoint);
    body["undo"] = json!(format!("restore_checkpoint '{checkpoint}'"));
    body["next_step"] = json!("impedance widths depend on the stackup: run apply_design_intent, then check_design_intent");
    Ok(CallToolResult::json(&body))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BARE: &str = "(kicad_pcb\n\t(version 20260206)\n\t(generator \"pcbnew\")\n\t(generator_version \"10.0\")\n\t(general\n\t\t(thickness 1.6)\n\t\t(legacy_teardrops no)\n\t)\n\t(paper \"A4\")\n\t(layers\n\t\t(0 \"F.Cu\" signal)\n\t\t(4 \"In1.Cu\" power)\n\t\t(6 \"In2.Cu\" power)\n\t\t(2 \"B.Cu\" signal)\n\t\t(1 \"F.Mask\" user)\n\t\t(3 \"B.Mask\" user)\n\t\t(25 \"Edge.Cuts\" user)\n\t)\n\t(setup\n\t\t(pad_to_mask_clearance 0)\n\t)\n\t(gr_text \"(stackup (layer\" (at 1 1 0) (layer \"F.Cu\") (effects (font (size 1 1) (thickness 0.1))))\n)\n";

    fn args(board: &std::path::Path) -> Value {
        json!({
            "board": board, "source": "test",
            "copper": [{"layer": "F.Cu", "thickness_mm": 0.035}, {"layer": "In1.Cu", "thickness_mm": 0.0152}, {"layer": "In2.Cu", "thickness_mm": 0.0152}, {"layer": "B.Cu", "thickness_mm": 0.035}],
            "dielectrics": [
                {"type": "prepreg", "thickness_mm": 0.2104, "material": "7628 \"A\"", "epsilon_r": 4.4, "loss_tangent": 0.02},
                {"type": "core", "thickness_mm": 1.065, "material": "FR4", "epsilon_r": 4.6},
                {"type": "prepreg", "thickness_mm": 0.2104, "material": "7628", "epsilon_r": 4.4}
            ]
        })
    }

    fn request(text: &str) -> Request {
        let tree = konnect_sexp::parse_sexp(text).unwrap();
        Request::from_args(&args(std::path::Path::new("x")), &copper_layer_names(&tree)).unwrap_or_else(|e| panic!("{e:?}"))
    }

    #[test]
    fn a_board_without_a_stackup_gets_one_and_its_thickness() {
        let request = request(BARE);
        let (text, total) = board_with_stackup(BARE, &request).unwrap();
        // 0.035 + 0.0152 + 0.0152 + 0.035 + 0.2104 + 1.065 + 0.2104, two 0.01 masks.
        assert!((total - 1.6062).abs() < 1e-9, "{total}");
        assert!(read_back_matches(&text, &request, total).unwrap());
        assert!(text.contains("(thickness 1.6062)") && text.contains("(pad_to_mask_clearance 0)"));
        assert!(text.contains("(gr_text \"(stackup (layer\""), "text that looks like a stackup is left alone");
        // Writing the same stackup again changes nothing.
        assert_eq!(board_with_stackup(&text, &request).unwrap().0, text);
    }

    #[test]
    fn what_the_request_does_not_state_is_kept() {
        let first = request(BARE);
        let (text, _) = board_with_stackup(BARE, &first).unwrap();
        let text = text
            .replace("(copper_finish \"None\")", "(copper_finish \"ENIG\")")
            .replace("(dielectric_constraints no)", "(dielectric_constraints yes)\n\t\t\t(edge_plating yes)")
            .replacen("(type \"Top Solder Mask\")", "(type \"Top Solder Mask\")\n\t\t\t\t(color \"Black\")", 1)
            .replacen("(thickness 0.01)", "(thickness 0.025)", 1)
            .replacen("(type \"core\")", "(type \"core\")\n\t\t\t\t(color \"PTFE natural\")", 1);
        let mut second = first.clone();
        second.copper[0].1 = 0.07;
        let (out, total) = board_with_stackup(&text, &second).unwrap();
        for kept in ["(copper_finish \"ENIG\")", "(dielectric_constraints yes)", "(edge_plating yes)", "(color \"Black\")", "(color \"PTFE natural\")", "(thickness 0.025)"] {
            assert!(out.contains(kept), "{kept} was lost: {out}");
        }
        assert!((total - (1.6062 + 0.035 + 0.015)).abs() < 1e-9, "{total}");
        assert_eq!(out.matches("(stackup\n").count(), 1);
        second.finish = Some("HAL lead-free".into());
        second.impedance_controlled = Some(false);
        let (out, _) = board_with_stackup(&out, &second).unwrap();
        assert!(out.contains("(copper_finish \"HAL lead-free\")") && out.contains("(dielectric_constraints no)"));
    }

    #[test]
    fn a_board_without_a_setup_section_gets_one() {
        let bare = BARE.replace("\t(setup\n\t\t(pad_to_mask_clearance 0)\n\t)\n", "");
        let request = request(&bare);
        let (text, total) = board_with_stackup(&bare, &request).unwrap();
        assert!(read_back_matches(&text, &request, total).unwrap());
    }

    #[test]
    fn wrong_layers_counts_and_numbers_are_refused() {
        let layers: Vec<String> = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"].map(String::from).to_vec();
        let base = args(std::path::Path::new("x"));
        assert!(Request::from_args(&base, &layers).is_ok());
        assert!(Request::from_args(&base, &layers[..2]).is_err(), "a two-layer board");
        for (path, bad) in [
            ("/copper/0/thickness_mm", json!(0)),
            ("/copper/1/layer", json!("In2.Cu")),
            ("/dielectrics/0/epsilon_r", json!(0.5)),
            ("/dielectrics/0/type", json!("air")),
            ("/dielectrics/1/material", json!(" ")),
            ("/dielectrics/0/loss_tangent", json!("low")),
        ] {
            let mut a = base.clone();
            *a.pointer_mut(path).unwrap() = bad;
            assert!(Request::from_args(&a, &layers).is_err(), "{path}");
        }
        let mut short = base.clone();
        short["dielectrics"].as_array_mut().unwrap().pop();
        assert!(Request::from_args(&short, &layers).is_err());
    }

    /// Without a kicad-cli to prove the board loads, nothing is written.
    #[tokio::test]
    async fn an_unchecked_stackup_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("t.kicad_pcb");
        std::fs::write(&board, BARE).unwrap();
        let ctx = ToolContext::new(Default::default(), std::sync::Arc::new(crate::router::ToolRouter::new()));
        let mut a = args(&board);
        a["dry_run"] = json!(false);
        let r = handle_set_board_stackup(&a, &ctx).await.unwrap();
        assert!(r.is_error, "{r:?}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BARE);
    }

    /// The whole tool against KiCad: dry run, write, KiCad's own load, undo point.
    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn kicad_loads_the_written_stackup() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("t.kicad_pcb");
        std::fs::write(&board, BARE).unwrap();
        let cli = crate::kicad_install::find_cli("").expect("installed kicad-cli");
        let config = crate::tools::ServerConfig { kicad_cli: cli.display().to_string(), ..Default::default() };
        let ctx = ToolContext::new(config, std::sync::Arc::new(crate::router::ToolRouter::new()));
        let mut a = args(&board);
        let r = handle_set_board_stackup(&a, &ctx).await.unwrap();
        assert!(!r.is_error, "{r:?}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), BARE, "a dry run writes nothing");
        a["dry_run"] = json!(false);
        let r = handle_set_board_stackup(&a, &ctx).await.unwrap();
        assert!(!r.is_error, "{r:?}");
        // KiCad re-saves the board with its own writer; the stack must survive.
        let run = std::process::Command::new(&cli).args(["pcb", "upgrade", "--force"]).arg(&board).output().unwrap();
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        let saved = std::fs::read_to_string(&board).unwrap();
        let request = request(BARE);
        assert!(read_back_matches(&saved, &request, 1.6062).unwrap(), "{saved}");
        assert!(saved.contains("7628 \\\"A\\\""), "the material name survives KiCad's writer");
    }
}
