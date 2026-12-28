//! `check_symbol_pins`: a library symbol's pins against a pin table and
//! against a footprint's pads.
//!
//! Both comparisons catch what ERC cannot: a pin read wrongly from a
//! datasheet is a valid symbol, and an underside pad the symbol leaves out is
//! simply never connected. Reads files only.

use super::library::{conflicting_pins, read_library_symbol_pins, resolve_footprint_path, SymbolPin};
use crate::mcp::protocol::CallToolResult;
use crate::tools::{invalid_arg, opt_str, require_str, ToolContext};
use konnect_sexp::parser::{parse_sexp, SexpNode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// One row of the caller's table.
#[derive(Debug)]
struct TableRow {
    number: String,
    name: Option<String>,
    pin_type: Option<String>,
}

/// Header names accepted for each column when the caller names none.
const NUMBER_HEADERS: &[&str] = &["number", "pin", "pin_number", "pin number", "ball", "pad"];
const NAME_HEADERS: &[&str] = &["name", "pin_name", "pin name", "signal", "ball name"];
const TYPE_HEADERS: &[&str] = &["type", "pin_type", "electrical_type"];

/// Names as a datasheet and a symbol both mean them: case, spaces and KiCad's
/// overbar markup (`~{RST}`) are not differences.
fn comparable_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace() && !"~{}".contains(*c))
        .collect::<String>()
        .to_uppercase()
}

fn rows_from_csv(text: &str, args: &Value) -> Result<Vec<TableRow>, CallToolResult> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let bad = |e: csv::Error| invalid_arg("pin_table", &format!("is not a readable CSV: {e}"));
    let headers = reader.headers().map_err(bad)?.clone();
    let column = |key: &str, defaults: &[&str]| -> Result<Option<usize>, CallToolResult> {
        match opt_str(args, key) {
            Some(wanted) => headers
                .iter()
                .position(|h| h.eq_ignore_ascii_case(wanted))
                .map(Some)
                .ok_or_else(|| {
                    let have = headers.iter().collect::<Vec<_>>().join(", ");
                    invalid_arg(key, &format!("no column '{wanted}'; the table has: {have}"))
                }),
            None => Ok(defaults
                .iter()
                .find_map(|d| headers.iter().position(|h| h.eq_ignore_ascii_case(d)))),
        }
    };
    let Some(number) = column("number_column", NUMBER_HEADERS)? else {
        let have = headers.iter().collect::<Vec<_>>().join(", ");
        return Err(invalid_arg(
            "number_column",
            &format!("name the pin-number column; the table has: {have}"),
        ));
    };
    let name = column("name_column", NAME_HEADERS)?;
    let pin_type = column("type_column", TYPE_HEADERS)?;

    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(bad)?;
        let cell = |i: Option<usize>| i.and_then(|i| record.get(i)).map(str::to_string);
        rows.push(TableRow {
            number: cell(Some(number)).unwrap_or_default(),
            name: cell(name),
            pin_type: cell(pin_type).filter(|t| !t.is_empty()),
        });
    }
    Ok(rows)
}

/// The symbol against the table. `matches` in the reply is this list being
/// clean, so everything that is not a match is in one of its parts.
fn compare_table(symbol: &BTreeMap<&str, &SymbolPin>, rows: &[TableRow]) -> (bool, Value) {
    let mut by_number: BTreeMap<&str, &TableRow> = BTreeMap::new();
    let (mut duplicates, mut unnumbered) = (Vec::new(), Vec::new());
    for (i, row) in rows.iter().enumerate() {
        if row.number.is_empty() {
            // Data rows are counted from 1, below the header line.
            unnumbered.push(json!({ "row": i + 1, "name": row.name }));
        } else if let Some(first) = by_number.get(row.number.as_str()) {
            duplicates.push(json!({ "number": row.number, "names": [first.name, row.name] }));
        } else {
            by_number.insert(&row.number, row);
        }
    }

    let (mut missing, mut wrong_name, mut wrong_type) = (Vec::new(), Vec::new(), Vec::new());
    let mut by_alternate = 0;
    for (number, row) in &by_number {
        let Some(pin) = symbol.get(number) else {
            missing.push(json!({ "number": number, "name": row.name }));
            continue;
        };
        if let Some(name) = &row.name {
            let (table, symbol) = (comparable_name(name), comparable_name(&pin.name));
            // One of the functions the symbol names together: "PA0/ADC1".
            if table != symbol && !table.is_empty() && symbol.split('/').any(|n| n == table) {
                by_alternate += 1;
            } else if table != symbol {
                wrong_name.push(json!({ "number": number, "table": name, "symbol": pin.name }));
            }
        }
        if let Some(table_type) = &row.pin_type {
            if !table_type.eq_ignore_ascii_case(&pin.pin_type) {
                wrong_type
                    .push(json!({ "number": number, "table": table_type, "symbol": pin.pin_type }));
            }
        }
    }
    let extra: Vec<Value> = symbol
        .values()
        .filter(|pin| !by_number.contains_key(pin.number.as_str()))
        .map(|pin| json!({ "number": pin.number, "name": pin.name }))
        .collect();

    let clean = [&duplicates, &unnumbered, &missing, &wrong_name, &wrong_type, &extra]
        .iter()
        .all(|list| list.is_empty());
    // A table with only numbers proves less than one with names: say which.
    let has = |f: fn(&TableRow) -> bool| rows.iter().any(f);
    let report = json!({
        "matches": clean,
        "table_rows": rows.len(),
        "names_compared": has(|r| r.name.is_some()),
        "types_compared": has(|r| r.pin_type.is_some()),
        "missing_from_symbol": missing,
        "extra_in_symbol": extra,
        "wrong_name": wrong_name,
        "matched_one_of_several_names": by_alternate,
        "wrong_type": wrong_type,
        "duplicate_table_rows": duplicates,
        "table_rows_without_number": unnumbered,
    });
    (clean, report)
}

/// The symbol against the footprint's pads. A pad without a number (a
/// mechanical hole, a paste aperture) has nothing to connect to, so it is
/// counted and not compared.
fn compare_pads(symbol: &BTreeMap<&str, &SymbolPin>, footprint: &SexpNode) -> (bool, Value) {
    let mut pads: BTreeMap<&str, usize> = BTreeMap::new();
    let mut unnumbered = 0;
    for pad in footprint.find_all("pad") {
        match pad.get(1).and_then(SexpNode::as_str) {
            Some(number) if !number.is_empty() => *pads.entry(number).or_default() += 1,
            _ => unnumbered += 1,
        }
    }
    let pads_without_pin: Vec<&&str> = pads.keys().filter(|n| !symbol.contains_key(**n)).collect();
    let pins_without_pad: Vec<Value> = symbol
        .values()
        .filter(|pin| !pads.contains_key(pin.number.as_str()))
        .map(|pin| json!({ "number": pin.number, "name": pin.name }))
        .collect();
    let clean = pads_without_pin.is_empty() && pins_without_pad.is_empty();
    let report = json!({
        "matches": clean,
        "pad_numbers": pads.len(),
        "unnumbered_pads": unnumbered,
        "pads_without_pin": pads_without_pin,
        "pins_without_pad": pins_without_pad,
    });
    (clean, report)
}

/// After footprints were given to placed symbols: where a symbol's pins and
/// its footprint's pads differ, and footprints that could not be compared.
/// `None` when every one agrees. The edit stands either way.
pub(crate) fn placed_footprint_warnings(schematic: &std::path::Path, references: &[String]) -> Option<Value> {
    use konnect_sexp::schematic::{extract_lib_pins, extract_symbol_instances, find_lib_symbol, read_schematic};
    let tree = match read_schematic(schematic) {
        Ok((_, tree)) => tree,
        Err(e) => return Some(json!([{ "not_compared": e.to_string() }])),
    };
    let instances = extract_symbol_instances(&tree);
    let lib_symbols = tree.find("lib_symbols").map(|n| n.find_all("symbol")).unwrap_or_default();
    let project_dir = super::library::project_root_for(schematic).ok().flatten();
    // Many parts share one symbol and footprint: read each pair once.
    let mut seen: BTreeMap<(String, String), Option<Value>> = BTreeMap::new();
    let mut warnings = Vec::new();
    for reference in references {
        let Some(instance) = instances.iter().find(|i| i.reference == *reference) else {
            warnings.push(json!({ "reference": reference, "not_compared": "no placed symbol has this reference" }));
            continue;
        };
        let footprint = instance.footprint.trim();
        if footprint.is_empty() {
            continue; // cleared: nothing to compare
        }
        let Some(symbol) = find_lib_symbol(&lib_symbols, instance) else {
            warnings.push(json!({ "reference": reference, "footprint": footprint, "not_compared": "its library symbol is not in the sheet" }));
            continue;
        };
        // Not the lib_id: a sheet can hold an edited copy of the symbol.
        let key = (instance.lib_symbol_name().to_string(), footprint.to_string());
        let found = seen.entry(key).or_insert_with(|| {
            let pins: Vec<SymbolPin> = extract_lib_pins(symbol)
                .into_iter()
                .map(|p| SymbolPin { number: p.number, name: p.name, pin_type: String::new() })
                .collect();
            let by_number = pins.iter().map(|p| (p.number.as_str(), p)).collect();
            let compared = resolve_footprint_path(footprint, project_dir.as_deref()).and_then(|path| {
                let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                parse_sexp(&text).map_err(|e| e.to_string())
            });
            match compared {
                Ok(tree) => {
                    let (clean, report) = compare_pads(&by_number, &tree);
                    (!clean).then(|| json!({
                        "pads_without_pin": report["pads_without_pin"],
                        "pins_without_pad": report["pins_without_pad"],
                    }))
                }
                Err(reason) => Some(json!({ "not_compared": reason })),
            }
        });
        if let Some(found) = found {
            let mut warning = found.clone();
            warning["reference"] = json!(reference);
            warning["footprint"] = json!(footprint);
            warnings.push(warning);
        }
    }
    (!warnings.is_empty()).then(|| json!(warnings))
}

pub(crate) async fn handle_check_symbol_pins(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let lib_id = match require_str(args, "lib_id") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let table = opt_str(args, "pin_table");
    let footprint = opt_str(args, "footprint");
    if table.is_none() && footprint.is_none() {
        return Ok(invalid_arg(
            "pin_table",
            "missing; give 'pin_table', 'footprint', or both",
        ));
    }
    let project_dir = opt_str(args, "project_dir")
        .map(PathBuf::from)
        .or_else(|| ctx.config.project_dir.clone());

    let pins = match read_library_symbol_pins(lib_id, project_dir.as_deref()).await? {
        Ok(pins) => pins,
        Err(e) => return Ok(e),
    };
    let symbol: BTreeMap<&str, &SymbolPin> = pins.iter().map(|p| (p.number.as_str(), p)).collect();

    // The map keeps one pin per number: what it hides must be said.
    let conflicts = conflicting_pins(&pins);
    let mut clean = conflicts.is_empty();
    let mut reply = json!({ "lib_id": lib_id, "symbol_pins": symbol.len(), "conflicting_pins": conflicts });
    if let Some(path) = table {
        let text = match tokio::fs::read_to_string(path).await {
            Ok(text) => text,
            Err(e) => return Ok(invalid_arg("pin_table", &format!("cannot read {path}: {e}"))),
        };
        let rows = match rows_from_csv(&text, args) {
            Ok(rows) => rows,
            Err(e) => return Ok(e),
        };
        let (ok, report) = compare_table(&symbol, &rows);
        clean &= ok;
        reply["pin_table"] = report;
    }
    if let Some(reference) = footprint {
        let path = match resolve_footprint_path(reference, project_dir.as_deref()) {
            Ok(path) => path,
            Err(e) => return Ok(invalid_arg("footprint", &e)),
        };
        let content = match tokio::fs::read_to_string(&path).await {
            Ok(content) => content,
            Err(e) => {
                let reason = format!("cannot read {}: {e}", path.display());
                return Ok(invalid_arg("footprint", &reason));
            }
        };
        let (ok, report) = compare_pads(&symbol, &parse_sexp(&content)?);
        clean &= ok;
        reply["footprint"] = report;
    }
    reply["matches"] = json!(clean);
    Ok(CallToolResult::json(&reply))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use std::sync::Arc;

    /// A project whose table names `Parts:CHIP`: pins 1 VIN, 2 ~{RST}, 3 GND.
    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let pin = |n: &str, name: &str, kind: &str| {
            format!("(pin {kind} line (at 0 0 0) (length 2.54) (name \"{name}\") (number \"{n}\"))")
        };
        std::fs::write(
            dir.path().join("Parts.kicad_sym"),
            format!(
                "(kicad_symbol_lib (version 20251024) (generator \"t\") (symbol \"CHIP\" (symbol \"CHIP_1_1\" {} {}) (symbol \"CHIP_2_1\" {})))",
                pin("1", "VIN", "power_in"),
                pin("2", "~{RST}", "input"),
                pin("3", "GND", "power_in")
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("sym-lib-table"),
            "(sym_lib_table (version 7) (lib (name \"Parts\")(type \"KiCad\")(uri \"${KIPRJMOD}/Parts.kicad_sym\")(options \"\")(descr \"\")))",
        )
        .unwrap();
        dir
    }

    async fn check(dir: &tempfile::TempDir, extra: Value) -> (bool, Value) {
        let mut args = json!({ "lib_id": "Parts:CHIP", "project_dir": dir.path() });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        let ctx = ToolContext::new(ServerConfig::default(), Arc::new(ToolRouter::new()));
        let result = handle_check_symbol_pins(&args, &ctx).await.unwrap();
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("text expected");
        };
        (result.is_error, serde_json::from_str(text).unwrap())
    }

    fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    }

    #[tokio::test]
    async fn a_table_that_agrees_matches_across_units_and_markup() {
        let dir = project();
        let table = write(&dir, "p.csv", "\u{feff}Pin,Name,Type\n1,vin,power_in\n2,RST,input\n3,GND,power_in\n");
        let (error, body) = check(&dir, json!({ "pin_table": table })).await;
        assert!(!error, "{body}");
        assert_eq!(body["matches"], true, "{body}");
        assert_eq!(body["symbol_pins"], 3);
        assert_eq!(body["pin_table"]["names_compared"], true);
        assert_eq!(body["pin_table"]["types_compared"], true);
    }

    #[test]
    fn a_pin_named_with_its_alternates_matches_any_one_of_them() {
        let pin = SymbolPin { number: "1".into(), name: "PA0/ADC1".into(), pin_type: String::new() };
        let symbol = BTreeMap::from([("1", &pin)]);
        let row = |name: &str| TableRow { number: "1".into(), name: Some(name.into()), pin_type: None };
        for (name, matches, alternates) in [("ADC1", true, 1), ("PA0/ADC1", true, 0), ("ADC", false, 0), ("", false, 0)] {
            let (clean, report) = compare_table(&symbol, &[row(name)]);
            assert_eq!((clean, &report["matched_one_of_several_names"]), (matches, &json!(alternates)), "{name}");
        }
    }

    #[tokio::test]
    async fn every_kind_of_difference_is_named() {
        let dir = project();
        let table = write(&dir, "p.csv", "ball,signal,type\n1,VOUT,power_out\n2,RST,\n2,NC,\n4,EN,\n,LOST,\n");
        let (_, body) = check(&dir, json!({ "pin_table": table })).await;
        let t = &body["pin_table"];
        assert_eq!(body["matches"], false);
        assert_eq!(t["wrong_name"], json!([{"number": "1", "table": "VOUT", "symbol": "VIN"}]));
        assert_eq!(t["wrong_type"], json!([{"number": "1", "table": "power_out", "symbol": "power_in"}]));
        assert_eq!(t["missing_from_symbol"], json!([{"number": "4", "name": "EN"}]));
        assert_eq!(t["extra_in_symbol"], json!([{"number": "3", "name": "GND"}]));
        assert_eq!(t["duplicate_table_rows"], json!([{"number": "2", "names": ["RST", "NC"]}]));
        assert_eq!(t["table_rows_without_number"], json!([{"row": 5, "name": "LOST"}]));
    }

    #[tokio::test]
    async fn an_underside_pad_the_symbol_leaves_out_is_reported() {
        let dir = project();
        let footprint = write(
            &dir,
            "F.kicad_mod",
            "(footprint \"F\" (pad \"1\" smd rect (at 0 0) (size 1 1)) (pad \"2\" smd rect (at 2 0) (size 1 1)) (pad \"33\" smd rect (at 1 1) (size 3 3)) (pad \"33\" smd rect (at 1 2) (size 1 1)) (pad \"\" np_thru_hole circle (at 5 5) (size 1 1)))",
        );
        let (_, body) = check(&dir, json!({ "footprint": footprint })).await;
        assert_eq!(body["matches"], false);
        assert_eq!(body["footprint"]["pads_without_pin"], json!(["33"]));
        assert_eq!(body["footprint"]["pins_without_pad"], json!([{"number": "3", "name": "GND"}]));
        assert_eq!(body["footprint"]["unnumbered_pads"], 1);
    }

    #[tokio::test]
    async fn what_cannot_be_compared_is_refused() {
        let dir = project();
        let table = write(&dir, "p.csv", "position,label\n1,VIN\n");
        for (extra, field) in [
            (json!({}), "pin_table"),
            (json!({ "pin_table": "/nonexistent.csv" }), "pin_table"),
            (json!({ "pin_table": table }), "number_column"),
            (json!({ "pin_table": table, "number_column": "position", "name_column": "nme" }), "name_column"),
            (json!({ "footprint": "Nowhere:F" }), "footprint"),
        ] {
            let (error, body) = check(&dir, extra.clone()).await;
            assert!(error, "{extra}");
            assert_eq!(body["error"]["field"], field, "{extra}: {body}");
        }
        let (_, body) = check(&dir, json!({ "pin_table": table, "number_column": "Position", "name_column": "label" })).await;
        assert_eq!(body["pin_table"]["missing_from_symbol"], json!([]));
        assert_eq!(body["pin_table"]["wrong_name"], json!([]));
    }

    #[tokio::test]
    async fn one_number_with_two_names_is_a_conflict_not_a_match() {
        let dir = project();
        let path = dir.path().join("Parts.kicad_sym");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("(number \"3\")", "(number \"1\")")).unwrap();
        let table = write(&dir, "p.csv", "number,name\n1,VIN\n2,RST\n");
        let (_, body) = check(&dir, json!({ "pin_table": table })).await;
        assert_eq!(body["matches"], false, "{body}");
        assert_eq!(body["conflicting_pins"][0]["number"], "1");
    }

    /// Two sheet-local forms of one library symbol are two symbols.
    #[test]
    fn an_edited_copy_of_a_symbol_is_compared_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let pads = write(&dir, "F.kicad_mod", "(footprint \"F\" (pad \"1\" smd rect (at 0 0) (size 1 1)))");
        let symbol = |name: &str, pins: &[&str]| -> String {
            let pins: String = pins.iter().map(|n| format!("(pin passive line (at 0 0 0) (length 2) (name \"P\") (number \"{n}\"))")).collect();
            format!("(symbol \"{name}\" (symbol \"{name}_1_1\" {pins}))")
        };
        let placed = |reference: &str, lib_name: &str| format!("(symbol {lib_name} (lib_id \"L:X\") (at 0 0 0) (unit 1) (property \"Reference\" \"{reference}\") (property \"Footprint\" \"{pads}\"))");
        let sheet = write(&dir, "s.kicad_sch", &format!(
            "(kicad_sch (version 20250114) (lib_symbols {} {}) {} {})",
            symbol("L:X", &["1"]), symbol("X_1", &["1", "2"]), placed("U1", ""), placed("U2", "(lib_name \"X_1\")")
        ));
        let warnings = placed_footprint_warnings(std::path::Path::new(&sheet), &["U1".into(), "U2".into(), "U3".into()]).unwrap();
        assert_eq!(warnings.as_array().unwrap().len(), 2, "{warnings}");
        assert_eq!(warnings[0]["pins_without_pad"][0]["number"], "2");
        assert!(warnings[1]["not_compared"].is_string());
    }

    /// Giving a placed symbol a footprint says at once which pads the symbol
    /// leaves out, through both editing tools; an agreeing one says nothing.
    #[tokio::test]
    async fn assigning_a_footprint_reports_pads_the_symbol_leaves_out() {
        let dir = project();
        let pads = |numbers: &[&str]| -> String {
            let pads: String = numbers.iter().map(|n| format!("(pad \"{n}\" smd rect (at 0 0) (size 1 1))")).collect();
            format!("(footprint \"F\" {pads})")
        };
        std::fs::create_dir(dir.path().join("F.pretty")).unwrap();
        write(&dir, "F.pretty/GOOD.kicad_mod", &pads(&["1", "2", "3"]));
        write(&dir, "F.pretty/EP.kicad_mod", &pads(&["1", "2", "3", "33"]));
        write(&dir, "fp-lib-table", "(fp_lib_table (version 7) (lib (name \"Foot\")(type \"KiCad\")(uri \"${KIPRJMOD}/F.pretty\")(options \"\")(descr \"\")))");
        write(&dir, "s.kicad_pro", "{}");
        let sheet = write(
            &dir,
            "s.kicad_sch",
            "(kicad_sch (version 20250114) (generator \"eeschema\") (generator_version \"9.0\") (uuid \"11111111-1111-4111-8111-111111111111\") (paper \"A4\") (lib_symbols) (sheet_instances (path \"/\" (page \"1\"))))",
        );
        let ctx = Arc::new(ToolContext::new(ServerConfig::default(), Arc::new(ToolRouter::new())));
        let call = |tool: &'static str, mut args: Value| {
            args["schematic"] = json!(sheet);
            let ctx = ctx.clone();
            async move {
                let tools = crate::tools::sch_batch::tools().into_iter().chain(crate::tools::sch_components::tools());
                let def = tools.into_iter().find(|t| t.name == tool).unwrap();
                let result = (def.handler)(&args, ctx).await.unwrap();
                let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
                    panic!("text expected");
                };
                assert!(!result.is_error, "{text}");
                serde_json::from_str::<Value>(text).unwrap()
            }
        };
        let expected = json!([{ "reference": "U1", "footprint": "Foot:EP", "pads_without_pin": ["33"], "pins_without_pad": [] }]);
        let placed = call("batch_place_components", json!({ "components": [{ "lib_id": "Parts:CHIP", "reference": "U1", "x": 100, "y": 100, "footprint": "Foot:EP" }] })).await;
        assert_eq!(placed["footprint_warnings"], expected, "{placed}");
        let edited = call("edit_schematic_component", json!({ "reference": "U1", "footprint": "Foot:GOOD" })).await;
        assert!(edited.get("footprint_warnings").is_none(), "{edited}");
        let edited = call("edit_schematic_component", json!({ "reference": "U1", "footprint": "Foot:EP" })).await;
        assert_eq!(edited["footprint_warnings"], expected);
        let batch = call("batch_edit_schematic_components", json!({ "edits": [{ "reference": "U1", "fields": { "Footprint": "Foot:NONE" } }] })).await;
        assert!(batch["footprint_warnings"][0]["not_compared"].is_string(), "{batch}");
    }
}
