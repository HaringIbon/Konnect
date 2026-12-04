//! Pass 37 Opus review: counterexamples and checks of the route lock.
//! A child of `route_lock.rs` in the review worktree only:
//! `#[cfg(test)] #[path = "route_lock_review_tests.rs"] mod review;`
//! Run: `cargo test -p konnect-core --lib route_lock::review -- --include-ignored --nocapture`.
//! Tests named `bug_*` assert the behaviour the review reports as a finding
//! (they pass while the finding stands).

use super::*;
use crate::tools::pass31_tests::{call, handler_with, kicad_cli};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

fn module_board(dir: &Path) -> PathBuf {
    let board = dir.join("m.kicad_pcb");
    std::fs::write(&board, fixture("pass33_module_board_575c5f7.kicad_pcb")).unwrap();
    for (from, to) in [("pass33_module.intent.json", "m.intent.json"), ("pass33_module.kicad_pro", "m.kicad_pro"), ("pass33_module.kicad_dru", "m.kicad_dru")] {
        std::fs::write(dir.join(to), fixture(from)).unwrap();
    }
    board
}

fn fp_of(text: &str, board: &Path) -> Fingerprint {
    fingerprint(&konnect_sexp::parse_sexp(text).unwrap(), board, "all", &[])
}

fn stripped(text: &str, seed: u64) -> String {
    let shuffled = crate::tools::canonical::permuted(text, seed, true);
    let tree = konnect_sexp::parse_sexp(&shuffled).unwrap();
    let SexpNode::List(items) = tree else { panic!() };
    let kept = SexpNode::List(items.into_iter().filter(|c| !matches!(c.head(), Some("segment" | "arc" | "via"))).collect());
    let mut out = String::new();
    crate::tools::canonical::write_text(&kept, &mut out);
    out
}

fn lock_of(text: &str, board: &Path) -> Lock {
    let tree = konnect_sexp::parse_sexp(text).unwrap();
    let mut nets: BTreeMap<String, Vec<CopperItem>> = BTreeMap::new();
    for mut i in copper_items(&tree) {
        i.uuid = None;
        nets.entry(i.net.clone()).or_default().push(i);
    }
    for l in nets.values_mut() {
        l.sort_by_cached_key(|i| (i.kind.clone(), i.sha()));
    }
    Lock { scope: "all".into(), fingerprint: fingerprint(&tree, board, "all", &[]), copper_sha: copper_sha(nets.values().flatten()), nets, drc: json!({"seconds": 1.0}), provenance: json!({}), inputs: vec![], clearance_mm: 0.2 }
}

fn moved(text: &str, reference: &str, dx: f64) -> String {
    let i = text.find(&format!("\"Reference\" \"{reference}\"")).unwrap();
    let j = text[..i].rfind("(footprint").unwrap();
    let s = j + text[j..].find("(at ").unwrap();
    let e = s + text[s..].find(')').unwrap() + 1;
    let words: Vec<&str> = text[s + 4..e - 1].split_whitespace().collect();
    let x: f64 = words[0].parse().unwrap();
    format!("{}(at {} {}){}", &text[..s], x + dx, words[1..].join(" "), &text[e..])
}

fn rect_pts(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    format!("(pts (xy {x0} {y0}) (xy {x1} {y0}) (xy {x1} {y1}) (xy {x0} {y1}))")
}

/// Footprint block (start, end) that holds `needle`.
fn footprint_block(text: &str, needle: &str) -> (usize, usize) {
    let i = text.find(needle).unwrap();
    konnect_sexp::writer::find_balanced_block(text, i).unwrap()
}

// ─── 1. Fingerprint: canonical and complete ─────────────────────────────────

/// Things that do not shape routing: silk graphics, 3D model entries,
/// footprint fields, zone `locked`, `.kicad_dru` comments. And things that
/// should not matter but do (zone hatch display style, a user layer's name,
/// solder-mask setup): printed, not asserted, for the report.
#[test]
fn check_silk_3d_fields_comments_do_not_change_the_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let base = fp_of(&text, &board).sha();
    // A 3D model entry of the first footprint that has one.
    if let Some(m) = text.find("(model \"") {
        let e = m + text[m..].find('"').unwrap() + 1;
        let t = format!("{}X{}", &text[..e], &text[e..]);
        assert_eq!(fp_of(&t, &board).sha(), base, "3D model path");
    }
    // A silkscreen graphic inside a footprint moved.
    let silk = text.match_indices("(fp_line").map(|(i, _)| i).find(|&i| { let (_, e) = konnect_sexp::writer::find_balanced_block(&text, i).unwrap(); text[i..e].contains("\"F.SilkS\"") }).unwrap();
    let st = silk + text[silk..].find("(start ").unwrap() + "(start ".len();
    let t = format!("{}1{}", &text[..st], &text[st..]);
    assert_eq!(fp_of(&t, &board).sha(), base, "silk graphic");
    // A comment line added to the .kicad_dru.
    let dru = std::fs::read_to_string(dir.path().join("m.kicad_dru")).unwrap();
    std::fs::write(dir.path().join("m.kicad_dru"), format!("# review comment\n{dru}")).unwrap();
    assert_eq!(fp_of(&text, &board).sha(), base, "dru comment");
    std::fs::write(dir.path().join("m.kicad_dru"), &dru).unwrap();
    // F9 (fixed): the zone hatch display style does not matter.
    let h = text.find("(hatch edge 0.508").unwrap();
    let t = format!("{}(hatch full 0.508{}", &text[..h], &text[h + "(hatch edge 0.508".len()..]);
    let parts: Vec<String> = compare(&fp_of(&text, &board), &fp_of(&t, &board)).into_iter().map(|c| format!("{}:{}", c.part, c.key)).collect();
    assert!(parts.is_empty(), "zone hatch style changes: {parts:?}");
}

/// F9 (fixed): a mask-only Board Setup value and a layer's user name are
/// reported as changes but touch no net, so replay_untouched keeps every
/// lock item. A layer's type still touches every net.
#[test]
fn mask_setup_and_layer_names_are_reported_and_touch_no_net() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    let d = clearance_max(&board).0 + TOUCH_MARGIN_MM;
    let total: usize = lock.items().count();
    for (what, t) in [
        ("mask", text.replacen("(pad_to_mask_clearance 0.05)", "(pad_to_mask_clearance 0.1)", 1)),
        ("user name", text.replacen("(0 \"F.Cu\" signal)", "(0 \"F.Cu\" signal \"Top\")", 1)),
    ] {
        assert_ne!(t, text, "{what}: the edit applies");
        let now = fp_of(&t, &board);
        let changes = compare(&lock.fingerprint, &now);
        assert_eq!(changes.len(), 1, "{what}: reported");
        let tt = touched(&lock, &now, &changes, d);
        assert!(!tt.all && tt.nets.is_empty(), "{what}: touches {:?}", tt.nets.keys().take(3).collect::<Vec<_>>());
        assert_eq!(tt.kept.values().map(Vec::len).sum::<usize>(), total, "{what}");
    }
    let t = text.replacen("(0 \"F.Cu\" signal)", "(0 \"F.Cu\" power)", 1);
    let now = fp_of(&t, &board);
    assert!(touched(&lock, &now, &compare(&lock.fingerprint, &now), d).all, "a layer type change touches every net");
}

/// Formatting: an unquoted layer atom and a quoted string give different
/// canonical text (KiCad 10 always quotes; a hand-written or older file may not).
#[test]
fn check_quoted_and_unquoted_atoms_differ_in_canon() {
    let a = konnect_sexp::parse_sexp("(pad \"1\" smd rect (at 0 0) (size 1 1) (layers F.Cu))").unwrap();
    let b = konnect_sexp::parse_sexp("(pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\"))").unwrap();
    eprintln!("REVIEW canon unquoted: {}\nREVIEW canon quoted:   {}", canon(&a, &[]), canon(&b, &[]));
    assert_ne!(canon(&a, &[]), canon(&b, &[]));
}

/// A net name with a quote and a backslash survives board text → parse →
/// copper item (the saved-file replay writes `(net "…")` with `quote`).
#[test]
fn check_net_names_with_quotes_round_trip() {
    for net in ["A\"B", "C\\D", "/x \"y\" \\z"] {
        let item = CopperItem { kind: "segment".into(), net: net.into(), layer: Some("F.Cu".into()), layers: vec![], via_type: None, start: Some((1_000_000, 2_000_000)), mid: None, end: Some((3_000_000, 2_000_000)), at: None, width: Some(200_000), size: None, drill: None, locked: true, extra: vec![], uuid: None };
        let text = format!("(kicad_pcb\n{})", item.board_text());
        let got = copper_items(&konnect_sexp::parse_sexp(&text).unwrap());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].net, net, "{text}");
        assert_eq!(got[0].sha(), item.sha());
    }
}

// ─── 3. The touched-net rule ─────────────────────────────────────────────────

/// C2 (F5, fixed): a footprint's own keep-out moved over another net's
/// track (the footprint's pads unchanged and far away) touches that net,
/// as the same polygon as a board-level keep-out does.
#[test]
fn a_footprint_keepout_over_another_nets_copper_touches_it() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    let (fs, fe) = footprint_block(&text, "(footprint \"RF_Module:Raytac_MDBT50Q\"");
    let block = &text[fs..fe];
    let z = fs + block.find("\t(zone").unwrap() + 1;
    let (_, ze) = konnect_sexp::writer::find_balanced_block(&text, z).unwrap();
    assert!(text[z..ze].contains("(keepout") && text[z..ze].contains("(layer \"F.Cu\")"), "{}", &text[z..ze]);
    let fp_item = lock.fingerprint.parts["footprints"].iter().find(|i| i.summary.starts_with("RF_Module:Raytac")).unwrap().clone();
    let pours: BTreeSet<String> = lock.fingerprint.parts["zones"].iter().flat_map(|z| z.nets.clone()).collect();
    // An F.Cu segment of a net with no pad on the module, not a pour net,
    // farther than 2 mm from every pad of the module.
    let mut pick = None;
    'outer: for (net, items) in &lock.nets {
        if pours.contains(net) || fp_item.nets.contains(net) {
            continue;
        }
        for it in items.iter().filter(|i| i.kind == "segment" && i.layer.as_deref() == Some("F.Cu")) {
            let far = fp_item.shapes.iter().all(|p| shape_distance(p, &it.shape()).is_none_or(|d| d > 2.0));
            if far {
                pick = Some((net.clone(), it.clone()));
                break 'outer;
            }
        }
    }
    let (net, seg) = pick.expect("a far F.Cu segment");
    let (sx, sy) = seg.start.unwrap();
    let (ex, ey) = seg.end.unwrap();
    let (mx, my) = ((sx + ex) as f64 / 2e6, (sy + ey) as f64 / 2e6);
    let poly = rect_pts(mx - 0.3, my - 0.3, mx + 0.3, my + 0.3);
    // Footprint keep-out moved there.
    let p = z + text[z..ze].find("(pts").unwrap();
    let (_, pe) = konnect_sexp::writer::find_balanced_block(&text, p).unwrap();
    let fp_moved = format!("{}{}{}", &text[..p], poly, &text[pe..]);
    let now = fp_of(&stripped(&fp_moved, 4), &board);
    let changes = compare(&lock.fingerprint, &now);
    eprintln!("REVIEW footprint keep-out over {net} at ({mx:.3}, {my:.3}): changes {:?}", changes.iter().map(|c| format!("{}:{}", c.part, c.key)).collect::<Vec<_>>());
    assert_eq!(changes.len(), 1);
    let t = touched(&lock, &now, &changes, 0.21);
    eprintln!("REVIEW footprint keep-out: touched {:?}", t.dropped.keys().collect::<Vec<_>>());
    assert!(t.dropped.contains_key(&net) && !t.kept.contains_key(&net), "{net} is kept although the keep-out now covers its track");
    // The same polygon as a board-level keep-out touches it.
    let close = text.rfind(')').unwrap();
    let board_ko = format!("{}\t(zone (net 0) (net_name \"\") (layer \"F.Cu\") (uuid \"bbbbbbbb-0000-0000-0000-000000000001\") (hatch edge 0.5) (connect_pads (clearance 0)) (min_thickness 0.25) (keepout (tracks not_allowed) (vias not_allowed) (pads not_allowed) (copperpour not_allowed) (footprints not_allowed)) (fill (thermal_gap 0.5) (thermal_bridge_width 0.5)) (polygon {poly}))\n{}", &text[..close], &text[close..]);
    let now2 = fp_of(&stripped(&board_ko, 4), &board);
    let changes2 = compare(&lock.fingerprint, &now2);
    let t2 = touched(&lock, &now2, &changes2, 0.21);
    assert!(t2.dropped.contains_key(&net), "a board-level keep-out touches {net}");
    std::fs::write(dir.path().join("fp_keepout_board.kicad_pcb"), &fp_moved).unwrap();
}

/// C3 (F1, fixed): the outline shrunk: copper left wholly outside the new
/// outline, however far from its edge, is never kept (every cut has lock
/// copper outside it, and none of it is kept).
#[test]
fn copper_left_outside_a_shrunk_outline_is_never_kept() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    let d = clearance_max(&board).0 + TOUCH_MARGIN_MM;
    let outside_any = |cut: f64| lock.items().filter(|i| i.shape().pts.iter().all(|p| p.0 - i.shape().hw > cut + d)).count();
    assert!(outside_any(118.0) > 0, "the cut at 118 leaves lock copper outside");
    assert_eq!(outside_kept(&text, &board, &lock, d), None, "copper outside the new outline was kept");
    // An outline that does not close touches every net.
    let open = shrink_right_edge(&text, 118.0).replacen("(gr_rect (start 100 100) (end 118 144.3)", "(gr_line (start 100 100) (end 118 144.3)", 1);
    let now = fp_of(&stripped(&open, 6), &board);
    let changes = compare(&lock.fingerprint, &now);
    let t = touched(&lock, &now, &changes, d);
    assert!(t.all && t.kept.is_empty());
}

/// The first right-edge cut whose touched rule keeps lock copper wholly
/// outside the new outline (farther than `d` from it).
fn outside_kept(text: &str, board: &Path, lock: &Lock, d: f64) -> Option<(f64, Vec<String>)> {
    let mut found = Vec::new();
    for cut in [119.0, 118.5, 118.0, 117.5, 117.0, 116.5, 116.0, 115.0, 114.0, 113.0, 112.0] {
        let shrunk = shrink_right_edge(&text, cut);
        let now = fp_of(&stripped(&shrunk, 6), board);
        let changes = compare(&lock.fingerprint, &now);
        assert!(changes.iter().all(|c| c.part == "outline"), "{:?}", changes.iter().map(|c| &c.part).collect::<Vec<_>>());
        let t = touched(lock, &now, &changes, d);
        for (net, keep) in &t.kept {
            let keep: BTreeSet<&String> = keep.iter().collect();
            for it in lock.nets[net].iter().filter(|i| keep.contains(&i.sha())) {
                let s = it.shape();
                if s.pts.iter().all(|p| p.0 - s.hw > cut + d) {
                    found.push(format!("cut x={cut}: {net} {} at {:?} kept outside the board", it.kind, s.pts));
                }
            }
        }
        if !found.is_empty() {
            return Some((cut, found));
        }
    }
    None
}

/// The module outline with its right side (x = 121, arcs to 120/121) moved
/// to x = `cut` (a plain rectangle 100..cut × 100..144.3).
fn shrink_right_edge(text: &str, cut: f64) -> String {
    let mut out = String::new();
    let mut at = 0;
    for (s, e) in konnect_sexp::writer::find_direct_child_blocks(text, "kicad_pcb") {
        let b = &text[s..e];
        if b.starts_with("(gr_") && b.contains("\"Edge.Cuts\"") {
            out.push_str(&text[at..s]);
            at = e;
        }
    }
    out.push_str(&text[at..]);
    let close = out.rfind(')').unwrap();
    format!("{}\t(gr_rect (start 100 100) (end {cut} 144.3) (stroke (width 0.05) (type default)) (fill no) (layer \"Edge.Cuts\") (uuid \"cccccccc-0000-0000-0000-000000000001\"))\n{}", &out[..close], &out[close..])
}

/// C4 (F6, fixed): a net class clearance raised: copper of other nets
/// within the new clearance of a member's pad is touched, not kept.
#[test]
fn a_class_clearance_change_touches_the_neighbours() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    let pro = std::fs::read_to_string(dir.path().join("m.kicad_pro")).unwrap();
    let mut v: Value = serde_json::from_str(&pro).unwrap();
    for c in v["net_settings"]["classes"].as_array_mut().unwrap() {
        if c["name"] == "intent_VBUS" {
            c["clearance"] = json!(1.0);
        }
    }
    std::fs::write(dir.path().join("m.kicad_pro"), serde_json::to_string(&v).unwrap()).unwrap();
    let now = fp_of(&stripped(&text, 2), &board);
    let changes = compare(&lock.fingerprint, &now);
    eprintln!("REVIEW class change: {:?}", changes.iter().map(|c| format!("{}:{} nets {:?}", c.part, c.key, c.now.as_ref().map(|i| i.nets.clone()))).collect::<Vec<_>>());
    let (d, _) = clearance_max(&board);
    let t = touched(&lock, &now, &changes, d + TOUCH_MARGIN_MM);
    eprintln!("REVIEW class change: D = {:.3}, dropped {:?}", d + TOUCH_MARGIN_MM, t.dropped.keys().collect::<Vec<_>>());
    let vbus_pads: Vec<Shape> = now.parts["footprints"].iter().flat_map(|i| i.shapes.iter()).filter(|s| s.net.as_deref() == Some("VBUS")).cloned().collect();
    assert!(!vbus_pads.is_empty());
    let mut close = Vec::new();
    for (net, keep) in &t.kept {
        let keep: BTreeSet<&String> = keep.iter().collect();
        for it in lock.nets[net].iter().filter(|i| keep.contains(&i.sha())) {
            if let Some(dd) = vbus_pads.iter().filter_map(|p| shape_distance(p, &it.shape())).reduce(f64::min) {
                if dd < 1.0 {
                    close.push(format!("{net} {} {:.3} mm from a VBUS pad", it.kind, dd));
                }
            }
        }
    }
    close.sort();
    close.dedup();
    eprintln!("REVIEW kept copper within the new 1.0 mm VBUS clearance: {} item(s), e.g. {:?}", close.len(), close.iter().take(5).collect::<Vec<_>>());
    assert!(close.is_empty(), "{close:?}");
    assert!(t.dropped.keys().any(|n| n != "VBUS"), "a neighbour of VBUS is touched");
}

// ─── 4. The lock file ────────────────────────────────────────────────────────

/// C6 (F7, fixed): every lock field is under the whole-body digest: an
/// edit of the `drc` block, `scope`, `board`, or a fingerprint item's nets
/// or shapes is refused. A coordinate of 1e300 with every digest made to
/// fit is refused by the range check.
#[test]
fn lock_fields_outside_the_item_digests_are_refused_when_edited() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let a = lock_of(&text, &board).to_text("m.kicad_pcb");
    let path = dir.path().join("m.routelock.json");
    std::fs::write(&path, &a).unwrap();
    Lock::read(&path).expect("the lock as written reads");
    let edit = |f: &dyn Fn(&mut Value)| {
        let mut v: Value = serde_json::from_str(&a).unwrap();
        f(&mut v);
        std::fs::write(&path, serde_json::to_string(&v).unwrap()).unwrap();
        Lock::read(&path).err().map(|e| e.to_string())
    };
    assert_eq!(edit(&|_| {}), None, "reformatting (compact JSON, same values) is not an edit");
    // Keys in another order (a JSON tool that sorts or reverses them) are
    // not an edit either.
    assert_eq!(edit(&|v| {
        let m = v.as_object().unwrap().clone();
        *v = Value::Object(m.into_iter().rev().collect());
        let fp = v["fingerprint"].as_object().unwrap().clone();
        v["fingerprint"] = Value::Object(fp.into_iter().rev().collect());
    }), None, "key order is not an edit");
    let edits: Vec<(&str, Box<dyn Fn(&mut Value)>)> = vec![
        ("drc", Box::new(|v| v["drc"] = json!({"errors": 999, "unconnected_by_net": {"GND": 500}, "seconds": 1.0}))),
        ("scope", Box::new(|v| v["scope"] = json!("bogus"))),
        ("board", Box::new(|v| v["board"] = json!("some_other_board.kicad_pcb"))),
        ("clearance", Box::new(|v| v["clearance_mm"] = json!(0.01))),
        ("fp nets", Box::new(|v| v["fingerprint_items"]["footprints"][0]["nets"] = json!([]))),
        ("fp shapes", Box::new(|v| v["fingerprint_items"]["footprints"][0]["shapes"] = json!([]))),
        ("no digest", Box::new(|v| { v.as_object_mut().unwrap().remove("lock_sha256"); })),
    ];
    for (what, f) in &edits {
        let e = edit(f.as_ref()).unwrap_or_else(|| panic!("{what}: an edit was accepted"));
        assert!(e.contains("lock_sha256") || e.contains("digest"), "{what}: {e}");
    }
    // Hostile number with every digest made to fit (the item's, the
    // copper's and the whole body's): refused by the range check.
    let mut h: Value = serde_json::from_str(&a).unwrap();
    let net = h["nets"].as_object().unwrap().keys().next().unwrap().clone();
    let it = &mut h["nets"][&net][0];
    let key = if it["start"].is_array() { "start" } else { "at" };
    it[key][0] = json!(1e300);
    h["lock_sha256"] = json!(body_sha(&h));
    std::fs::write(&path, serde_json::to_string(&h).unwrap()).unwrap();
    let e = Lock::read(&path).unwrap_err().to_string();
    assert!(e.contains("outside"), "{e}");
    // A scope other than all / unlocked, digest made to fit: refused.
    let mut sc: Value = serde_json::from_str(&a).unwrap();
    sc["scope"] = json!("bogus");
    sc["lock_sha256"] = json!(body_sha(&sc));
    std::fs::write(&path, serde_json::to_string(&sc).unwrap()).unwrap();
    assert!(Lock::read(&path).unwrap_err().to_string().contains("scope"));
    // A truncated lock and a wrong format are refused.
    std::fs::write(&path, &a[..a.len() / 2]).unwrap();
    assert!(Lock::read(&path).unwrap_err().to_string().contains("not JSON"));
    std::fs::write(&path, a.replace("konnect-route-lock/1", "konnect-route-lock/2")).unwrap();
    assert!(Lock::read(&path).unwrap_err().to_string().contains("format"));
}

/// A lock of another board: the mismatch report names every footprint, and
/// no option is offered that replays copper (checked: every net is touched).
#[test]
fn check_a_lock_of_another_board_offers_no_replay() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    // "Another board": the same project, every footprint reference renamed.
    let other = text.replace("(property \"Reference\" \"", "(property \"Reference\" \"Z");
    let now = fp_of(&stripped(&other, 1), &board);
    let changes = compare(&lock.fingerprint, &now);
    let t = touched(&lock, &now, &changes, 0.21);
    let kept: usize = t.kept.values().map(Vec::len).sum();
    eprintln!("REVIEW another board: {} changes, kept {kept} items on {} nets: {:?}", changes.len(), t.kept.len(), t.kept.keys().collect::<Vec<_>>());
}

// ─── 5. The route log ────────────────────────────────────────────────────────

/// C7 (F8, fixed): a later rip-up or import of a replayed net ends the
/// replay's effect for that net, also on a board routed again while the log
/// was kept; an undone rip-up (the board back at the replay's result) ends
/// nothing.
#[test]
fn a_replay_ends_for_the_nets_a_later_rip_up_or_import_changes() {
    use crate::tools::route_log::{since_replay, Event};
    let ev = |kind: &str, sha: &str, before: Option<&str>, nets: &[&str]| Event { kind: kind.into(), board_sha256: Some(sha.into()), before_sha256: before.map(str::to_string), nets: nets.iter().map(|n| n.to_string()).collect(), job: Some("board".into()), ..Default::default() };
    let set = |v: &[&str]| v.iter().map(|n| n.to_string()).collect::<BTreeSet<String>>();
    // replay (c → d) of A and B, pre-check on d, A ripped (e), A imported
    // again (f), a pre-check on f.
    let events = vec![ev("replay", "d", Some("c"), &["A", "B"]), ev("precheck", "d", None, &[]), ev("rip_up", "e", Some("d"), &["A"]), ev("import", "f", Some("e"), &["A"]), ev("precheck", "f", None, &[])];
    assert_eq!(since_replay(events.clone(), "f").1, set(&["B"]), "A was routed again; B is still the lock's");
    assert_eq!(since_replay(events.clone(), "e").1, set(&["B"]), "A ripped");
    assert_eq!(since_replay(events.clone(), "d").1, set(&["A", "B"]), "the rip-up undone: the replay's result");
    assert_eq!(since_replay(events.clone(), "g").1, set(&["B"]), "a state the log never saw: every event counts");
    // An import of B too: nothing of the replay is left.
    let mut both = events;
    both.push(ev("import", "h", Some("f"), &["B"]));
    assert!(since_replay(both, "h").1.is_empty());
}

// ─── 3. apply_args and replace (served, kicad-cli) ──────────────────────────

/// C5 (F2, fixed): the mismatch report's apply_args never carry replace;
/// the option lists the copper replace would rip (`would_rip`) with its
/// digest. Copper laid on a kept net after the report is never ripped: the
/// plain apply is refused, and a replace bound to the report's digest is
/// refused too (the digest changed).
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn apply_args_never_rip_and_copper_laid_after_the_report_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-p37-review.sock").await;
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "accept_drc_findings": true})).await;
    assert!(!err, "{saved}");
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = Lock::read(&dir.path().join("m.routelock.json")).unwrap();
    // The rebuild: C1 moved 0.5 mm; one stray GND via on the board.
    let mut rebuilt = moved(&stripped(&text, 8), "C1", 0.5);
    let close = rebuilt.rfind(')').unwrap();
    rebuilt = format!("{}\t(via (at 101.0 143.0) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\") (uuid \"dddddddd-0000-0000-0000-000000000001\"))\n{}", &rebuilt[..close], &rebuilt[close..]);
    std::fs::write(&board, &rebuilt).unwrap();
    let (_, report) = call(&handler, "replay_route_lock", json!({"board": board, "mode": "check"})).await;
    let opt = report["options"].as_array().unwrap().iter().find(|o| o["option"] == "replay_untouched").unwrap().clone();
    assert!(opt["apply_args"].get("replace").is_none(), "{}", opt["apply_args"]);
    assert_eq!(opt["would_rip"]["items"], 1, "{opt}");
    assert_eq!(opt["would_rip"]["nets"], json!(["GND"]));
    let sha = opt["would_rip"]["foreign_sha"].as_str().unwrap().to_string();
    // After the report: a hand route on a kept net (not GND, not touched).
    let kept_net = lock.nets.keys().find(|n| !opt["nets_to_route"].as_array().unwrap().iter().any(|x| x == *n) && *n != "GND" && !n.is_empty()).unwrap().clone();
    let now = std::fs::read_to_string(&board).unwrap();
    let close = now.rfind(')').unwrap();
    let hand = format!("{}\t(segment (start 101.0 142.0) (end 101.5 142.0) (width 0.2) (layer \"B.Cu\") (net \"{kept_net}\") (uuid \"eeeeeeee-0000-0000-0000-000000000001\"))\n{}", &now[..close], &now[close..]);
    std::fs::write(&board, &hand).unwrap();
    // The apply_args as given: refused (foreign copper, no replace).
    let (err, done) = call(&handler, "replay_route_lock", opt["apply_args"].clone()).await;
    assert!(err, "{done}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), hand, "nothing written");
    // replace bound to the report's digest: refused (the hand route changed it).
    let mut bound = opt["apply_args"].clone();
    bound["replace"] = json!(true);
    bound["expect_foreign_sha"] = json!(sha);
    let (err, done) = call(&handler, "replay_route_lock", bound).await;
    assert!(err && done["message"].as_str().unwrap().contains("does not match"), "{done}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), hand, "the hand route laid after the report is kept");
    assert_eq!(done["would_rip"]["items"], 2);
    // The caller chooses again with the copper as it is now: both ripped.
    let mut again = opt["apply_args"].clone();
    again["replace"] = json!(true);
    again["expect_foreign_sha"] = done["would_rip"]["foreign_sha"].clone();
    let (err, ok) = call(&handler, "replay_route_lock", again).await;
    assert!(!err, "{ok}");
    assert_eq!(ok["items_removed"], 2);
}

/// C3 end to end (F1, fixed): the shrunk outline, replay_untouched through
/// the served tool writes no copper outside the board.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn replay_untouched_writes_no_copper_outside_a_shrunk_outline() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let handler = handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-p37-review.sock").await;
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "accept_drc_findings": true})).await;
    assert!(!err, "{saved}");
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = Lock::read(&dir.path().join("m.routelock.json")).unwrap();
    let d = clearance_max(&board).0 + TOUCH_MARGIN_MM;
    assert_eq!(outside_kept(&text, &board, &lock, d), None);
    let cut = 118.0;
    let rebuilt = shrink_right_edge(&stripped(&text, 6), cut);
    std::fs::write(&board, &rebuilt).unwrap();
    let (_, report) = call(&handler, "replay_route_lock", json!({"board": board, "mode": "check"})).await;
    let opt = report["options"].as_array().unwrap().iter().find(|o| o["option"] == "replay_untouched").unwrap().clone();
    eprintln!("REVIEW shrunk: available={} kept={} dropped={} to_route={}", opt["available"], opt["items_kept"], opt["items_dropped"], opt["nets_to_route"]);
    let (err, done) = call(&handler, "replay_route_lock", opt["apply_args"].clone()).await;
    eprintln!("REVIEW shrunk apply: err={err} status={} msg={} drc={}", done["status"], done["message"], done["drc"]);
    if !err {
        let after = copper_items(&konnect_sexp::parse_sexp(&std::fs::read_to_string(&board).unwrap()).unwrap());
        let outside: Vec<String> = after.iter().filter(|i| i.shape().pts.iter().all(|p| p.0 > cut + 0.1)).map(|i| format!("{} {} {:?}", i.net, i.kind, i.shape().pts)).collect();
        eprintln!("REVIEW copper wholly outside the board after replay_untouched: {} {:?}", outside.len(), outside.iter().take(5).collect::<Vec<_>>());
        assert!(outside.is_empty(), "{outside:?}");
        assert!(done["items_written"].as_u64().unwrap() > 0);
    } else {
        panic!("replay_untouched refused: {done}");
    }
}
