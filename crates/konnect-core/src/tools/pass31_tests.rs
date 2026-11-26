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
        assert!(dru.contains("(rule \"custom: board minimum via diameter\"\n  (condition \"A.Type == 'via'\") (constraint via_diameter (min 0.45mm)))"), "{dru}");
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
            (zone (net "GND") (layer "In1.Cu") (polygon (pts (xy 0 0) (xy 30 0) (xy 30 50) (xy 0 50))))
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
