use super::*;
use crate::router::ToolRouter;
use crate::tools::ServerConfig;
use std::sync::atomic::{AtomicUsize, Ordering};

const FIXTURE_STEP: &str = include_str!("../../tests/fixtures/model3d/sot3_fixture.step");
const FIXTURE_RECORD: &str = include_str!("../../tests/fixtures/model3d/easyeda_C999001.json");
const FIXTURE_UUID: &str = "0123456789abcdef0123456789abcdef";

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

fn body(r: &CallToolResult) -> Value {
    match r.content.first() {
        Some(ToolContent::Text { text }) => serde_json::from_str(text).unwrap_or_else(|_| json!({ "text": text })),
        other => panic!("expected text, got {other:?}"),
    }
}

/// A 3-pad footprint. `back`: stored as KiCad stores a flipped footprint
/// (local Y mirrored, B.* layers).
fn footprint(reference: &str, at: (f64, f64, f64), back: bool, four_pads: bool, model: Option<&str>) -> String {
    let (cu, fab, crt) = if back { ("B.Cu", "B.Fab", "B.CrtYd") } else { ("F.Cu", "F.Fab", "F.CrtYd") };
    let m = if back { -1.0 } else { 1.0 };
    let mut pads: Vec<(&str, f64, f64)> = vec![("1", -2.0, -0.95), ("2", -2.0, 0.95), ("3", 2.0, 0.0)];
    if four_pads {
        pads = vec![("1", -2.0, -1.5), ("2", -2.0, 1.5), ("3", 2.0, 1.5), ("4", 2.0, -1.5)];
    }
    let pads: String = pads
        .iter()
        .map(|(n, x, y)| format!("\t\t(pad \"{n}\" smd rect (at {x} {} {}) (size 1 0.8) (layers \"{cu}\" \"{}.Paste\" \"{}.Mask\") (net \"N{n}\"))\n", y * m, at.2, &cu[..1], &cu[..1]))
        .collect();
    let model = model
        .map(|p| format!("\t\t(model \"{p}\"\n\t\t\t(offset\n\t\t\t\t(xyz 0 0 0)\n\t\t\t)\n\t\t\t(scale\n\t\t\t\t(xyz 1 1 1)\n\t\t\t)\n\t\t\t(rotate\n\t\t\t\t(xyz 0 0 0)\n\t\t\t)\n\t\t)\n"))
        .unwrap_or_default();
    format!(
        "\t(footprint \"Test:SOT3\"\n\t\t(layer \"{cu}\")\n\t\t(uuid \"00000000-0000-0000-0000-00000000000{}\")\n\t\t(at {} {} {})\n\t\t(property \"Reference\" \"{reference}\" (at 0 -3 0) (layer \"{}.SilkS\"))\n\t\t(property \"LCSC\" \"C999001\" (at 0 0 0) (layer \"{fab}\") (hide yes))\n\t\t(fp_rect (start -1.5 -1.45) (end 1.5 1.45) (stroke (width 0.1) (type solid)) (fill no) (layer \"{fab}\"))\n\t\t(fp_rect (start -2.8 -1.9) (end 2.8 1.9) (stroke (width 0.05) (type solid)) (fill no) (layer \"{crt}\"))\n{pads}{model}\t)\n",
        reference.len(),
        at.0,
        at.1,
        at.2,
        &cu[..1]
    )
}

fn board_text(fps: &[String]) -> String {
    format!(
        "(kicad_pcb\n\t(version 20250114)\n\t(generator \"pcbnew\")\n\t(generator_version \"10.0\")\n\t(general\n\t\t(thickness 1.6)\n\t)\n\t(paper \"A4\")\n\t(layers\n\t\t(0 \"F.Cu\" signal)\n\t\t(2 \"B.Cu\" signal)\n\t\t(25 \"Edge.Cuts\" user)\n\t)\n\t(gr_rect (start 0 0) (end 60 30) (stroke (width 0.1) (type solid)) (fill no) (layer \"Edge.Cuts\"))\n{}\t(segment (start 10 10) (end 20 10) (width 0.2) (layer \"F.Cu\") (net \"N1\"))\n\t(via (at 20 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"N1\"))\n)\n",
        fps.concat()
    )
}

fn fixture_shape() -> Shape {
    step::read_shape(FIXTURE_STEP).expect("fixture parses")
}

fn fixed_http(extra: Vec<(String, std::result::Result<Vec<u8>, String>)>) -> (Http, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let mut map: HashMap<String, std::result::Result<Vec<u8>, String>> = HashMap::new();
    map.insert(easyeda::component_url("C999001"), Ok(FIXTURE_RECORD.as_bytes().to_vec()));
    map.insert(easyeda::step_url(FIXTURE_UUID), Ok(FIXTURE_STEP.as_bytes().to_vec()));
    for (k, v) in extra {
        map.insert(k, v);
    }
    (Http::Fixed(map, count.clone()), count)
}

/// A board folder with the fixture copied in as a "stand-in" at zero placement.
fn project(fps: &[String]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("t.kicad_pcb");
    std::fs::write(&board, board_text(fps)).unwrap();
    std::fs::write(dir.path().join("standin.step"), FIXTURE_STEP).unwrap();
    (dir, board)
}

fn geometry_of(text: &str, reference: &str) -> FootprintInfo {
    let tree = konnect_sexp::parse_sexp(text).unwrap();
    read_footprints(&tree).into_iter().find(|f| f.reference == reference).unwrap()
}

#[test]
fn solver_finds_the_fixture_rotation_and_offset_on_both_sides() {
    let text = board_text(&[footprint("U1", (20.0, 15.0, 0.0), false, false, None), footprint("U2", (40.0, 15.0, 90.0), true, false, None)]);
    let shape = fixture_shape();
    for r in ["U1", "U2"] {
        let fp = geometry_of(&text, r);
        let s = fit::solve(&shape, &fp.geometry, None, None);
        assert_eq!(s.best.rotation_z, 90.0, "{r}");
        let o = s.best.placement.offset;
        assert!((o[0] - 0.5).abs() < 1e-6 && (o[1] - 0.25).abs() < 1e-6 && o[2].abs() < 1e-6, "{r}: {o:?}");
        assert!(s.best.report.pass(), "{r}: {:?}", s.best.report.reasons);
        assert_eq!(s.best.report.matched.len(), 3);
        assert!(s.best.report.max_residual().unwrap() < 1e-6);
        assert!(s.ambiguous_rotations.is_empty(), "three pads leave one rotation");
        // The model's extent: the leads pass the fab body by 0.8 mm in x
        // (as on any gull-wing part); in y the body equals the fab outline.
        let f = s.best.report.vs_fab.unwrap();
        assert!((f.x_min - 0.8).abs() < 1e-6 && (f.x_max - 0.8).abs() < 1e-6 && f.y_min.abs() < 1e-6 && f.y_max.abs() < 1e-6, "{f:?}");
        let c = s.best.report.vs_courtyard.unwrap();
        assert!((c.x_min + 0.5).abs() < 1e-6 && (c.y_min + 0.45).abs() < 1e-6, "{c:?}");
    }
}

#[test]
fn zero_placement_fails_with_unmatched_pads_and_rows_sort_worst_first() {
    let (dir, board) = project(&[
        footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step")),
        footprint("U2", (40.0, 15.0, 0.0), false, false, None),
        footprint("U3", (50.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/missing.step")),
    ]);
    let text = std::fs::read_to_string(&board).unwrap();
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    let order: Vec<(&str, &str)> = rows.iter().map(|r| (r.reference.as_str(), r.verdict.name())).collect();
    assert_eq!(order, vec![("U3", "missing"), ("U1", "fail"), ("U2", "no_model")]);
    let u1 = &rows[1].json;
    assert_eq!(u1["truthful"], false);
    assert!(!u1["pins"]["unmatched_pads"].as_array().unwrap().is_empty(), "{u1}");
    assert_eq!(u1["source"]["kind"], "undeclared", "inside the board folder, no sidecar: not declared (M2)");
    assert_eq!(u1["next_step"]["tool"], "fetch_lcsc_model");
}

#[test]
fn sidecars_declare_the_source_and_a_stand_in_is_never_truthful() {
    let (dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step"))]);
    // Put the model where it fits, then declare it a stand-in.
    let text = std::fs::read_to_string(&board).unwrap();
    let p = Placement { offset: [0.5, 0.25, 0.0], rotation_deg: [0.0, 0.0, 90.0], scale: [1.0; 3] };
    let fitted = edit_model_in_text(&text, "U1", 0, "${KIPRJMOD}/standin.step", &p).unwrap();
    let model = dir.path().join("standin.step");
    let sha = sha256_file(&model).unwrap();
    std::fs::write(sidecar_path(&model), json!({"schema": SIDECAR_SCHEMA, "source": "stand_in", "stand_in_for": "the real part", "sha256": sha}).to_string()).unwrap();
    let tree = konnect_sexp::parse_sexp(&fitted).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    assert_eq!(rows[0].verdict, Verdict::StandIn);
    assert!(!rows[0].truthful);
    assert_eq!(rows[0].json["source"]["sha256_matches"], true);
    // A sidecar whose sha256 no longer matches no longer declares (L2).
    std::fs::write(sidecar_path(&model), json!({"schema": SIDECAR_SCHEMA, "source": "fetched", "sha256": "00"}).to_string()).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    assert_eq!(rows[0].verdict, Verdict::Undeclared);
    assert!(!rows[0].truthful);
    let src = &rows[0].json["source"];
    assert_eq!((src["kind"].as_str(), src["claimed"].as_str(), src["stale_provenance"].as_bool(), src["sha256_matches"].as_bool()), (Some("undeclared"), Some("fetched"), Some(true), Some(false)));
    // A declared project model with a matching sha256 is truthful; with no
    // sidecar at all the same fit is undeclared (M2).
    std::fs::write(sidecar_path(&model), json!({"schema": SIDECAR_SCHEMA, "source": "project", "sha256": sha}).to_string()).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    assert_eq!((rows[0].verdict, rows[0].truthful), (Verdict::Pass, true));
    std::fs::remove_file(sidecar_path(&model)).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    assert_eq!((rows[0].verdict, rows[0].truthful), (Verdict::Undeclared, false));
    let s = summary_json(&rows);
    assert_eq!((s["undeclared"].as_u64(), s["all_models_truthful"].as_bool()), (Some(1), Some(false)));
    assert_eq!(s["by_verdict"]["undeclared"], json!(["U1"]));
    assert!(s["headline"].as_str().unwrap().contains("1 undeclared"), "{s}");
    // An invalid source names the problem.
    std::fs::write(sidecar_path(&model), json!({"source": "vendor"}).to_string()).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    assert_eq!(rows[0].verdict, Verdict::Undeclared);
    assert!(rows[0].json["source"]["sidecar_error"].as_str().unwrap().contains("vendor"));
}

#[test]
fn model_paths_resolve_like_kicad() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.step"), FIXTURE_STEP).unwrap();
    std::fs::write(dir.path().join("b.wrl"), "#VRML V2.0 utf8\n").unwrap();
    std::fs::write(dir.path().join("b.step"), FIXTURE_STEP).unwrap();
    std::fs::write(dir.path().join("c.wrl"), "#VRML V2.0 utf8\n").unwrap();
    let none = BTreeMap::new();
    let r = resolve_model("${KIPRJMOD}/a.step", dir.path(), &none);
    assert_eq!(r.path.as_deref(), Some(dir.path().join("a.step").as_path()));
    let vars: BTreeMap<String, String> = [("MY_3D".to_string(), dir.path().to_string_lossy().into_owned())].into();
    assert!(resolve_model("${MY_3D}/a.step", Path::new("/nowhere"), &vars).path.is_some());
    let r = resolve_model("${KONNECT_TEST_UNSET_VAR}/a.step", dir.path(), &none);
    assert!(r.path.is_none() && r.via.contains("model_vars"), "{}", r.via);
    let r = resolve_model("b.wrl", dir.path(), &none);
    assert_eq!(r.geometry.as_deref(), Some(dir.path().join("b.step").as_path()), "a .wrl is read through its .step");
    let r = resolve_model("c.wrl", dir.path(), &none);
    assert!(r.path.is_some() && r.geometry.is_none());
}

#[test]
fn model_entries_are_replaced_appended_and_hidden_in_text() {
    let text = board_text(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("old.step")), footprint("U2", (40.0, 15.0, 0.0), false, false, None)]);
    let p = Placement { offset: [0.5, -0.25, 0.1], rotation_deg: [0.0, 0.0, 270.0], scale: [1.0; 3] };
    let t = edit_model_in_text(&text, "U1", 0, "${KIPRJMOD}/new.step", &p).unwrap();
    let u1 = geometry_of(&t, "U1");
    assert_eq!(u1.models.len(), 1);
    assert_eq!(u1.models[0].path, "${KIPRJMOD}/new.step");
    assert_eq!(u1.models[0].placement.offset, [0.5, -0.25, 0.1]);
    assert_eq!(u1.models[0].placement.rotation_deg, [0.0, 0.0, 270.0]);
    let t = edit_model_in_text(&t, "U2", 0, "x.step", &p).unwrap();
    assert_eq!(geometry_of(&t, "U2").models.len(), 1, "appended");
    assert!(edit_model_in_text(&t, "U2", 3, "x.step", &p).is_err());
    assert!(edit_model_in_text(&t, "U9", 0, "x.step", &p).is_err());
    let h = hide_models_in_text(&t, &[("U1".into(), 0)]).unwrap();
    assert!(geometry_of(&h, "U1").models[0].hidden);
    assert!(!geometry_of(&h, "U2").models[0].hidden);
    // Only those two models changed.
    assert_eq!(h.len(), t.len() + " (hide yes)".len());
}

/// The chained test of the brief: fit fails on the stand-in → fetch →
/// offset → apply → fit passes → overlay shows no red; a second fetch
/// downloads nothing and changes nothing.
#[tokio::test]
async fn chained_fetch_apply_converges_and_a_second_fetch_is_a_no_op() {
    let (dir, board) = project(&[
        footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step")),
        footprint("U2", (40.0, 15.0, 90.0), true, false, None),
    ]);
    let ctx = test_ctx();
    let check = |refs: &'static [&'static str]| {
        let board = board.clone();
        let ctx = &ctx;
        async move {
            let r = handle_check_model_fit(&json!({"board": board, "references": refs, "board_source": "saved", "detail": "full"}), ctx).await.unwrap();
            assert!(!r.is_error, "{:?}", body(&r));
            body(&r)
        }
    };
    let before = check(&["U1"]).await;
    assert_eq!(before["rows"][0]["verdict"], "fail", "{before}");
    let overlay_of = |text: &str| -> String {
        let tree = konnect_sexp::parse_sexp(text).unwrap();
        let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
        let verdicts: HashMap<String, Verdict> = rows.iter().map(|r| (r.reference.clone(), r.verdict)).collect();
        let opts = crate::tools::board_overlay::Options { courtyard: true, fab: true, edge: true, labels: true, model_fit: true, ..Default::default() };
        crate::tools::board_overlay::build(&tree, (0.0, 0.0), (0.0, 0.0, 60.0, 30.0), 20.0, &opts, &verdicts).0
    };
    assert!(overlay_of(&std::fs::read_to_string(&board).unwrap()).contains("#ff3030"), "red courtyard before");

    let (http, downloads) = fixed_http(vec![]);
    // Dry run: the board does not change.
    let original = std::fs::read_to_string(&board).unwrap();
    let r = fetch_with(&json!({"board": board, "reference": "U1"}), &ctx, &http).await.unwrap();
    let b = body(&r);
    assert!(!r.is_error, "{b}");
    assert_eq!(b["status"], "dry_run");
    assert_eq!(b["would_apply"], true);
    assert_eq!(b["solution"]["rotation_z"], 90.0);
    assert_eq!(b["orientation_hint"]["kicad_rotation_z"], 90.0, "EasyEDA's c_rotation 270 on an unturned footprint");
    assert_eq!(b["model"]["path_written"], "${KIPRJMOD}/3dmodels/lcsc/C999001.step");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), original);
    assert_eq!(downloads.load(Ordering::SeqCst), 2);
    let side: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("3dmodels/lcsc/C999001.step.provenance.json")).unwrap()).unwrap();
    assert_eq!(side["source"], "fetched");
    assert_eq!(side["lcsc"], "C999001");
    assert_eq!(side["easyeda_uuid"], FIXTURE_UUID);
    assert_eq!(side["sha256"], sha256_hex(FIXTURE_STEP.as_bytes()));
    assert!(side["step_url"].as_str().unwrap().ends_with(FIXTURE_UUID));
    assert!(side["fetched_at"].as_str().unwrap().ends_with('Z'));

    // Apply (no KiCad: the saved file).
    let r = fetch_with(&json!({"board": board, "reference": "U1", "apply": "apply"}), &ctx, &http).await.unwrap();
    let b = body(&r);
    assert!(!r.is_error, "{b}");
    assert_eq!(b["status"], "applied");
    assert!(b["method"].as_str().unwrap().starts_with("file"));
    assert_eq!(b["after"]["verdict"], "pass");
    assert_eq!(downloads.load(Ordering::SeqCst), 2, "the cached copy was used");
    let after = check(&["U1"]).await;
    assert_eq!(after["rows"][0]["verdict"], "pass", "{after}");
    assert_eq!(after["rows"][0]["truthful"], true);
    assert_eq!(after["rows"][0]["source"]["kind"], "fetched");
    assert!(!overlay_of(&std::fs::read_to_string(&board).unwrap()).contains("#ff3030"), "no red courtyard after");

    // A back-side footprint without a model gets one appended.
    let r = fetch_with(&json!({"board": board, "reference": "U2", "apply": "apply"}), &ctx, &http).await.unwrap();
    let b = body(&r);
    assert_eq!(b["status"], "applied", "{b}");
    assert_eq!(b["solution"]["rotation_z"], 90.0, "the flip needs no other rotation");

    // Second fetch: no download, no change.
    let text = std::fs::read_to_string(&board).unwrap();
    let r = fetch_with(&json!({"board": board, "reference": "U1", "apply": "apply"}), &ctx, &http).await.unwrap();
    let b = body(&r);
    assert_eq!(b["status"], "unchanged", "{b}");
    assert_eq!(b["model"]["cached"], true);
    assert_eq!(downloads.load(Ordering::SeqCst), 2);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
    // refresh downloads again; identical bytes change nothing either.
    let r = fetch_with(&json!({"board": board, "reference": "U1", "apply": "apply", "refresh": true}), &ctx, &http).await.unwrap();
    assert_eq!(body(&r)["status"], "unchanged");
    assert_eq!(downloads.load(Ordering::SeqCst), 4);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
    // A tampered cache is not trusted: it is fetched again.
    std::fs::write(dir.path().join("3dmodels/lcsc/C999001.step"), "ISO-10303-21;\nDATA;\nENDSEC;\n").unwrap();
    let r = fetch_with(&json!({"board": board, "reference": "U1"}), &ctx, &http).await.unwrap();
    assert_eq!(body(&r)["model"]["cached"], false);
    assert_eq!(downloads.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn fetch_refuses_clearly() {
    let (dir, board) = project(&[
        footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step")),
        footprint("U3", (40.0, 15.0, 0.0), false, true, Some("${KIPRJMOD}/standin.step")),
    ]);
    let ctx = test_ctx();
    let mut no_model: Value = serde_json::from_str(FIXTURE_RECORD).unwrap();
    no_model["result"]["lcsc"]["number"] = json!("C999002");
    let shapes = no_model["result"]["packageDetail"]["dataStr"]["shape"].as_array_mut().unwrap();
    shapes.retain(|s| !s.as_str().unwrap().starts_with("SVGNODE"));
    let (http, _) = fixed_http(vec![
        (easyeda::component_url("C999002"), Ok(no_model.to_string().into_bytes())),
        (easyeda::component_url("C999004"), Ok(b"<html>busy</html>".to_vec())),
    ]);
    let original = std::fs::read_to_string(&board).unwrap();
    let kind = |r: &CallToolResult| body(r)["error"]["kind"].as_str().unwrap_or_default().to_string();

    let r = fetch_with(&json!({"board": board, "reference": "U1", "lcsc": "C999002", "apply": "apply"}), &ctx, &http).await.unwrap();
    assert!(r.is_error);
    assert_eq!(kind(&r), "no_model", "{:?}", body(&r));
    let r = fetch_with(&json!({"board": board, "reference": "U1", "lcsc": "C999003", "apply": "apply"}), &ctx, &http).await.unwrap();
    assert_eq!(kind(&r), "network_error", "{:?}", body(&r));
    let r = fetch_with(&json!({"board": board, "reference": "U1", "lcsc": "C999004"}), &ctx, &http).await.unwrap();
    assert_eq!(kind(&r), "bad_response");
    // The 3-lead model cannot cover the 4-pad footprint: apply is refused.
    let r = fetch_with(&json!({"board": board, "reference": "U3", "apply": "apply"}), &ctx, &http).await.unwrap();
    assert!(r.is_error);
    assert_eq!(kind(&r), "fit_failed", "{:?}", body(&r));
    assert_eq!(body(&r)["fit_passes"], false);
    // Dry run of the same says what would happen, without an error.
    let r = fetch_with(&json!({"board": board, "reference": "U3"}), &ctx, &http).await.unwrap();
    assert!(!r.is_error);
    assert_eq!(body(&r)["would_apply"], false);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), original, "no refusal touched the board");
    // Never into a 3D library.
    let lib = dir.path().join("lib3d");
    std::fs::create_dir_all(&lib).unwrap();
    let r = fetch_with(
        &json!({"board": board, "reference": "U1", "models_dir": lib.join("x"), "model_vars": {"KICAD10_3DMODEL_DIR": lib}}),
        &ctx,
        &http,
    )
    .await
    .unwrap();
    assert!(r.is_error && body(&r).to_string().contains("library"), "{:?}", body(&r));
    let r = fetch_with(&json!({"board": board, "reference": "U1", "lcsc": "C12/../x"}), &ctx, &http).await.unwrap();
    assert!(r.is_error);
    let r = fetch_with(&json!({"board": board, "reference": "U9"}), &ctx, &http).await.unwrap();
    assert!(r.is_error);
}

/// The known answer from libs/3dmodels/README.md: LCSC C12074's STEP sits on
/// KiCad's RJ45_Hanrun_HR911105A_Horizontal with offset (4.445, -6.555, 0),
/// all 8 signal pins on their pads. Uses the files on this machine; skipped
/// where they are absent (the STEP is 1.1 MB, not checked in).
#[test]
fn hr911105a_known_answer() {
    let step_path = std::env::var("KONNECT_HR911105A_STEP")
        .unwrap_or_else(|_| "/home/ubuntu/Projects/kicad/libs/3dmodels/Connector_RJ.3dshapes/RJ45_Hanrun_HR911105A_Horizontal.step".into());
    let fp_path = std::env::var("KONNECT_HR911105A_FP").unwrap_or_else(|_| "/usr/share/kicad/footprints/Connector_RJ.pretty/RJ45_Hanrun_HR911105A_Horizontal.kicad_mod".into());
    let (Ok(step_text), Ok(fp_text)) = (std::fs::read(&step_path), std::fs::read_to_string(&fp_path)) else {
        eprintln!("skipped: {step_path} or {fp_path} absent");
        return;
    };
    let shape = step::read_shape(&String::from_utf8_lossy(&step_text)).unwrap();
    // A library footprint is a board footprint at (0, 0) on F.Cu.
    let mut tree = konnect_sexp::parse_sexp(&fp_text).unwrap();
    if tree.find("at").is_none() {
        let text = fp_text.replacen("(layer \"F.Cu\")", "(layer \"F.Cu\") (at 0 0 0) (property \"Reference\" \"J2\")", 1);
        tree = konnect_sexp::parse_sexp(&text).unwrap();
    }
    let fp = read_footprint(&tree).expect("footprint");
    let s = fit::solve(&shape, &fp.geometry, Some(0.0), None);
    assert_eq!(s.best.rotation_z, 0.0);
    let o = s.best.placement.offset;
    assert!((o[0] - 4.445).abs() < 0.01 && (o[1] + 6.555).abs() < 0.01 && o[2].abs() < 1e-6, "{o:?}");
    assert!(s.best.report.pass(), "{:?}", s.best.report.reasons);
    for pin in 1..=8 {
        let m = s.best.report.matched.iter().find(|m| m.pad == pin.to_string()).unwrap_or_else(|| panic!("pin {pin} unmatched"));
        assert!(m.residual_mm < 0.02, "pin {pin}: {}", m.residual_mm);
    }
    // The README's hand-found placement passes as written.
    let p = Placement { offset: [4.445, -6.555, 0.0], rotation_deg: [0.0; 3], scale: [1.0; 3] };
    let r = fit::evaluate(&shape.transformed(&p.xform()), &fp.geometry);
    assert!(r.pass() && r.max_residual().unwrap() < 0.02, "{:?} {:?}", r.reasons, r.max_residual());
    // And the model at zero offset (KiCad's default) does not.
    assert!(!fit::evaluate(&shape, &fp.geometry).pass());
}

/// Live network: `KONNECT_NET_TESTS=1 cargo test -p konnect-core lcsc_network -- --ignored`.
#[tokio::test]
#[ignore]
async fn lcsc_network_fetch_and_cache() {
    if std::env::var("KONNECT_NET_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set KONNECT_NET_TESTS=1");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let f = match fetch_into(&Http::Real, "C621425", dir.path(), false).await {
        Ok(f) => f,
        Err(r) => panic!("{:?}", body(&r)),
    };
    assert!(!f.cached);
    assert_eq!(f.component.model_uuid, "3654f3e3e10f4db0800aff4bd5674e66");
    assert_eq!(f.sidecar["sha256"].as_str().unwrap(), sha256_file(&f.file).unwrap());
    let again = fetch_into(&Http::Real, "C621425", dir.path(), false).await.unwrap_or_else(|_| panic!("cached"));
    assert!(again.cached && again.downloads == 0);
}

#[test]
fn outline_and_seat_rules_each_fail_alone() {
    let text = board_text(&[footprint("U1", (20.0, 15.0, 0.0), false, false, None)]);
    let fp = geometry_of(&text, "U1").geometry;
    let shape = fixture_shape();
    let good = Placement { offset: [0.5, 0.25, 0.0], rotation_deg: [0.0, 0.0, 90.0], scale: [1.0; 3] };
    let eval = |g: &FootprintGeometry, p: &Placement| fit::evaluate(&shape.transformed(&p.xform()), g);
    assert!(eval(&fp, &good).pass());
    // Courtyard 0.1 mm too small on +x: fails (tolerance 0.05).
    let mut g = fp.clone();
    g.courtyard = Some(Rect { x0: -2.8, y0: -1.9, x1: 2.2, y1: 1.9 });
    let r = eval(&g, &good);
    assert!(!r.pass() && r.reasons.iter().any(|s| s.contains("courtyard")), "{:?}", r.reasons);
    // 0.04 mm over is within the tolerance.
    g.courtyard = Some(Rect { x0: -2.8, y0: -1.9, x1: 2.26, y1: 1.9 });
    assert!(eval(&g, &good).pass());
    // Fab outline 0.6 mm wider than the model on -y: fails (max inset 0.5).
    let mut g = fp.clone();
    g.fab = Some(Rect { x0: -1.5, y0: -2.05, x1: 1.5, y1: 1.45 });
    let r = eval(&g, &good);
    assert!(!r.pass() && r.reasons.iter().any(|s| s.contains("inside the fab")), "{:?}", r.reasons);
    // Floating 0.3 mm above the board: fails (max 0.1).
    let r = eval(&fp, &Placement { offset: [0.5, 0.25, 0.3], ..good });
    assert!(!r.pass() && r.reasons.iter().any(|s| s.contains("lowest face")), "{:?}", r.reasons);
    // Rotated the wrong way: pins miss.
    let r = eval(&fp, &Placement { rotation_deg: [0.0, 0.0, 270.0], ..good });
    assert!(!r.pass());
}

#[test]
fn stacked_pads_share_their_land_and_legacy_at_is_inches() {
    // USB-C style: two pad numbers on one land; one model contact serves both.
    let text = board_text(&[footprint("U1", (20.0, 15.0, 0.0), false, false, None)]);
    let mut g = geometry_of(&text, "U1").geometry;
    let mut twin = g.pads.iter().find(|p| p.number == "3").unwrap().clone();
    twin.number = "B3".into();
    g.pads.push(twin);
    let good = Placement { offset: [0.5, 0.25, 0.0], rotation_deg: [0.0, 0.0, 90.0], scale: [1.0; 3] };
    let r = fit::evaluate(&fixture_shape().transformed(&good.xform()), &g);
    assert!(r.pass(), "{:?}", r.reasons);
    assert_eq!(r.matched.len(), 4);
    // KiCad ≤ 5 wrote (at (xyz …)) in inches; KiCad reads it ×25.4.
    let legacy = text.replacen("(net \"N3\"))\n", "(net \"N3\"))\n\t\t(model \"x.step\" (at (xyz 0.1 -0.05 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 90)))\n", 1);
    let m = &geometry_of(&legacy, "U1").models[0];
    assert!((m.placement.offset[0] - 2.54).abs() < 1e-9 && (m.placement.offset[1] + 1.27).abs() < 1e-9, "{:?}", m.placement.offset);
}

// ─── Pass 36 independent review (imported in the fix round) ─────────────────

/// A STEP download that makes the reader panic must not take the server down.
#[test]
fn review_a_panicking_download_is_a_refusal_not_a_panic() {
    let (_dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step"))]);
    let bad = "ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\n#1=SHAPE_REPRESENTATION('',(#2),$);\n#2=MANIFOLD_SOLID_BREP('',#3);\n#3=CLOSED_SHELL();\nENDSEC;\n";
    let (http, _) = fixed_http(vec![(easyeda::step_url(FIXTURE_UUID), Ok(bad.as_bytes().to_vec()))]);
    let ctx = test_ctx();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(fetch_with(&json!({"board": board, "reference": "U1"}), &ctx, &http))));
    assert!(r.is_ok(), "fetch_lcsc_model panicked on a malformed STEP download");
    let r = r.unwrap().unwrap();
    assert!(r.is_error);
    assert_eq!(body(&r)["error"]["kind"], "bad_model", "{:?}", body(&r));
    // Refused before anything was stored.
    assert!(!board.parent().unwrap().join("3dmodels/lcsc/C999001.step").exists());
}

/// A model shifted along its lands must not pass (M3). The model is
/// declared (a matching project sidecar), so only the fit decides.
#[test]
fn review_a_shift_within_the_lands_is_truthful() {
    let (dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step"))]);
    let model = dir.path().join("standin.step");
    std::fs::write(sidecar_path(&model), json!({"schema": SIDECAR_SCHEMA, "source": "project", "sha256": sha256_file(&model).unwrap()}).to_string()).unwrap();
    let text = std::fs::read_to_string(&board).unwrap();
    let at = |x: f64| {
        let p = Placement { offset: [x, 0.25, 0.0], rotation_deg: [0.0, 0.0, 90.0], scale: [1.0; 3] };
        let t = edit_model_in_text(&text, "U1", 0, "${KIPRJMOD}/standin.step", &p).unwrap();
        let tree = konnect_sexp::parse_sexp(&t).unwrap();
        fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new()).remove(0)
    };
    let good = at(0.5);
    assert!(good.truthful, "{}", good.json);
    assert_eq!(good.json["pins"]["systematic_shift_mm"], json!({"x": 0.0, "y": 0.0}));
    // Pads 1 and 2 mirror each other in y only, not about the centre: no symmetric pair.
    assert!(good.json["pins"]["symmetric_shift_mm"].is_null(), "{}", good.json["pins"]);
    // The solved placement is x 0.5; 0.4 mm along x puts the feet 0.2 mm off their lands.
    let shifted = at(0.9);
    assert!(!shifted.truthful, "a model 0.4 mm off its solved place is reported truthful: {}", shifted.json["pins"]);
    assert!(shifted.json["reasons"].to_string().contains("pass their land"), "{}", shifted.json["reasons"]);
    assert_eq!(shifted.json["pins"]["systematic_shift_mm"]["x"], -0.4);
}

/// A sidecar whose sha256 does not match the file no longer declares (L2).
#[test]
fn review_a_stale_sidecar_does_not_keep_its_claim() {
    let (dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step"))]);
    let model = dir.path().join("standin.step");
    std::fs::write(sidecar_path(&model), json!({"schema": SIDECAR_SCHEMA, "source": "fetched", "lcsc": "C1", "sha256": "00"}).to_string()).unwrap();
    let text = std::fs::read_to_string(&board).unwrap();
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    assert_ne!(rows[0].json["source"]["kind"], "fetched", "{}", rows[0].json["source"]);
}

// ─── Fix round (2026-12-04): synthetic models and the untested paths (L1) ───

/// A STEP of axis-aligned boxes (mm), one B-rep each, with plane faces.
fn boxes_step(boxes: &[([f64; 3], [f64; 3])]) -> String {
    let mut out = String::from("ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\n#1=( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );\n#2=( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNIT_ASSIGNED_CONTEXT((#1)) REPRESENTATION_CONTEXT('','') );\n");
    let mut n = 10u64;
    let mut next = || {
        n += 1;
        n
    };
    let mut breps = Vec::new();
    for (lo, hi) in boxes {
        let c = |i: usize| [if i & 1 == 0 { lo[0] } else { hi[0] }, if i & 2 == 0 { lo[1] } else { hi[1] }, if i & 4 == 0 { lo[2] } else { hi[2] }];
        let mut pts = Vec::new();
        for i in 0..8 {
            let id = next();
            let p = c(i);
            out.push_str(&format!("#{id}=CARTESIAN_POINT('',({:.6},{:.6},{:.6}));\n", p[0], p[1], p[2]));
            pts.push(id);
        }
        // (corners, outward normal)
        let quads: [([usize; 4], [f64; 3]); 6] = [
            ([0, 2, 3, 1], [0.0, 0.0, -1.0]),
            ([4, 5, 7, 6], [0.0, 0.0, 1.0]),
            ([0, 1, 5, 4], [0.0, -1.0, 0.0]),
            ([2, 6, 7, 3], [0.0, 1.0, 0.0]),
            ([0, 4, 6, 2], [-1.0, 0.0, 0.0]),
            ([1, 3, 7, 5], [1.0, 0.0, 0.0]),
        ];
        let mut faces = Vec::new();
        for (q, nrm) in quads {
            let (lp, b, d, ax, pl, f) = (next(), next(), next(), next(), next(), next());
            out.push_str(&format!("#{lp}=POLY_LOOP('',(#{},#{},#{},#{}));\n#{b}=FACE_OUTER_BOUND('',#{lp},.T.);\n", pts[q[0]], pts[q[1]], pts[q[2]], pts[q[3]]));
            out.push_str(&format!("#{d}=DIRECTION('',({:.1},{:.1},{:.1}));\n#{ax}=AXIS2_PLACEMENT_3D('',#{},#{d},$);\n#{pl}=PLANE('',#{ax});\n#{f}=ADVANCED_FACE('',(#{b}),#{pl},.T.);\n", nrm[0], nrm[1], nrm[2], pts[q[0]]));
            faces.push(format!("#{f}"));
        }
        let (sh, br) = (next(), next());
        out.push_str(&format!("#{sh}=CLOSED_SHELL('',({}));\n#{br}=MANIFOLD_SOLID_BREP('',#{sh});\n", faces.join(",")));
        breps.push(format!("#{br}"));
    }
    out.push_str(&format!("#5=ADVANCED_BREP_SHAPE_REPRESENTATION('',({}),#2);\nENDSEC;\nEND-ISO-10303-21;\n", breps.join(",")));
    out
}

/// Feet 0.6 × 0.5 at the four-pad footprint's lands (model frame: y up, so
/// local y is −model y), a 3 × 2.9 body, and optionally a pin-1 dimple.
fn four_foot_model(dimple: bool) -> String {
    let mut b: Vec<([f64; 3], [f64; 3])> = Vec::new();
    for (x, y) in [(-2.0, -1.5), (-2.0, 1.5), (2.0, 1.5), (2.0, -1.5)] {
        b.push(([x - 0.3, y - 0.25, 0.0], [x + 0.3, y + 0.25, 0.2]));
    }
    b.push(([-1.5, -1.45, 0.2], [1.5, 1.45, 1.0]));
    if dimple {
        b.push(([-1.2, 0.8, 1.0], [-0.8, 1.2, 1.1]));
    }
    boxes_step(&b)
}

fn rows_for(dir: &Path, text: &str) -> Vec<Row> {
    let tree = konnect_sexp::parse_sexp(text).unwrap();
    fit_rows(&read_footprints(&tree), dir, &BTreeMap::new(), None, &mut ShapeCache::new())
}

fn declare(model: &Path, source: &str) {
    std::fs::write(sidecar_path(model), json!({"schema": SIDECAR_SCHEMA, "source": source, "sha256": sha256_file(model).unwrap()}).to_string()).unwrap();
}

/// Symmetric lands: a 0.15 mm shift keeps every foot on its land but is
/// caught as a shift off the symmetric pattern (M3).
#[test]
fn a_shift_off_symmetric_lands_fails_and_is_reported() {
    let (dir, board) = project(&[footprint("U3", (20.0, 15.0, 0.0), false, true, Some("${KIPRJMOD}/four.step"))]);
    let model = dir.path().join("four.step");
    std::fs::write(&model, four_foot_model(false)).unwrap();
    declare(&model, "project");
    let text = std::fs::read_to_string(&board).unwrap();
    let at = |x: f64, y: f64| {
        let p = Placement { offset: [x, y, 0.0], ..Placement::default() };
        rows_for(dir.path(), &edit_model_in_text(&text, "U3", 0, "${KIPRJMOD}/four.step", &p).unwrap()).remove(0)
    };
    let good = at(0.0, 0.0);
    assert!(good.truthful, "{}", good.json);
    assert_eq!(good.json["pins"]["symmetric_shift_mm"], json!({"x": 0.0, "y": 0.0}));
    let off = at(0.15, 0.0);
    assert!(!off.truthful);
    let reasons = off.json["reasons"].to_string();
    assert!(reasons.contains("off its symmetric lands") && !reasons.contains("pass their land"), "{reasons}");
    assert_eq!(off.json["pins"]["symmetric_shift_mm"]["x"], -0.15);
    // The offset's y is the model's y: local −y on the front.
    let off_y = at(0.0, 0.15);
    assert_eq!(off_y.json["pins"]["symmetric_shift_mm"]["y"], 0.15, "{}", off_y.json["pins"]);
}

/// Through-hole: the pin's section must fit the drill, not only its centre.
#[test]
fn a_through_pin_must_fit_its_drill_by_its_outline() {
    let fp = "\t(footprint \"Test:THT2\"\n\t\t(layer \"F.Cu\")\n\t\t(uuid \"00000000-0000-0000-0000-000000000009\")\n\t\t(at 20 15 0)\n\t\t(property \"Reference\" \"J1\" (at 0 -3 0) (layer \"F.SilkS\"))\n\t\t(fp_rect (start -2 -1) (end 2 1) (stroke (width 0.1) (type solid)) (fill no) (layer \"F.Fab\"))\n\t\t(fp_rect (start -2.5 -1.5) (end 2.5 1.5) (stroke (width 0.05) (type solid)) (fill no) (layer \"F.CrtYd\"))\n\t\t(pad \"1\" thru_hole rect (at -1.27 0) (size 1.5 1.5) (drill 0.9) (layers \"*.Cu\" \"*.Mask\"))\n\t\t(pad \"2\" thru_hole circle (at 1.27 0) (size 1.5 1.5) (drill 0.9) (layers \"*.Cu\" \"*.Mask\"))\n\t\t(model \"${KIPRJMOD}/tht.step\" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))\n\t)\n".to_string();
    let (dir, board) = project(&[fp]);
    let model = dir.path().join("tht.step");
    // 0.5 mm square pins 3 mm through the board, under a 4 × 2 body.
    std::fs::write(&model, boxes_step(&[([-1.52, -0.25, -3.0], [-1.02, 0.25, 0.0]), ([1.02, -0.25, -3.0], [1.52, 0.25, 0.0]), ([-2.0, -1.0, 0.0], [2.0, 1.0, 2.0])])).unwrap();
    declare(&model, "project");
    let text = std::fs::read_to_string(&board).unwrap();
    let at = |x: f64| {
        let p = Placement { offset: [x, 0.0, 0.0], ..Placement::default() };
        rows_for(dir.path(), &edit_model_in_text(&text, "J1", 0, "${KIPRJMOD}/tht.step", &p).unwrap()).remove(0)
    };
    let good = at(0.0);
    assert!(good.truthful, "{}", good.json);
    // Corner of a 0.5 mm square pin: 0.354 mm from the centre, the wall at 0.45.
    assert!((good.json["pins"]["max_pin_past_drill_wall_mm"].as_f64().unwrap() + 0.0964).abs() < 1e-3, "{}", good.json["pins"]);
    // 0.2 mm off: the centre is still in the hole, the pin is not.
    let off = at(0.2);
    assert!(!off.truthful);
    assert!(off.json["reasons"].to_string().contains("do not fit their drill"), "{}", off.json["reasons"]);
    assert!(off.json["pins"]["unmatched_pads"].as_array().unwrap().is_empty(), "centres still land: {}", off.json["pins"]);
}

/// Every land of a repeated number needs its own contact, except lands
/// under a sibling's contact (thermal vias in an exposed pad) (L4).
#[test]
fn every_land_of_a_repeated_number_needs_a_contact() {
    let fp = |pads: &str| format!("\t(footprint \"Test:EP\"\n\t\t(layer \"F.Cu\")\n\t\t(uuid \"00000000-0000-0000-0000-000000000008\")\n\t\t(at 20 15 0)\n\t\t(property \"Reference\" \"U9\" (at 0 -3 0) (layer \"F.SilkS\"))\n\t\t(fp_rect (start -1.5 -1.45) (end 1.5 1.45) (stroke (width 0.1) (type solid)) (fill no) (layer \"F.Fab\"))\n\t\t(fp_rect (start -2.8 -2.4) (end 2.8 2.4) (stroke (width 0.05) (type solid)) (fill no) (layer \"F.CrtYd\"))\n{pads}\t\t(model \"${{KIPRJMOD}}/four.step\" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))\n\t)\n");
    let four = "\t\t(pad \"1\" smd rect (at -2 -1.5) (size 1 0.8) (layers \"F.Cu\"))\n\t\t(pad \"2\" smd rect (at -2 1.5) (size 1 0.8) (layers \"F.Cu\"))\n\t\t(pad \"3\" smd rect (at 2 1.5) (size 1 0.8) (layers \"F.Cu\"))\n\t\t(pad \"4\" smd rect (at 2 -1.5) (size 1 0.8) (layers \"F.Cu\"))\n";
    // A fifth land numbered 4 where the model has no foot.
    let (dir, board) = project(&[fp(&format!("{four}\t\t(pad \"4\" smd rect (at 0 2.0) (size 1 0.6) (layers \"F.Cu\"))\n"))]);
    let model = dir.path().join("four.step");
    std::fs::write(&model, four_foot_model(false)).unwrap();
    declare(&model, "project");
    let row = rows_for(dir.path(), &std::fs::read_to_string(&board).unwrap()).remove(0);
    assert_eq!(row.verdict, Verdict::Fail);
    assert_eq!(row.json["pins"]["unmatched_pads"], json!(["4 (at 0.00, 2.00)"]), "{}", row.json["pins"]);
    // A drilled via numbered 4 under foot 4's contact is covered by it.
    std::fs::write(&board, board_text(&[fp(&format!("{four}\t\t(pad \"4\" thru_hole circle (at 2 -1.5) (size 0.4 0.4) (drill 0.2) (layers \"*.Cu\"))\n"))])).unwrap();
    let row = rows_for(dir.path(), &std::fs::read_to_string(&board).unwrap()).remove(0);
    assert!(row.truthful, "{}", row.json);
}

/// Pads rotated inside the footprint are compared in their own frame (L1).
#[test]
fn locally_rotated_pads_are_read_in_their_own_frame() {
    let (dir, board) = project(&[footprint("U3", (20.0, 15.0, 0.0), false, true, Some("${KIPRJMOD}/four.step"))]);
    let model = dir.path().join("four.step");
    std::fs::write(&model, four_foot_model(false)).unwrap();
    declare(&model, "project");
    let plain = rows_for(dir.path(), &std::fs::read_to_string(&board).unwrap()).remove(0);
    // The same lands written as 0.8 × 1 turned 90° (KiCad stores the absolute angle).
    let text = std::fs::read_to_string(&board).unwrap().replace("(size 1 0.8)", "(size 0.8 1)").replace(" 0) (size 0.8 1)", " 90) (size 0.8 1)");
    assert_eq!(text.matches(" 90) (size 0.8 1)").count(), 4, "{text}");
    let turned = rows_for(dir.path(), &text).remove(0);
    assert!(plain.truthful && turned.truthful, "{} {}", plain.json, turned.json);
    assert_eq!(plain.json["pins"]["max_terminal_past_land_mm"], turned.json["pins"]["max_terminal_past_land_mm"]);
    assert_eq!(plain.json["pins"]["max_terminal_past_land_mm"], -0.15);
    // A footprint turned 90° with its pads: the local angle is 0 again.
    let rotated = std::fs::read_to_string(&board).unwrap().replace("(at 20 15 0)", "(at 20 15 90)").replace(" 0) (size 1 0.8)", " 90) (size 1 0.8)");
    let r = rows_for(dir.path(), &rotated).remove(0);
    assert_eq!(r.json["pins"]["max_terminal_past_land_mm"], -0.15, "{}", r.json["pins"]);
}

/// A hidden model entry is not checked; every entry hidden = no model (L1).
#[test]
fn hidden_model_entries_are_skipped() {
    let (dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/missing.step"))]);
    let text = std::fs::read_to_string(&board).unwrap().replace("(model \"${KIPRJMOD}/missing.step\"", "(model \"${KIPRJMOD}/missing.step\"\n\t\t\t(hide yes)");
    let rows = rows_for(dir.path(), &text);
    assert_eq!(rows[0].verdict, Verdict::NoModel, "{}", rows[0].json);
    assert_eq!(rows[0].json["note"], "every model entry is hidden");
}

/// The EasyEDA hint is the same for a footprint and its flipped copy (L1).
#[test]
fn rotation_hint_mirrors_back_side_pads() {
    let text = board_text(&[footprint("U1", (20.0, 15.0, 0.0), false, false, None), footprint("U2", (40.0, 15.0, 0.0), true, false, None)]);
    let record: Value = serde_json::from_str(FIXTURE_RECORD).unwrap();
    let c = easyeda::parse_component(&record, "C999001").unwrap();
    let (front, fj) = rotation_hint(&c, &geometry_of(&text, "U1").geometry);
    let (back, bj) = rotation_hint(&c, &geometry_of(&text, "U2").geometry);
    assert!(front.is_some(), "{fj}");
    assert_eq!(front, back, "{fj} {bj}");
    assert_eq!(fj["footprint_turn_ccw"], bj["footprint_turn_ccw"]);
}

/// A tie between rotations is applied only when the model is the same under
/// them; otherwise rotation_z must decide (M4).
#[tokio::test]
async fn a_rotation_tie_on_an_asymmetric_model_is_refused() {
    let (dir, board) = project(&[footprint("U3", (20.0, 15.0, 0.0), false, true, Some("${KIPRJMOD}/standin.step"))]);
    let ctx = test_ctx();
    let fp = geometry_of(&std::fs::read_to_string(&board).unwrap(), "U3");
    // Symmetric body: 0 and 180 tie and the choice does not show.
    let plain = step::read_shape(&four_foot_model(false)).unwrap();
    let s = fit::solve(&plain, &fp.geometry, None, None);
    assert_eq!(s.ambiguous_rotations, vec![0.0, 180.0]);
    assert!(s.resolved && s.best.rotation_z == 0.0, "{}", s.rotation_basis);
    // A pin-1 dimple: the tie no longer resolves itself.
    let marked = step::read_shape(&four_foot_model(true)).unwrap();
    let s = fit::solve(&marked, &fp.geometry, None, None);
    assert!(!s.resolved, "{}", s.rotation_basis);
    assert!(s.best.report.pass());
    let s = fit::solve(&marked, &fp.geometry, None, Some(180.0));
    assert!(s.resolved && s.best.rotation_z == 180.0, "{}", s.rotation_basis);
    let s = fit::solve(&marked, &fp.geometry, Some(180.0), None);
    assert!(s.resolved && s.best.rotation_z == 180.0, "{}", s.rotation_basis);
    // Through the tool: dry run says so, apply refuses and names the candidates.
    let (http, _) = fixed_http(vec![(easyeda::step_url(FIXTURE_UUID), Ok(four_foot_model(true).into_bytes()))]);
    let original = std::fs::read_to_string(&board).unwrap();
    let r = fetch_with(&json!({"board": board, "reference": "U3"}), &ctx, &http).await.unwrap();
    let b = body(&r);
    assert!(b["orientation_hint"]["kicad_rotation_z"].is_null(), "the fixture record must not decide: {}", b["orientation_hint"]);
    assert_eq!((b["status"].as_str(), b["would_apply"].as_bool()), (Some("ambiguous_rotation"), Some(false)), "{b}");
    let r = fetch_with(&json!({"board": board, "reference": "U3", "apply": "apply"}), &ctx, &http).await.unwrap();
    assert!(r.is_error);
    let b = body(&r);
    assert_eq!(b["error"]["kind"], "ambiguous_rotation");
    assert!(b["message"].as_str().unwrap().contains("0, 180"), "{}", b["message"]);
    assert_eq!(std::fs::read_to_string(&board).unwrap(), original);
    let r = fetch_with(&json!({"board": board, "reference": "U3", "apply": "apply", "rotation_z": 180}), &ctx, &http).await.unwrap();
    assert!(!r.is_error, "{:?}", body(&r));
    assert_eq!(body(&r)["solution"]["rotation_z"], 180.0);
    let r = fetch_with(&json!({"board": board, "reference": "U3", "rotation_z": 45}), &ctx, &http).await.unwrap();
    assert!(r.is_error);
    drop(dir);
}

/// The saved-file apply refuses when the board changed during the fetch (L1).
#[tokio::test]
async fn apply_refuses_a_board_that_changed_during_the_fetch() {
    let (_dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step"))]);
    let (inner, _) = fixed_http(vec![]);
    let http = Http::Touch(Box::new(inner), board.clone());
    let r = fetch_with(&json!({"board": board, "reference": "U1", "apply": "apply"}), &test_ctx(), &http).await.unwrap();
    assert!(r.is_error);
    assert_eq!(body(&r)["error"]["kind"], "stale_board", "{:?}", body(&r));
    assert!(!std::fs::read_to_string(&board).unwrap().contains("lcsc/C999001.step"), "nothing was written");
}

/// `untruthful: refuse` renders nothing while any model is untruthful, and
/// the notes name what a picture shows (L1, L5).
#[tokio::test]
async fn render_3d_refuses_untruthful_models_and_notes_say_what_is_drawn() {
    let (dir, board) = project(&[
        footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step")),
        footprint("U3", (50.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/missing.step")),
    ]);
    let r = handle_render_board_3d(&json!({"board": board, "untruthful": "refuse", "board_source": "saved"}), &test_ctx()).await.unwrap();
    assert!(r.is_error);
    let b = body(&r);
    assert_eq!(b["error"]["kind"], "untruthful_models", "{b}");
    assert_eq!(b["untruthful_models"].as_array().unwrap().len(), 2);
    let rows = rows_for(dir.path(), &std::fs::read_to_string(&board).unwrap());
    let notes = render_notes(&rows, false).join(" ");
    assert!(notes.contains("Not in the picture (model file not found): U3"), "{notes}");
    assert!(notes.contains("not where the part is") && notes.contains("U1"), "{notes}");
    assert!(!notes.contains("U3;") && !notes.contains("stand-in"), "{notes}");
    let hidden = render_notes(&rows, true).join(" ");
    assert!(hidden.contains("Hidden in this picture") && hidden.contains("U1"), "{hidden}");
    assert!(hidden_by_hide(Verdict::Fail) && !hidden_by_hide(Verdict::Undeclared) && !hidden_by_hide(Verdict::Missing));
}

/// A refresh that brings a different STEP solves the other footprints that
/// draw the same file again, and the reply carries the licence (L6).
#[tokio::test]
async fn refresh_resolves_footprints_sharing_the_step_and_carries_the_licence() {
    let (_dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, None), footprint("U2", (40.0, 15.0, 0.0), false, false, None)]);
    let ctx = test_ctx();
    let (http, _) = fixed_http(vec![]);
    for r in ["U1", "U2"] {
        let res = fetch_with(&json!({"board": board, "reference": r, "apply": "apply"}), &ctx, &http).await.unwrap();
        assert!(!res.is_error, "{:?}", body(&res));
    }
    let b = body(&fetch_with(&json!({"board": board, "reference": "U1"}), &ctx, &http).await.unwrap());
    assert!(b.get("shared_with").is_none(), "no refresh, no re-solve: {b}");
    assert!(b["attribution"].as_str().unwrap().contains("JLCEDA/EasyEDA Official Library"));
    let lic = &b["model"]["provenance"]["license"];
    assert!(lic["redistribution"].as_str().unwrap().contains(".gitignore"), "{lic}");
    assert!(lic["terms"].as_str().unwrap().contains("easyeda.com/page/legal"), "{lic}");
    // EasyEDA now serves other bytes for the same model.
    let v2 = format!("{FIXTURE_STEP}/* v2 */\n");
    let (http2, _) = fixed_http(vec![(easyeda::step_url(FIXTURE_UUID), Ok(v2.into_bytes()))]);
    let b = body(&fetch_with(&json!({"board": board, "reference": "U1", "refresh": true}), &ctx, &http2).await.unwrap());
    let shared = b["shared_with"].as_array().expect("shared_with");
    assert_eq!(shared.len(), 1, "{b}");
    assert_eq!(shared[0]["reference"], "U2");
    assert_eq!(shared[0]["solution_passes"], true);
    assert_eq!(shared[0]["solution"]["rotation_z"], 90.0);
    assert!(b["model"]["provenance"]["replaced_sha256"].is_string());
}

/// Downloads stop at the cap while streaming (L6).
#[tokio::test]
async fn downloads_stop_at_the_size_cap() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for declared in [true, false, false] {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let mut req = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut req).await;
            let head = if declared { "HTTP/1.1 200 OK\r\nContent-Length: 5000000\r\nConnection: close\r\n\r\n" } else { "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n" };
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&vec![b'x'; 300_000]).await;
            let _ = s.shutdown().await;
        }
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{addr}/x");
    let e = download(&client, &url, 1_000_000).await.unwrap_err();
    assert!(e.contains("over the 1000000-byte cap"), "{e}");
    let e = download(&client, &url, 100_000).await.unwrap_err();
    assert!(e.contains("passed the 100000-byte cap"), "{e}");
    assert_eq!(download(&client, &url, 1_000_000).await.unwrap().len(), 300_000);
}

// ─── Pass 36 re-check (2026-12-04) ──────────────────────────────────────────

/// A 33-line STEP download (a chain of shells, each listing the next eight
/// times, no faces) keeps fetch_lcsc_model busy for ever: the STEP check runs
/// in spawn_blocking and is awaited, so the tool never answers.
#[test]
fn recheck_a_fan_out_download_is_refused_in_time() {
    let mut bad = String::from("ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\n#1=SHAPE_REPRESENTATION('',(#100),$);\n");
    for k in 100..130 {
        let n = k + 1;
        bad.push_str(&format!("#{k}=CLOSED_SHELL('',(#{n},#{n},#{n},#{n},#{n},#{n},#{n},#{n}));\n"));
    }
    bad.push_str("#130=CLOSED_SHELL('',());\nENDSEC;\n");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (_dir, board) = project(&[footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step"))]);
        let (http, _) = fixed_http(vec![(easyeda::step_url(FIXTURE_UUID), Ok(bad.into_bytes()))]);
        let ctx = test_ctx();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let r = rt.block_on(fetch_with(&json!({"board": board, "reference": "U1"}), &ctx, &http));
        let _ = tx.send(r.map(|r| body(&r)).ok());
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(30));
    assert!(got.is_ok(), "fetch_lcsc_model did not answer within 30 s");
}

// ─── Fix round 2 (2026-12-04) ───────────────────────────────────────────────

/// A KiCad library footprint as a board footprint at (20, 15) on F.Cu, its
/// model renamed to `${KIPRJMOD}/<model>`. None when the library is absent.
fn library_footprint(lib: &str, name: &str, reference: &str, model: &str) -> Option<String> {
    let path = crate::kicad_install::share_roots().into_iter().map(|r| r.join("footprints").join(format!("{lib}.pretty/{name}.kicad_mod"))).find(|p| p.exists())?;
    let text = std::fs::read_to_string(path).ok()?;
    let start = text.find("(model \"")? + "(model \"".len();
    let end = start + text[start..].find('"')?;
    let text = format!("{}${{KIPRJMOD}}/{model}{}", &text[..start], &text[end..]);
    let text = text.replacen("(layer \"F.Cu\")", "(layer \"F.Cu\")\n\t(at 20 15 0)", 1).replacen("\"REF**\"", &format!("\"{reference}\""), 1);
    Some(format!("\t{}\n", text.trim_end()))
}

/// The real model, if this machine has it (KiCad's 3D library installed or
/// `KONNECT_KICAD3D_DIR` pointing at a kicad-packages3D checkout).
fn library_model(rel: &str) -> Option<Vec<u8>> {
    let mut roots: Vec<PathBuf> = std::env::var("KONNECT_KICAD3D_DIR").ok().map(PathBuf::from).into_iter().collect();
    roots.extend(crate::kicad_install::share_roots().into_iter().map(|r| r.join("3dmodels")));
    roots.into_iter().find_map(|r| std::fs::read(r.join(rel)).ok())
}

/// `_ThermalVias` footprints: the exposed pad is 2.5 × 3 on F.Cu and a
/// smaller heatsink pad of the same number on B.Cu. Only the front land
/// takes the model's terminal (re-check RM1: the B.Cu pad shared the
/// contact and failed correct models by 0.43 and 0.30 mm).
#[test]
fn fix2_thermal_vias_far_side_pads_are_not_lands() {
    // (library, footprint, model, lead lands (x, pitch, n per side), lead box, EP terminal)
    let cases = [
        ("Package_SO", "MSOP-8-1EP_3x3mm_P0.65mm_EP2.5x3mm_Mask1.73x2.36mm_ThermalVias", "Package_SO.3dshapes/MSOP-8-1EP_3x3mm_P0.65mm_EP2.5x3mm_Mask1.73x2.36mm.step", (2.175, 0.65, 4), (0.8, 0.3), (1.73, 2.36), "9", 0.43),
        ("Package_SON", "VSON-10-1EP_3x3mm_P0.5mm_EP1.2x2mm_ThermalVias", "Package_SON.3dshapes/VSON-10-1EP_3x3mm_P0.5mm_EP1.2x2mm.step", (1.4375, 0.5, 5), (0.6, 0.2), (1.1, 1.9), "11", 0.25),
    ];
    for (lib, name, real, (lx, pitch, n), (fw, fh), (ew, eh), ep, far_excess) in cases {
        let Some(fp) = library_footprint(lib, name, "U7", "m.step") else {
            eprintln!("skipped: {lib}:{name} not installed");
            continue;
        };
        // The front-side reading: pad `ep` has one F.Cu land and its far-side twin is no land.
        let g = geometry_of(&board_text(std::slice::from_ref(&fp)), "U7").geometry;
        let smd_ep: Vec<&Pad> = g.pads.iter().filter(|p| p.number == ep && p.kind == PadKind::Smd).collect();
        assert_eq!(smd_ep.len(), 2, "{name}");
        assert_eq!(smd_ep.iter().filter(|p| p.copper).count(), 1, "{name}: only the F.Cu land is a land");
        assert!(smd_ep.iter().find(|p| p.copper).unwrap().size.0 > smd_ep.iter().find(|p| !p.copper).unwrap().size.0);
        // A synthetic model: feet on the leads, the exposed terminal, a 3 × 3 body.
        let mut b: Vec<([f64; 3], [f64; 3])> = Vec::new();
        for side in [-1.0, 1.0] {
            for k in 0..n {
                let y = (k as f64 - (n - 1) as f64 / 2.0) * pitch;
                let x = side * lx;
                b.push(([x - fw / 2.0, y - fh / 2.0, 0.0], [x + fw / 2.0, y + fh / 2.0, 0.2]));
            }
        }
        b.push(([-ew / 2.0, -eh / 2.0, 0.0], [ew / 2.0, eh / 2.0, 0.2]));
        b.push(([-1.45, -1.45, 0.2], [1.45, 1.45, 1.0]));
        let mut models = vec![("synthetic", boxes_step(&b).into_bytes())];
        match library_model(real) {
            Some(m) => models.push(("kicad-packages3D", m)),
            None => eprintln!("note: {real} not on this machine; synthetic model only"),
        }
        for (what, bytes) in models {
            let (dir, board) = project(std::slice::from_ref(&fp));
            let model = dir.path().join("m.step");
            std::fs::write(&model, bytes).unwrap();
            declare(&model, "project");
            let row = rows_for(dir.path(), &std::fs::read_to_string(&board).unwrap()).remove(0);
            assert!(row.truthful, "{name} ({what}): {}", row.json);
            let past = row.json["pins"]["max_terminal_past_land_mm"].as_f64().unwrap();
            assert!(past <= 0.1, "{name} ({what}): {past}");
        }
        // The same model against the far-side pad alone (what the old rule did) fails by `far_excess`.
        let far = smd_ep.iter().find(|p| !p.copper).unwrap();
        let e = far.excess(ew / 2.0, eh / 2.0);
        assert!((e - far_excess).abs() < 1e-6, "{name}: {e}");
    }
}

/// A flipped footprint keeps its own side: B.Cu lands are lands, F.Cu-only
/// SMD pads are not; drilled pads are lands on either side.
#[test]
fn fix2_a_flipped_footprint_uses_its_own_copper_side() {
    let text = board_text(&[footprint("U2", (20.0, 15.0, 0.0), true, false, None)]
        .map(|f| f.replace("\t\t(pad \"3\"", "\t\t(pad \"4\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\"))\n\t\t(pad \"5\" thru_hole circle (at 0 1) (size 1 1) (drill 0.5) (layers \"*.Cu\"))\n\t\t(pad \"6\" smd rect (at 1 1) (size 1 1) (layers \"*.Cu\"))\n\t\t(pad \"3\"")));
    let g = geometry_of(&text, "U2").geometry;
    let copper = |n: &str| g.pads.iter().find(|p| p.number == n).unwrap().copper;
    assert!(copper("1") && copper("3"), "B.Cu lands of a back footprint");
    assert!(!copper("4"), "an F.Cu-only SMD pad on a back footprint is not a land");
    assert!(copper("5") && copper("6"));
}

/// The tie check has a total cap (re-check RL1): over it the shapes count
/// as "not comparable", the tie stays unresolved and apply would refuse.
/// Long vertical edges do not widen the footprint-plane box, so only the
/// cap stops them.
#[test]
fn fix2_the_tie_check_stops_at_its_point_cap() {
    let fp = geometry_of(&board_text(&[footprint("U3", (20.0, 15.0, 0.0), false, true, None)]), "U3");
    let plain = step::read_shape(&four_foot_model(false)).unwrap();
    let mut tall = plain.clone();
    tall.edges.push(vec![[0.0, 0.0, 0.2], [0.0, 0.0, 5000.2]]);
    let per = fit::same_under_points(&tall, fit::SYMMETRY_TOL_MM);
    assert_eq!(per, fit::same_under_points(&plain, fit::SYMMETRY_TOL_MM) + 100_001, "one 5 m edge densifies to its clamp");
    let tied = [Placement::default(), Placement { rotation_deg: [0.0, 0.0, 180.0], ..Placement::default() }];
    assert_eq!(fit::same_under_within(&tall, &tied, fit::SYMMETRY_TOL_MM, 2 * per), Some(true));
    assert_eq!(fit::same_under_within(&tall, &tied, fit::SYMMETRY_TOL_MM, 2 * per - 1), None);
    // 26 such edges: 2.6 M points per rotation, 5.2 M for the tie, past the 5 M cap.
    for _ in 0..25 {
        tall.edges.push(vec![[0.0, 0.0, 0.2], [0.0, 0.0, 5000.2]]);
    }
    assert!(2 * fit::same_under_points(&tall, fit::SYMMETRY_TOL_MM) > fit::SAME_UNDER_MAX_POINTS);
    let s = fit::solve(&plain, &fp.geometry, None, None);
    assert!(s.resolved, "{}", s.rotation_basis);
    let t0 = std::time::Instant::now();
    let s = fit::solve(&tall, &fp.geometry, None, None);
    assert_eq!(s.ambiguous_rotations, vec![0.0, 180.0]);
    assert!(!s.resolved && s.rotation_basis.contains("too large to compare"), "{}", s.rotation_basis);
    assert!(t0.elapsed().as_secs() < 20, "the cap is checked before densifying");
}

/// The licence credit names exactly the fetched models, including a fetched
/// copy whose sidecar went stale (re-check RL3, mutation R20).
#[test]
fn fix2_attribution_names_fetched_models_only() {
    let (dir, board) = project(&[
        footprint("U1", (20.0, 15.0, 0.0), false, false, Some("${KIPRJMOD}/standin.step")),
        footprint("U2", (40.0, 15.0, 0.0), false, true, Some("${KIPRJMOD}/four.step")),
        footprint("U3", (30.0, 25.0, 0.0), false, false, Some("${KIPRJMOD}/stale.step")),
    ]);
    let standin = dir.path().join("standin.step");
    std::fs::write(sidecar_path(&standin), json!({"schema": SIDECAR_SCHEMA, "source": "fetched", "lcsc": "C999001", "sha256": sha256_file(&standin).unwrap()}).to_string()).unwrap();
    let four = dir.path().join("four.step");
    std::fs::write(&four, four_foot_model(false)).unwrap();
    declare(&four, "project");
    let stale = dir.path().join("stale.step");
    std::fs::write(&stale, FIXTURE_STEP).unwrap();
    std::fs::write(sidecar_path(&stale), json!({"schema": SIDECAR_SCHEMA, "source": "fetched", "lcsc": "C1", "sha256": "00"}).to_string()).unwrap();
    let rows = rows_for(dir.path(), &std::fs::read_to_string(&board).unwrap());
    let a = attribution_of(&rows);
    assert_eq!(a.len(), 1, "{a:?}");
    assert!(a[0].starts_with(EASYEDA_ATTRIBUTION) && a[0].contains("U1") && a[0].contains("U3") && !a[0].contains("U2"), "{a:?}");
    let project_only: Vec<Row> = rows.into_iter().filter(|r| r.reference == "U2").collect();
    assert!(attribution_of(&project_only).is_empty());
}

/// The caller's rotation_z wins over a unique best fit, and the basis says
/// what the geometry preferred (re-check RL3, mutation R24).
#[test]
fn fix2_caller_rotation_overrides_a_unique_best_fit() {
    let fp = geometry_of(&board_text(&[footprint("U1", (20.0, 15.0, 0.0), false, false, None)]), "U1");
    let s = fit::solve(&fixture_shape(), &fp.geometry, None, Some(0.0));
    assert!(s.ambiguous_rotations.is_empty());
    assert_eq!(s.best.rotation_z, 0.0);
    assert!(s.resolved && s.rotation_basis.contains("the geometry alone prefers 90"), "{}", s.rotation_basis);
    assert!(!s.best.report.pass(), "0° does not fit: the caller's choice is reported, not hidden");
}

/// A model inside KiCad's installed library with no sidecar is declared
/// `library` (re-check RL3, mutation N9).
#[test]
fn fix2_an_installed_library_model_is_declared_library() {
    let Some(root) = crate::kicad_install::share_roots().into_iter().next() else {
        eprintln!("skipped: no KiCad share root");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let v = model_source(&root.join("3dmodels/Package_SO.3dshapes/none.step"), dir.path());
    assert_eq!((v["kind"].as_str(), v["declared"].as_bool()), (Some("library"), Some(true)), "{v}");
    let v = model_source(&dir.path().join("none.step"), dir.path());
    assert_eq!(v["kind"], "undeclared");
}

/// A library reached through a symlink still holds a folder that does not
/// exist yet (macOS puts temporary folders behind `/var` -> `/private/var`).
#[cfg(unix)]
#[test]
fn a_new_folder_in_a_symlinked_library_is_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let vars = |p: &Path| BTreeMap::from([("KICAD10_3DMODEL_DIR".to_string(), p.display().to_string())]);
    assert!(is_library_dir(&link.join("new/deeper"), &vars(&real)));
    assert!(is_library_dir(&real.join("new"), &vars(&link)));
    assert!(!is_library_dir(&dir.path().join("other/new"), &vars(&link)));
}
