//! Pass 31 (board-run fixes) through served `tools/call`: schema validation
//! and dispatch, not only the inner functions. Tests that need kicad-cli are
//! ignored by default: `cargo test -p konnect-core --lib -- --ignored pass31`.

use crate::mcp::handler::McpHandler;
use crate::tools::ServerConfig;
use serde_json::{json, Value};
use std::path::Path;

pub(crate) fn kicad_cli() -> String {
    std::env::var("KICAD_CLI").unwrap_or_else(|_| "kicad-cli".to_string())
}

pub(crate) async fn handler_with(cli: &str, ipc: &str) -> McpHandler {
    McpHandler::new(ServerConfig {
        kicad_cli: cli.to_string(),
        kicad_binary: String::new(),
        ipc_address: ipc.to_string(),
        project_dir: None,
        jlcpcb_db_path: None,
        auto_load_toolsets: true,
        eager_toolsets: true,
    })
    .await
    .expect("handler builds")
}

/// The tool result (`isError` and the parsed text body).
pub(crate) async fn call(handler: &McpHandler, name: &str, args: Value) -> (bool, Value) {
    let response = handler
        .handle_message(json!({"jsonrpc": "2.0", "id": 31, "method": "tools/call", "params": {"name": name, "arguments": args}}))
        .await
        .expect("a response");
    if let Some(error) = response.error {
        return (true, json!({ "rpc_error": error.message }));
    }
    let result = response.result.expect("a tool result");
    let text = result["content"][0]["text"].as_str().unwrap_or("").to_string();
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (result["isError"] == true, body)
}

fn project(dir: &Path) -> std::path::PathBuf {
    let pro = dir.join("p.kicad_pro");
    std::fs::write(&pro, "{\"board\": {\"design_settings\": {\"rules\": {}}}, \"net_settings\": {\"classes\": []}}\n").unwrap();
    pro
}

const NECK: &str = "(condition \"A.NetName == '/RP_1V1' && A.intersectsCourtyard('U4')\") (constraint track_width (min 0.15mm))";

mod fab_rules {
    use super::*;

    /// #6 and #10: vias get their own rules; custom cited rules are kept
    /// last, idempotent, kept by a call without them; KiCad's project lock
    /// no longer refuses the write (f443ecc refused it: "KiCad holds the project").
    #[tokio::test]
    async fn custom_rules_are_cited_kept_last_and_idempotent_with_kicad_open() {
        let dir = tempfile::tempdir().unwrap();
        let pro = project(dir.path());
        // KiCad holds the project: its lock is there.
        std::fs::write(dir.path().join("~p.kicad_pro.lck"), "{\"hostname\":\"h\",\"username\":\"kicad\"}").unwrap();
        let dru = dir.path().join("p.kicad_dru");
        std::fs::write(&dru, "(version 1)\n(rule \"build: user rule\"\n  (constraint clearance (min 0.3mm)))\n").unwrap();
        let handler = handler_with("", "").await;
        let args = json!({"project": pro, "dry_run": false, "custom_rules": [{"name": "RP_1V1 neck", "rule": NECK, "source": "RP2040 datasheet §2.9 (kicad docdb rp2040-datasheet)"}]});
        let (err, body) = call(&handler, "apply_fab_rules", args.clone()).await;
        assert!(!err, "the project lock no longer refuses: {body}");
        let text = std::fs::read_to_string(&dru).unwrap();
        assert!(text.contains("(rule \"fab: jlcpcb via hole to track\""), "{text}");
        assert!(text.contains("(rule \"build: user rule\""), "other rules are kept");
        let custom_at = text.find("# source: RP2040 datasheet").unwrap();
        assert!(text[custom_at..].starts_with("# source: RP2040 datasheet §2.9 (kicad docdb rp2040-datasheet)\n(rule \"custom: RP_1V1 neck\""), "{text}");
        assert!(text.rfind("(rule \"").unwrap() > custom_at, "{text}");
        assert!(text[..custom_at].rfind("(rule \"").is_some_and(|last| !text[last..custom_at].contains("custom:")), "the custom rule is last");
        assert_eq!(body["custom_rules"], json!(["custom: RP_1V1 neck"]));
        // Again: byte for byte the same file.
        let (err, _) = call(&handler, "apply_fab_rules", args).await;
        assert!(!err);
        assert_eq!(std::fs::read_to_string(&dru).unwrap(), text, "idempotent");
        // Without custom_rules: kept.
        let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "dry_run": false})).await;
        assert!(!err, "{body}");
        assert_eq!(std::fs::read_to_string(&dru).unwrap(), text, "a plain call keeps the custom rule");
        // apply_design_intent appends intent rules; the custom rule stays last.
        std::fs::write(dir.path().join("p.intent.json"), "{\"schema\": 1, \"nets\": {\"+5V\": {\"role\": \"power\", \"current_a\": 1.0}}}").unwrap();
        std::fs::remove_file(dir.path().join("~p.kicad_pro.lck")).unwrap();
        let (err, body) = call(&handler, "apply_design_intent", json!({"project": pro, "dry_run": false})).await;
        assert!(!err, "{body}");
        let after = std::fs::read_to_string(&dru).unwrap();
        assert!(after.contains("(rule \"intent: "), "{after}");
        assert!(after.find("(rule \"intent: ").unwrap() < after.find("# source: RP2040").unwrap(), "custom after intent: {after}");
        // replace_custom with none removes it, with its source line.
        let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "dry_run": false, "replace_custom": true})).await;
        assert!(!err, "{body}");
        let text = std::fs::read_to_string(&dru).unwrap();
        assert!(!text.contains("custom:") && !text.contains("# source: RP2040"), "{text}");
        assert_eq!(body["custom_rules_removed"], json!(["custom: RP_1V1 neck"]));
    }

    #[tokio::test]
    async fn malformed_custom_rules_are_refused_by_the_schema_or_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let pro = project(dir.path());
        let handler = handler_with("", "").await;
        // No source: the served schema refuses it.
        let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "custom_rules": [{"name": "x", "rule": NECK}]})).await;
        assert!(err, "{body}");
        for (rule, why) in [("(constraint track_width (min 0.1mm)", "unbalanced"), ("(width 0.2)", "not a rule form"), ("(condition \"A.Type == 'via'\")", "at least one")] {
            let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "custom_rules": [{"name": "x", "rule": rule, "source": "s"}]})).await;
            assert!(err, "{rule}: {body}");
            assert!(body.to_string().contains(why) || body.to_string().contains("does not parse"), "{rule}: {body}");
        }
        assert!(!dir.path().join("p.kicad_dru").exists(), "nothing written");
    }

    /// kicad-cli drops a whole rules file with one bad rule; the check
    /// refuses to write such a file.
    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn a_rule_kicad_would_drop_the_file_for_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let pro = project(dir.path());
        let handler = handler_with(&kicad_cli(), "").await;
        let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "dry_run": false, "custom_rules": [{"name": "typo", "rule": "(constraint hole_clerance (min 0.2mm))", "source": "s"}]})).await;
        assert!(err, "{body}");
        assert!(body.to_string().contains("sentinel"), "{body}");
        assert!(!dir.path().join("p.kicad_dru").exists());
        let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "dry_run": false, "custom_rules": [{"name": "neck", "rule": NECK, "source": "s"}]})).await;
        assert!(!err, "{body}");
        assert_eq!(body["kicad_accepts_rules"], true, "{body}");
    }
}

mod design_rules_live {
    use super::*;

    /// #10: with KiCad holding the board, set_design_rules still refuses the
    /// project file (RevertDocument does not reload it) but hands over ready
    /// apply_fab_rules args; following them writes the rule live.
    #[tokio::test]
    async fn the_refusal_names_the_live_rule_alternative_and_it_works() {
        let dir = tempfile::tempdir().unwrap();
        let pro = project(dir.path());
        let board = dir.path().join("p.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb (version 20260206) (generator \"pcbnew\"))\n").unwrap();
        std::fs::write(dir.path().join("~p.kicad_pcb.lck"), "{\"hostname\":\"h\",\"username\":\"kicad\"}").unwrap();
        std::fs::write(dir.path().join("~p.kicad_pro.lck"), "{\"hostname\":\"h\",\"username\":\"kicad\"}").unwrap();
        let handler = handler_with("", "").await;
        let (err, body) = call(&handler, "set_design_rules", json!({"board": board, "min_via_size": 0.45, "min_clearance": 0.1})).await;
        assert!(err, "{body}");
        assert!(body["why_not_live"].as_str().unwrap().contains("RevertDocument"), "{body}");
        assert_eq!(body["not_offered"][0]["argument"], "min_clearance");
        let action = &body["needs_action"][0];
        assert_eq!(action["tool"], "apply_fab_rules");
        assert_eq!(std::fs::read_to_string(&pro).unwrap().contains("min_via_diameter"), false, "the project file is untouched");
        let (err, done) = call(&handler, "apply_fab_rules", action["args"].clone()).await;
        assert!(!err, "{done}");
        let dru = std::fs::read_to_string(dir.path().join("p.kicad_dru")).unwrap();
        assert!(dru.contains("(rule \"board-min: board minimum via diameter\"\n  (condition \"A.Type == 'via'\") (constraint via_diameter (min 0.45mm)))"), "{dru}");
        // Kept first: before every fab rule (review H1).
        assert!(dru.find("board-min: board minimum via diameter").unwrap() < dru.find("(rule \"fab: ").unwrap(), "{dru}");
    }
}

mod freerouting_job {
    use super::*;

    /// #1/#18 through dispatch: the new route_specctra_dsn arguments are
    /// served and validated.
    #[tokio::test]
    async fn route_specctra_dsn_serves_the_neckdown_and_optimizer_arguments() {
        let handler = handler_with("", "").await;
        let listed = handler.handle_message(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})).await.unwrap().result.unwrap();
        let tool = listed["tools"].as_array().unwrap().iter().find(|t| t["name"] == "route_specctra_dsn").expect("served");
        let props = &tool["inputSchema"]["properties"];
        assert_eq!(props["freerouting_fanout"]["default"], false);
        assert_eq!(props["optimizer_improvement_threshold"]["default"], 0.001);
        let dir = tempfile::tempdir().unwrap();
        let (err, body) = call(&handler, "route_specctra_dsn", json!({"dsn_path": dir.path().join("a.dsn"), "ses_output_path": dir.path().join("a.ses"), "optimizer_improvement_threshold": 0.5})).await;
        assert!(err && body.to_string().contains("optimizer_improvement_threshold"), "{body}");
    }
}

mod routability_tiebreak {
    use super::*;

    fn part(reference: &str, x: f64, y: f64, n1: &str, n2: &str) -> String {
        format!(
            "(footprint \"R\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{reference}\") \
             (pad \"1\" smd rect (at -0.8 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"{n1}\")) \
             (pad \"2\" smd rect (at 0.8 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"{n2}\")))"
        )
    }

    /// #11 through dispatch on a saved board: tiebreak is set exactly when
    /// the recommendation is the tiebreak, with the same nets.
    #[tokio::test]
    async fn check_routability_serves_the_tiebreak_group() {
        let mut parts = String::new();
        for i in 0..4 {
            parts += &part(&format!("L{i}"), 5.0, 4.0 + 4.0 * i as f64, &format!("N{i}"), "X");
            parts += &part(&format!("R{i}"), 15.0, 16.0 - 4.0 * i as f64, &format!("N{i}"), "Y");
        }
        let text = format!("(kicad_pcb (version 20260206) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)) (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\")) {parts})");
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("t.kicad_pcb");
        std::fs::write(&board, text).unwrap();
        let handler = handler_with("", "").await;
        let (err, out) = call(&handler, "check_routability", json!({"board": board, "airwires": "mst"})).await;
        assert!(!err, "{out}");
        let recommendation = out["recommendation"].as_str().unwrap();
        assert_eq!(out["tiebreak"].is_null(), !recommendation.contains("tiebreaker"), "{out}");
        if !out["tiebreak"].is_null() {
            assert!(recommendation.contains(&serde_json::to_string(&out["tiebreak"]["nets"]).unwrap()));
        }
        assert_eq!(out["verdict"], "tight", "{recommendation}");
    }
}

mod export_own_job {
    use crate::tools::pcb_export::{manifest_with_dsn_hash, own_previous_job};

    /// #12: only a pair this tool wrote for this board, unchanged since, is
    /// its own job.
    #[test]
    fn only_an_unchanged_own_pair_counts_as_the_previous_job() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb)").unwrap();
        let canonical = board.canonicalize().unwrap();
        let (dsn, manifest) = (dir.path().join("job.dsn"), dir.path().join("job.dsn.konnect.json"));
        let m = manifest_with_dsn_hash(&format!("{{\"schema_version\": 2, \"board_path\": \"{}\"}}", canonical.display()), "(pcb job)");
        std::fs::write(&dsn, "(pcb job)").unwrap();
        std::fs::write(&manifest, &m).unwrap();
        assert!(own_previous_job(&dsn, &manifest, &board));
        // Another board's job.
        let other = dir.path().join("c.kicad_pcb");
        std::fs::write(&other, "(kicad_pcb)").unwrap();
        assert!(!own_previous_job(&dsn, &manifest, &other));
        // The DSN edited since.
        std::fs::write(&dsn, "(pcb job edited)").unwrap();
        assert!(!own_previous_job(&dsn, &manifest, &board));
        // A manifest from before Pass 31 (no hash).
        std::fs::write(&dsn, "(pcb job)").unwrap();
        std::fs::write(&manifest, format!("{{\"board_path\": \"{}\"}}", canonical.display())).unwrap();
        assert!(!own_previous_job(&dsn, &manifest, &board));
    }
}

mod pair_escape {
    use super::*;

    /// #17 through dispatch: check_design_intent on a saved board reports
    /// the pin escape and passes the pair.
    #[tokio::test]
    async fn check_design_intent_reports_the_escape() {
        let dir = tempfile::tempdir().unwrap();
        let pro = project(dir.path());
        std::fs::write(dir.path().join("p.intent.json"), r#"{"schema": 1, "nets": {"USB_D_P": {"role": "diff_pair", "pair": "USB_D_N", "impedance_ohm": 90}, "USB_D_N": {"role": "diff_pair", "pair": "USB_D_P", "impedance_ohm": 90}, "GND": {"role": "plane"}}}"#).unwrap();
        // The routed width from the design intent (0.2104 mm prepreg, er 4.4 by default).
        let handler = handler_with("", "").await;
        let (err, got) = call(&handler, "get_design_intent", json!({"project": pro})).await;
        assert!(!err, "{got}");
        let w = got["requirements"].as_array().and_then(|r| r.iter().find(|r| r["net"] == "USB_D_P")).and_then(|r| r["impedance_widths"][0]["opt_mm"].as_f64()).unwrap_or(0.3);
        let (pitch, gap) = (0.635, 0.15);
        let seg = |net: &str, a: (f64, f64), b: (f64, f64)| format!("(segment (start {} {}) (end {} {}) (width {w}) (layer \"F.Cu\") (net \"{net}\"))", a.0, a.1, b.0, b.1);
        let board = format!(
            r#"(kicad_pcb (version 20260206) (general (thickness 1.6)) (layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (6 "In2.Cu" signal) (2 "B.Cu" signal))
            (zone (net "GND") (layer "In1.Cu") (polygon (pts (xy 0 0) (xy 30 0) (xy 30 50) (xy 0 50)))
              (filled_polygon (layer "In1.Cu") (pts (xy 0 0) (xy 30 0) (xy 30 50) (xy 0 50))))
            (footprint "SSOP" (layer "F.Cu") (at 0 0) (property "Reference" "U3")
              (pad "4" smd rect (at 5 10) (size 1.5 0.35) (layers "F.Cu") (net "USB_D_P"))
              (pad "5" smd rect (at 5 10.635) (size 1.5 0.35) (layers "F.Cu") (net "USB_D_N"))
              (pad "6" smd rect (at 5 11.27) (size 1.5 0.35) (layers "F.Cu") (net "X")))
            {} {} {} {})"#,
            seg("USB_D_P", (5.0, 10.0), (14.0, 10.0)),
            seg("USB_D_N", (5.0, 10.0 + pitch), (6.26, 10.0 + pitch)),
            seg("USB_D_N", (6.26, 10.0 + pitch), (6.5, 10.0 + w + gap)),
            seg("USB_D_N", (6.5, 10.0 + w + gap), (14.0, 10.0 + w + gap)),
        );
        std::fs::write(dir.path().join("p.kicad_pcb"), board).unwrap();
        let (err, out) = call(&handler, "check_design_intent", json!({"project": pro})).await;
        assert!(!err, "{out}");
        let checks = out["checks"].as_array().expect("checks");
        let n = checks.iter().find(|c| c["kind"] == "impedance" && c["subject"] == "USB_D_N").expect("impedance check");
        assert!(n["measured"]["escape_mm"].as_f64().unwrap() > 1.2, "{n}");
        assert_eq!(n["status"], "pass", "{n}");
    }
}

/// A KiCad 10 board (nets by name) with R1 (A, B) at x 10 and R2 (A, C) at x 20.
pub(crate) fn two_part_board() -> String {
    let fp = |r: &str, x: f64, n1: &str, n2: &str| {
        let u = if r == "R1" { "1111" } else { "2222" };
        format!(
            "\t(footprint \"T:R\"\n\t\t(layer \"F.Cu\")\n\t\t(uuid \"{u}0000-0000-4000-8000-000000000000\")\n\t\t(at {x} 10)\n\t\t(property \"Reference\" \"{r}\" (at 0 -2 0) (layer \"F.Fab\") (uuid \"{u}0000-0000-4000-8000-000000000001\") (effects (font (size 1 1) (thickness 0.15))))\n\
             \t\t(pad \"1\" smd rect (at -0.8 0) (size 0.8 0.8) (layers \"F.Cu\" \"F.Mask\") (net \"{n1}\") (uuid \"{u}0000-0000-4000-8000-000000000002\"))\n\
             \t\t(pad \"2\" smd rect (at 0.8 0) (size 0.8 0.8) (layers \"F.Cu\" \"F.Mask\") (net \"{n2}\") (uuid \"{u}0000-0000-4000-8000-000000000003\"))\n\t)\n"
        )
    };
    format!(
        "(kicad_pcb\n\t(version 20260206)\n\t(generator \"pcbnew\")\n\t(generator_version \"10.0\")\n\t(general (thickness 1.6) (legacy_teardrops no))\n\t(paper \"A4\")\n\
         \t(layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user) (1 \"F.Mask\" user) (3 \"B.Mask\" user) (5 \"F.SilkS\" user \"F.Silkscreen\") (13 \"F.Fab\" user))\n\
         \t(setup (pad_to_mask_clearance 0))\n\t(gr_rect (start 0 0) (end 30 20) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\") (uuid \"33330000-0000-4000-8000-000000000000\"))\n{}{})\n",
        fp("R1", 10.0, "A", "B"),
        fp("R2", 20.0, "A", "C")
    )
}

mod route_path_offline {
    use super::*;

    fn route(board: &Path, points: Value, extra: Value) -> Value {
        let mut args = json!({"board": board, "paths": [{"layer": "F.Cu", "points": points}], "width": 0.2});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        args
    }

    #[test]
    fn routes_are_inserted_in_kicad_10_form_and_items_are_named() {
        let board = two_part_board();
        let routes = vec![crate::tools::pcb_routing::RoutedNet {
            net: "A \"q\"".into(),
            segments: vec![("F.Cu".into(), 0.2, (9.2, 10.0), (19.2, 10.0))],
            vias: vec![crate::tools::pcb_routing::RouteVia { x: 15.0, y: 12.0, size: 0.45, drill: 0.3, start: "F.Cu".into(), end: "B.Cu".into(), kind: None }],
            length: 10.0,
        }];
        let (text, ids) = crate::tools::pcb_routing::insert_routes(&board, &routes, true).unwrap();
        assert_eq!(ids.len(), 2);
        let tree = konnect_sexp::parse_sexp(&text).expect("parses");
        assert_eq!(tree.children().unwrap().iter().filter(|n| n.head() == Some("segment")).count(), 1);
        assert!(text.contains("\t(via\n\t\t(at 15 12)\n\t\t(size 0.45)\n\t\t(drill 0.3)\n\t\t(layers \"F.Cu\" \"B.Cu\")\n\t\t(locked yes)\n\t\t(net \"A \\\"q\\\"\")"), "{text}");
        assert!(text.trim_end().ends_with(')'));
    }

    /// #7 and #14 through dispatch with KiCad closed: a clash is refused with
    /// its position, layer and both items, nothing written; a clean route
    /// dry-runs, then is written to the file after a checkpoint; KiCad's lock
    /// refuses the write but not the dry run.
    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn route_path_works_on_the_saved_file_and_names_what_it_hits() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("t.kicad_pcb");
        let text = two_part_board();
        std::fs::write(&board, &text).unwrap();
        // An unreachable IPC address: KiCad is closed.
        let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass31.sock").await;
        // Straight from R1.1 to R2.1 across R1.2 (net B).
        let (err, body) = call(&handler, "route_path", route(&board, json!([{"ref": "R1", "pad": "1"}, {"ref": "R2", "pad": "1"}]), json!({}))).await;
        assert!(err, "{body}");
        let v = &body["violations"][0];
        assert_eq!(body["basis"], "saved_file", "{body}");
        assert!(v["at"]["x"].is_number() && v["layer"] == "F.Cu", "{v}");
        let pads: Vec<&str> = body["violations"].as_array().unwrap().iter().flat_map(|v| v["items"].as_array().unwrap().iter().filter_map(|i| i["pad"].as_str())).collect();
        assert!(pads.contains(&"R1.2"), "the B pad is named: {body}");
        assert!(body["message"].as_str().unwrap().contains("no undo entry"), "{body}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "nothing written");
        // Around it: a dry run passes and writes nothing.
        let around = json!([{"ref": "R1", "pad": "1"}, {"x": 9.2, "y": 12}, {"x": 19.2, "y": 12}, {"ref": "R2", "pad": "1"}]);
        let (err, dry) = call(&handler, "route_path", route(&board, around.clone(), json!({"dry_run": true}))).await;
        assert!(!err, "{dry}");
        assert_eq!((dry["would_commit"].clone(), dry["basis"].clone()), (json!(true), json!("saved_file")), "{dry}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
        // KiCad's lock: the write is refused, the dry run still works.
        let lock = dir.path().join("~t.kicad_pcb.lck");
        std::fs::write(&lock, "{\"hostname\":\"h\",\"username\":\"kicad\"}").unwrap();
        let (err, held) = call(&handler, "route_path", route(&board, around.clone(), json!({}))).await;
        assert!(err, "{held}");
        assert!(held["message"].as_str().unwrap().contains("lock"), "review L3: names the lock, not 'no IPC path': {held}");
        assert!(!held.to_string().contains("no IPC path"), "{held}");
        let (err, _) = call(&handler, "route_path", route(&board, around.clone(), json!({"dry_run": true}))).await;
        assert!(!err);
        std::fs::remove_file(&lock).unwrap();
        // Review M4: no unchecked write to the saved file.
        let (err, unchecked) = call(&handler, "route_path", route(&board, json!([{"ref": "R1", "pad": "1"}, {"ref": "R2", "pad": "1"}]), json!({"drc_gate": false}))).await;
        assert!(err && unchecked["error"]["field"] == "drc_gate", "{unchecked}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "nothing written");
        // Written, checkpointed, and a second DRC of the file is clean.
        let (err, done) = call(&handler, "route_path", route(&board, around, json!({}))).await;
        assert!(!err, "{done}");
        assert_eq!(done["basis"], "saved_file");
        let written = std::fs::read_to_string(&board).unwrap();
        assert_eq!(written.matches("(segment").count(), 3, "{written}");
        assert!(done["checkpoint_before"].is_string());
        // Review C-L5: the reply says the written fills are stale.
        assert_eq!(done["zones_stale"], true, "{done}");
        let report = crate::tools::cli::run_drc(&kicad_cli(), &board, false).await.unwrap();
        assert!(report.violations.iter().all(|v| v.severity != "error"), "{:?}", report.violations);
    }
}

/// Chained (#6 then #7, through dispatch, KiCad closed): a fan-out via
/// (0.45/0.3, unused inner pads removed) and a track of another net on In1
/// laid by route_path with 0.275 mm from track edge to hole (what a 0.2 mm
/// copper clearance gives a 0.45 mm via). With apply_fab_rules' via rules the
/// DRC trial accepts it; with f443ecc's rules (the PTH rule matched vias,
/// 0.33 mm) it is refused, and the refusal now says where and what.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn fab_via_rules_then_route_path_accept_the_fanout_via() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let y = 14.0 - (0.1 + 0.2 + 0.225);
    let text = two_part_board()
        .replace("(0 \"F.Cu\" signal) (2 \"B.Cu\" signal)", "(0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal)")
        .replace("\t(gr_rect", &format!("\t(via (at 15 {y}) (size 0.45) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (remove_unused_layers yes) (keep_end_layers yes) (net \"A\") (uuid \"44440000-0000-4000-8000-000000000000\"))\n\t(gr_rect"));
    std::fs::write(&board, &text).unwrap();
    std::fs::write(dir.path().join("t.kicad_pro"), "{\"board\": {\"design_settings\": {\"rules\": {\"min_via_diameter\": 0.4, \"min_hole_clearance\": 0.2}}}}\n").unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass31.sock").await;
    let (err, fab) = call(&handler, "apply_fab_rules", json!({"project": dir.path().join("t.kicad_pro"), "dry_run": false})).await;
    assert!(!err && fab["kicad_accepts_rules"] == true, "{fab}");
    // C from R2.2 down a via to In1, then along y 14 past the fan-out via.
    let args = json!({"board": board, "dry_run": true, "width": 0.2, "net": "C",
        "paths": [{"layer": "F.Cu", "points": [{"ref": "R2", "pad": "2"}, {"x": 20.8, "y": 14.0}]},
                  {"layer": "In1.Cu", "points": [{"x": 20.8, "y": 14.0}, {"x": 5.0, "y": 14.0}]}],
        "vias": [{"x": 20.8, "y": 14.0, "size": 0.45, "drill": 0.3}]});
    let (err, dry) = call(&handler, "route_path", args.clone()).await;
    assert!(!err, "the via rules accept a 0.275 mm hole gap: {dry}");
    assert_eq!(dry["would_commit"], true);
    // f443ecc's rule set: the PTH rule matched vias and refuses, with the place.
    let dru = dir.path().join("t.kicad_dru");
    let mut old = std::fs::read_to_string(&dru).unwrap().replace("A.Type == 'pad' && A.isPlated() && B.Type == 'track'", "A.isPlated() && B.Type == 'track'");
    let (start, end) = crate::tools::verification::named_rule_range(&old, "fab: jlcpcb via hole to track").unwrap();
    old.replace_range(start..end, "");
    std::fs::write(&dru, old).unwrap();
    let (err, refused) = call(&handler, "route_path", args).await;
    assert!(err, "{refused}");
    let v = refused["violations"].as_array().unwrap().iter().find(|v| v["rule"] == "hole_clearance").expect("hole_clearance");
    assert!(v["description"].as_str().unwrap().contains("track to PTH hole"), "{v}");
    assert!(v["items"].as_array().unwrap().iter().any(|i| i["kind"] == "via" && i["net"] == "A"), "{v}");
    assert_eq!(v["layer"], "In1.Cu", "{v}");
    assert!((v["at"]["x"].as_f64().unwrap() - 15.0).abs() < 1.0, "{v}");
}

/// #14 and #12 through dispatch, KiCad closed: export_specctra_dsn exports
/// the saved file with KiCad's exporter, marks the job, and a second export
/// replaces its own job; an edited DSN is not replaced.
#[tokio::test]
#[ignore = "needs kicad-cli and KiCad's Python"]
async fn export_specctra_dsn_works_offline_and_replaces_its_own_job() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, two_part_board()).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass31.sock").await;
    let dsn = dir.path().join("job.dsn");
    let args = json!({"board": board, "output": dsn});
    let (err, first) = call(&handler, "export_specctra_dsn", args.clone()).await;
    assert!(!err, "{first}");
    assert_eq!(first["basis"], "saved_file", "{first}");
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("job.dsn.konnect.json")).unwrap()).unwrap();
    assert_eq!(manifest["source_basis"], "saved_file");
    assert!(manifest["dsn_sha256"].is_string());
    let (err, second) = call(&handler, "export_specctra_dsn", args.clone()).await;
    assert!(!err, "{second}");
    assert_eq!(second["replaced_previous_job"], true, "{second}");
    std::fs::write(&dsn, "(pcb edited)").unwrap();
    let (err, third) = call(&handler, "export_specctra_dsn", args).await;
    assert!(err, "an edited job is not Konnect's to replace: {third}");
}

/// #18 through dispatch, KiCad closed: a jogged autoroute is tidied (dry run,
/// then written), locked copper is left alone, DRC stays clean.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn tidy_routes_straightens_unlocked_jogs_and_leaves_locked_copper() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let seg = |a: (f64, f64), b: (f64, f64), net: &str, locked: bool, n: usize| {
        format!("\t(segment (start {} {}) (end {} {}) (width 0.2) (layer \"F.Cu\"){} (net \"{net}\") (uuid \"5555{n:04}-0000-4000-8000-000000000000\"))\n", a.0, a.1, b.0, b.1, if locked { " (locked yes)" } else { "" })
    };
    // A: R1.1 (9.2, 10) down to y 12, a staircase, on to R2.1 (19.2, 10).
    let pts = [(9.2, 10.0), (9.2, 12.0), (13.0, 12.0), (13.0, 12.3), (13.3, 12.3), (13.3, 12.6), (18.0, 12.6), (19.2, 11.4), (19.2, 10.0)];
    let mut copper = String::new();
    for (k, w) in pts.windows(2).enumerate() {
        copper += &seg(w[0], w[1], "A", false, k);
    }
    // C, locked, with a jog of its own: R2.2 (20.8, 10) to (26, 10) via a step.
    let locked = [(20.8, 10.0), (23.0, 10.0), (23.0, 10.3), (23.3, 10.3), (23.3, 10.0), (26.0, 10.0)];
    for (k, w) in locked.windows(2).enumerate() {
        copper += &seg(w[0], w[1], "C", true, 100 + k);
    }
    let text = two_part_board().replace("\t(gr_rect", &format!("{copper}\t(gr_rect"));
    std::fs::write(&board, &text).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass31.sock").await;
    let (err, dry) = call(&handler, "tidy_routes", json!({"board": board})).await;
    assert!(!err, "{dry}");
    assert_eq!(dry["basis"], "saved_file");
    assert!(dry["edits"].as_array().unwrap().iter().all(|e| e["net"] == "A"), "locked C untouched: {dry}");
    assert!(!dry["edits"].as_array().unwrap().is_empty(), "{dry}");
    assert!(dry["skipped"].as_array().unwrap().iter().any(|s| s["net"] == "C" && s["why"].as_str().unwrap().contains("locked")), "{dry}");
    assert!(dry["quality_after"]["short_jogs"].as_u64() < dry["quality_before"]["short_jogs"].as_u64(), "{dry}");
    assert!(dry["length_change_mm"].as_f64().unwrap() <= 0.0);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text, "a dry run writes nothing");
    let (err, done) = call(&handler, "tidy_routes", json!({"board": board, "dry_run": false})).await;
    assert!(!err, "{done}");
    assert!(done["checkpoint_before"].is_string());
    // Review C-L5: the reply says the written fills are stale.
    assert_eq!(done["zones_stale"], true, "{done}");
    let report = crate::tools::cli::run_drc(&kicad_cli(), &board, false).await.unwrap();
    assert!(report.violations.iter().all(|v| v.severity != "error"), "{:?}", report.violations);
    let unconnected = report.unconnected_items.map(|u| u.len()).unwrap_or(99);
    let before = { let d = tempfile::tempdir().unwrap(); let p = d.path().join("b.kicad_pcb"); std::fs::write(&p, &text).unwrap(); crate::tools::cli::run_drc(&kicad_cli(), &p, false).await.unwrap().unconnected_items.map(|u| u.len()).unwrap_or(0) };
    assert_eq!(unconnected, before, "connectivity unchanged");
    let written = std::fs::read_to_string(&board).unwrap();
    assert!(written.contains("5555010"), "the locked C copper is still there");
}

/// #10: the live-board refusal is plain text; the alternative is attached.
#[test]
fn a_plain_text_refusal_gets_the_live_alternative_too() {
    let refusal = crate::mcp::protocol::CallToolResult::error("KiCAD currently holds this board open");
    let out = crate::tools::verification::live_rules_alternative(refusal, &json!({"min_trace_width": 0.1}), Path::new("/x/b.kicad_pcb"));
    assert!(out.is_error);
    let text = match &out.content[0] { crate::mcp::protocol::ToolContent::Text { text } => text.clone(), _ => unreachable!() };
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["message"], "KiCAD currently holds this board open");
    assert!(body["needs_action"][0]["args"]["board_minimums"][0]["rule"].as_str().unwrap().contains("track_width (min 0.1mm)"));
}

/// Review H1 (the reviewer's case): the minimums set_design_rules offers go
/// in as board minimums, kept first, so an intent width rule and the fab
/// floor still bind; the same rule as a catch-all custom rule is flagged.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn board_minimums_never_switch_off_intent_or_fab_width_rules() {
    let dir = tempfile::tempdir().unwrap();
    let pro = project(dir.path());
    let board = dir.path().join("p.kicad_pcb");
    let text = two_part_board().replace("\t(gr_rect", "\t(segment (start 5 15) (end 25 15) (width 0.13) (layer \"F.Cu\") (net \"+5V\") (uuid \"66660000-0000-4000-8000-000000000000\"))\n\t(segment (start 5 17) (end 25 17) (width 0.11) (layer \"F.Cu\") (net \"C\") (uuid \"66660000-0000-4000-8000-000000000001\"))\n\t(gr_rect");
    std::fs::write(&board, text).unwrap();
    std::fs::write(dir.path().join("p.intent.json"), r#"{"schema": 1, "nets": {"+5V": {"role": "power", "current_a": 1.0}}}"#).unwrap();
    let handler = handler_with(&kicad_cli(), "").await;
    let (err, body) = call(&handler, "apply_design_intent", json!({"project": pro, "dry_run": false})).await;
    assert!(!err, "{body}");
    // set_design_rules' offer, as board minimums.
    let min = json!([{"name": "board minimum track width", "rule": "(condition \"A.Type == 'track'\") (constraint track_width (min 0.1mm))", "source": "test"}]);
    let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "dry_run": false, "board_minimums": min})).await;
    assert!(!err && body["kicad_accepts_rules"] == true, "{body}");
    assert!(body["broad_custom_rules"].as_array().unwrap().is_empty());
    let found: Vec<String> = crate::tools::cli::run_drc(&kicad_cli(), &board, false).await.unwrap().violations.iter().map(|v| v.description.clone()).collect();
    assert!(found.iter().any(|d| d.contains("rule 'intent: width +5V'")), "the intent width still binds: {found:#?}");
    assert!(found.iter().any(|d| d.contains("rule 'fab: jlcpcb track width, outer'")), "the fab floor still binds for the 0.11 mm track: {found:#?}");
    // The same rule as a custom rule masks both, and is flagged.
    let (err, body) = call(&handler, "apply_fab_rules", json!({"project": pro, "dry_run": true, "custom_rules": [{"name": "catch-all width", "rule": "(condition \"A.Type == 'track'\") (constraint track_width (min 0.1mm))", "source": "test"}]})).await;
    assert!(!err, "{body}");
    assert_eq!(body["broad_custom_rules"][0]["rule"], "custom: catch-all width", "{body}");
    assert!(body["warning"].as_str().unwrap().contains("board_minimums"), "{body}");
}

/// Review L7: the default Freerouting job timeout ends inside Konnect's.
#[test]
fn the_default_job_timeout_leaves_room_for_the_result() {
    use crate::tools::integration::default_job_timeout;
    assert_eq!(default_job_timeout(900), 810);
    assert_eq!(default_job_timeout(300), 240);
    assert_eq!(default_job_timeout(1500), 1350);
    assert!(default_job_timeout(10) >= 1);
    // Pass 33 (P31 final check N3): short runs keep half their time.
    assert_eq!(default_job_timeout(60), 30);
    assert_eq!(default_job_timeout(61), 30);
    assert_eq!(default_job_timeout(100), 50);
    assert_eq!(default_job_timeout(119), 59);
    assert_eq!(default_job_timeout(120), 60);
}

/// Review L2 (KiCad's exporter needed): a re-export that fails puts the
/// earlier own job back; L1: the failure carries no saved-file note.
#[tokio::test]
#[ignore = "needs kicad-cli and KiCad's Python"]
async fn a_failed_re_export_keeps_the_earlier_job() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, two_part_board()).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass31.sock").await;
    let dsn = dir.path().join("job.dsn");
    let (err, _) = call(&handler, "export_specctra_dsn", json!({"board": board, "output": dsn})).await;
    assert!(!err);
    let before = std::fs::read_to_string(&dsn).unwrap();
    // Unlocked copper makes the whole-board export refuse.
    std::fs::write(&board, two_part_board().replace("\t(gr_rect", "\t(segment (start 9.2 10) (end 9.2 12) (width 0.2) (layer \"F.Cu\") (net \"A\") (uuid \"77770000-0000-4000-8000-000000000000\"))\n\t(gr_rect")).unwrap();
    let (err, body) = call(&handler, "export_specctra_dsn", json!({"board": board, "output": dsn})).await;
    assert!(err, "{body}");
    assert!(body.get("basis_note").is_none(), "L1: {body}");
    assert_eq!(std::fs::read_to_string(&dsn).unwrap(), before, "L2: the earlier job is back");
    assert!(dir.path().join("job.dsn.konnect.json").is_file());
    assert!(!dir.path().join("job.dsn.konnect-previous").exists());
}

/// #18 follow-ups through dispatch: a jog in locked copper is proposed
/// (checked, never written) with propose_locked; a write with it is refused.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn locked_jogs_are_proposed_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    let pts = [(20.8, 10.0), (23.0, 10.0), (23.0, 10.3), (23.3, 10.3), (23.3, 10.0), (26.0, 10.0)];
    let mut copper = String::new();
    for (k, w) in pts.windows(2).enumerate() {
        copper += &format!("\t(segment (start {} {}) (end {} {}) (width 0.2) (layer \"F.Cu\") (locked yes) (net \"C\") (uuid \"8888{k:04}-0000-4000-8000-000000000000\"))\n", w[0].0, w[0].1, w[1].0, w[1].1);
    }
    let text = two_part_board().replace("\t(gr_rect", &format!("{copper}\t(gr_rect"));
    std::fs::write(&board, &text).unwrap();
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass31.sock").await;
    let (err, dry) = call(&handler, "tidy_routes", json!({"board": board, "propose_locked": true})).await;
    assert!(!err, "{dry}");
    assert!(dry["edits"].as_array().unwrap().is_empty(), "{dry}");
    let p = &dry["locked_proposals"][0];
    assert_eq!(p["net"], "C", "{dry}");
    assert!(p["path"].as_array().unwrap().len() >= 1 && p["replaces_kiids"].as_array().unwrap().len() >= 2, "{p}");
    let (err, refused) = call(&handler, "tidy_routes", json!({"board": board, "propose_locked": true, "dry_run": false})).await;
    assert!(err && refused["error"]["field"] == "propose_locked", "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
}
