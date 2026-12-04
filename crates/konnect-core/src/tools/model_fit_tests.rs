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
        let s = fit::solve(&shape, &fp.geometry, None);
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
    assert_eq!(u1["source"]["kind"], "project", "inside the board folder, no sidecar");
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
    // A sidecar whose sha256 no longer matches says so.
    std::fs::write(sidecar_path(&model), json!({"schema": SIDECAR_SCHEMA, "source": "fetched", "sha256": "00"}).to_string()).unwrap();
    let rows = fit_rows(&read_footprints(&tree), dir.path(), &BTreeMap::new(), None, &mut ShapeCache::new());
    assert_eq!(rows[0].verdict, Verdict::Pass);
    assert_eq!(rows[0].json["source"]["sha256_matches"], false);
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
    let s = fit::solve(&shape, &fp.geometry, Some(0.0));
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
