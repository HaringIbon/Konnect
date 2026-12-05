//! Pass 37 tests: the route lock (fingerprint, save, replay, the touched-net
//! rule, the route log and the pre-check). Tests that need kicad-cli are
//! ignored by default: `cargo test -p konnect-core --lib -- --ignored route_lock`.

use super::*;
use crate::tools::pass31_tests::{call, handler_with, kicad_cli};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

/// The routed module board (575c5f7) with its project, rules and intent, as
/// `m.*` in `dir`.
fn module_board(dir: &Path) -> PathBuf {
    let board = dir.join("m.kicad_pcb");
    std::fs::write(&board, fixture("pass33_module_board_575c5f7.kicad_pcb")).unwrap();
    for (from, to) in [("pass33_module.intent.json", "m.intent.json"), ("pass33_module.kicad_pro", "m.kicad_pro"), ("pass33_module.kicad_dru", "m.kicad_dru")] {
        std::fs::write(dir.join(to), fixture(from)).unwrap();
    }
    board
}

fn fp_of(text: &str, board: &Path, scope: &str, inputs: &[Input]) -> Fingerprint {
    fingerprint(&konnect_sexp::parse_sexp(text).unwrap(), board, scope, inputs)
}

/// The board as a clean rebuild leaves it before routing: no track, arc or
/// via, every KIID new, the items in another order (`seed`).
fn stripped(text: &str, seed: u64) -> String {
    let shuffled = crate::tools::canonical::permuted(text, seed, true);
    let tree = konnect_sexp::parse_sexp(&shuffled).unwrap();
    let SexpNode::List(items) = tree else { panic!() };
    let kept = SexpNode::List(items.into_iter().filter(|c| !matches!(c.head(), Some("segment" | "arc" | "via"))).collect());
    let mut out = String::new();
    crate::tools::canonical::write_text(&kept, &mut out);
    out
}

fn first_footprint_at(text: &str, reference: &str) -> (usize, usize) {
    let i = text.find(&format!("\"Reference\" \"{reference}\"")).unwrap();
    let j = text[..i].rfind("(footprint").unwrap();
    let k = j + text[j..].find("(at ").unwrap();
    let e = k + text[k..].find(')').unwrap();
    (k, e + 1)
}

/// The footprint moved by `dx` mm in x.
fn moved(text: &str, reference: &str, dx: f64) -> String {
    let (s, e) = first_footprint_at(text, reference);
    let words: Vec<&str> = text[s + 4..e - 1].split_whitespace().collect();
    let x: f64 = words[0].parse().unwrap();
    let rest = words[1..].join(" ");
    format!("{}(at {} {}){}", &text[..s], x + dx, rest, &text[e..])
}

// ─── Canonical numbers and text ─────────────────────────────────────────────

#[test]
fn numbers_angles_and_net_codes_are_canonical() {
    assert_eq!(fmt_nm(nm(0.10)), "0.1");
    assert_eq!(fmt_nm(nm(-0.0000004)), "0");
    assert_eq!(fmt_nm(nm(123.456789)), "123.456789");
    assert_eq!(fmt_nm(-1_500_000), "-1.5");
    let a = konnect_sexp::parse_sexp("(fp (at 1.0 2 -90) (pad \"1\" smd (at 0 0) (net 3 \"GND\") (uuid \"x\")))").unwrap();
    let b = konnect_sexp::parse_sexp("(fp (at 1 2.000 270) (pad \"1\" smd (at 0 0 0) (net \"GND\") (uuid \"y\")))").unwrap();
    assert_eq!(canon(&a, &[]), canon(&b, &[]));
    let c = konnect_sexp::parse_sexp("(fp (at 1 2.001 270))").unwrap();
    assert_ne!(canon(&a, &[]), canon(&c, &[]));
}

/// The live path hands mm to KiCad's builders, which round to nm: every
/// lock value comes back as the same nm (a live replay on the eth board was
/// 1 nm off on 17 nets when they truncated). A half-nm nudge on top of the
/// rounding would land 1 nm high: that is checked too.
#[test]
fn live_coordinates_land_on_the_locks_exact_nanometre() {
    for n in [0i64, 1, -1, 130_449_999, 130_450_000, 133_074_999, 129_220_600, -129_220_601, 150_000, 999_999_999] {
        assert_eq!(konnect_ipc::builders::mm_to_nm(ipc_mm(n)), n, "{n}");
    }
    for n in (0..100_000i64).map(|k| 90_000_000 + k * 1_237) {
        assert_eq!(konnect_ipc::builders::mm_to_nm(ipc_mm(n)), n, "{n}");
        assert_eq!(konnect_ipc::builders::mm_to_nm(ipc_mm(-n)), -n, "{n}");
    }
}

// ─── Requirement 1: the fingerprint ─────────────────────────────────────────

#[test]
fn the_fingerprint_ignores_kiids_item_order_and_formatting() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let base = fp_of(&text, &board, "all", &[]);
    assert!(base.parts["footprints"].len() > 30 && base.parts["nets"].len() > 50, "{:?}", base.parts.keys());
    for seed in [1, 7, 42] {
        let shuffled = crate::tools::canonical::permuted(&text, seed, true);
        assert_ne!(shuffled, text);
        assert_eq!(fp_of(&shuffled, &board, "all", &[]).sha(), base.sha(), "seed {seed}");
        // A clean rebuild before routing (no copper) has the same fingerprint
        // in scope 'all'.
        assert_eq!(fp_of(&stripped(&text, seed), &board, "all", &[]).sha(), base.sha(), "stripped, seed {seed}");
    }
    // Zone fills, silkscreen text and footprint fields do not count.
    let unfilled = regex_lite_remove(&text, "(filled_polygon");
    assert_ne!(unfilled, text);
    assert_eq!(fp_of(&unfilled, &board, "all", &[]).sha(), base.sha());
    let (s, _) = first_footprint_at(&text, "C1");
    let value = s + text[s..].find("(property \"Value\" \"").unwrap() + "(property \"Value\" \"".len();
    let changed_value = format!("{}X{}", &text[..value], &text[value..]);
    assert_eq!(fp_of(&changed_value, &board, "all", &[]).sha(), base.sha(), "a footprint field is not routing");
}

/// Every `(head …)` block starting with `head` removed (test helper).
fn regex_lite_remove(text: &str, head: &str) -> String {
    let mut out = String::new();
    let mut at = 0;
    while let Some(i) = text[at..].find(head) {
        let s = at + i;
        let (_, e) = konnect_sexp::writer::find_balanced_block(text, s).unwrap();
        out.push_str(&text[at..s]);
        at = e;
    }
    out.push_str(&text[at..]);
    out
}

/// KiCad's own load and save of the board (kicad-cli pcb upgrade --force)
/// gives the same fingerprint and the same copper digest.
#[test]
#[ignore = "needs kicad-cli"]
fn a_kicad_save_and_reload_gives_the_same_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let copy = dir.path().join("rt").join("m.kicad_pcb");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, &text).unwrap();
    let out = std::process::Command::new(kicad_cli()).args(["pcb", "upgrade", "--force"]).arg(&copy).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reloaded = std::fs::read_to_string(&copy).unwrap();
    assert_ne!(reloaded, text, "KiCad rewrote the file");
    assert_eq!(fp_of(&reloaded, &board, "all", &[]).sha(), fp_of(&text, &board, "all", &[]).sha());
    assert_eq!(fp_of(&reloaded, &board, "unlocked", &[]).sha(), fp_of(&text, &board, "unlocked", &[]).sha());
    let items = |t: &str| copper_items(&konnect_sexp::parse_sexp(t).unwrap());
    assert_eq!(copper_sha(items(&reloaded).iter()), copper_sha(items(&text).iter()));
}

/// Any single change of what shapes routing gives a new fingerprint, and
/// the part that changed names it.
#[test]
fn every_single_change_gives_a_new_fingerprint_in_its_part() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let base = fp_of(&text, &board, "unlocked", &[]);
    let case = std::cell::Cell::new(0);
    let part_of = |t: &str, scope: &str, inputs: &[Input]| -> Vec<String> {
        case.set(case.get() + 1);
        let now = fp_of(t, &board, scope, inputs);
        assert_ne!(now.sha(), base.sha(), "change number {}", case.get());
        compare(&base, &now).into_iter().map(|c| c.part).collect::<BTreeSet<_>>().into_iter().collect()
    };
    // Footprint: position, rotation, side.
    assert_eq!(part_of(&moved(&text, "C1", 0.001), "unlocked", &[]), ["footprints"]);
    let (s, e) = first_footprint_at(&text, "C1");
    let words: Vec<&str> = text[s + 4..e - 1].split_whitespace().collect();
    let angle: f64 = words.get(2).map(|a| a.parse().unwrap()).unwrap_or(0.0);
    let rotated = format!("{}(at {} {} {}){}", &text[..s], words[0], words[1], angle + 45.0, &text[e..]);
    assert!(part_of(&rotated, "unlocked", &[]).contains(&"footprints".to_string()));
    let fp_start = text[..s].rfind("(footprint").unwrap();
    let layer = fp_start + text[fp_start..].find("(layer \"").unwrap();
    let side = if text[layer..].starts_with("(layer \"F.Cu\"") { text[..layer].to_string() + "(layer \"B.Cu\"" + &text[layer + "(layer \"F.Cu\"".len()..] } else { text[..layer].to_string() + "(layer \"F.Cu\"" + &text[layer + "(layer \"B.Cu\"".len()..] };
    assert_eq!(part_of(&side, "unlocked", &[]), ["footprints"]);
    // A pad's size, and a pad's net (the pad-to-net assignment).
    let pad_at = fp_start + text[fp_start..].find("(pad ").unwrap();
    let pad = pad_at + text[pad_at..].find("(size ").unwrap();
    let pad_size = format!("{}(size 9.99 {}", &text[..pad], &text[pad + "(size ".len()..]);
    assert_eq!(part_of(&pad_size, "unlocked", &[]), ["footprints"]);
    let net = pad_at + text[pad_at..].find("(net \"").unwrap() + "(net \"".len();
    let pad_net = format!("{}Z{}", &text[..net], &text[net..]);
    let parts = part_of(&pad_net, "unlocked", &[]);
    assert!(parts.contains(&"footprints".to_string()) && parts.contains(&"nets".to_string()), "{parts:?}");
    // The outline.
    let edge = text.find("(layer \"Edge.Cuts\")").unwrap();
    let gr = text[..edge].rfind("(start ").unwrap();
    let outline = format!("{}(start 0.5 {}", &text[..gr], &text[gr + "(start ".len()..]);
    assert_eq!(part_of(&outline, "unlocked", &[]), ["outline"]);
    // A keep-out and a zone outline; a zone's priority.
    // A board-level keep-out (the first may sit in a footprint).
    let kz = text.match_indices("\n\t(zone").map(|(i, _)| i).find(|&i| konnect_sexp::writer::find_balanced_block(&text, i + 2).is_some_and(|(_, e)| text[i..e].contains("(keepout"))).unwrap();
    let xy = kz + text[kz..].find("(xy ").unwrap();
    let keepout = format!("{}(xy 1{}", &text[..xy], &text[xy + "(xy ".len()..]);
    assert_eq!(part_of(&keepout, "unlocked", &[]), ["keepouts"]);
    let zone = text.find("(name \"GND plane\")").unwrap();
    let zs = text[..zone].rfind("(zone").unwrap();
    let zxy = zs + text[zs..].find("(xy ").unwrap();
    let zone_outline = format!("{}(xy 2{}", &text[..zxy], &text[zxy + "(xy ".len()..]);
    assert_eq!(part_of(&zone_outline, "unlocked", &[]), ["zones"]);
    let hatch = zs + text[zs..].find("(hatch").unwrap();
    let zone_setting = format!("{}(priority 7)\n{}", &text[..hatch], &text[hatch..]);
    assert_eq!(part_of(&zone_setting, "unlocked", &[]), ["zones"]);
    // Layers and stack-up.
    let layers = text.find("(layers").unwrap();
    let user = layers + text[layers..].find("\"F.Cu\"").unwrap();
    let renamed = format!("{}\"F.Cu\" signal \"Top\"{}", &text[..user], &text[user + "\"F.Cu\" signal".len()..]);
    assert_eq!(part_of(&renamed, "unlocked", &[]), ["layers"]);
    let thick = text.find("(thickness ").unwrap();
    let stack = format!("{}(thickness 1.2{}", &text[..thick], &text[thick + "(thickness ".len() + text[thick + "(thickness ".len()..].find(')').unwrap()..]);
    assert_eq!(part_of(&stack, "unlocked", &[]), ["stackup"]);
    // Locked copper (scope 'unlocked'); in scope 'all' copper is the lock's.
    let lk = text.find("(locked yes)").unwrap();
    let seg = text[..lk].rfind("(start ").unwrap();
    let locked_moved = format!("{}(start 0.25 {}", &text[..seg], &text[seg + "(start ".len()..]);
    assert_eq!(part_of(&locked_moved, "unlocked", &[]), ["locked_copper"]);
    assert_eq!(fp_of(&locked_moved, &board, "all", &[]).sha(), fp_of(&text, &board, "all", &[]).sha());
    // Inputs.
    let i1 = [Input { name: "hand".into(), digest: "a".into(), nets: vec![] }];
    let i2 = [Input { name: "hand".into(), digest: "b".into(), nets: vec![] }];
    assert_ne!(fp_of(&text, &board, "all", &i1).sha(), fp_of(&text, &board, "all", &i2).sha());
    // Rules: the .kicad_dru, a net class, a net's class.
    let dru = std::fs::read_to_string(dir.path().join("m.kicad_dru")).unwrap();
    std::fs::write(dir.path().join("m.kicad_dru"), dru.replacen("(min ", "(min 0.0001+", 1).replacen("0.0001+", "", 0) + "\n(rule \"extra\" (constraint clearance (min 0.3mm)) (condition \"A.NetName == 'GND'\"))\n").unwrap();
    assert_eq!(part_of(&text, "unlocked", &[]), ["rules"]);
    std::fs::write(dir.path().join("m.kicad_dru"), &dru).unwrap();
    let pro = std::fs::read_to_string(dir.path().join("m.kicad_pro")).unwrap();
    let mut v: Value = serde_json::from_str(&pro).unwrap();
    let c0 = v["net_settings"]["classes"][0]["clearance"].as_f64().unwrap();
    v["net_settings"]["classes"][0]["clearance"] = json!(c0 + 0.05);
    std::fs::write(dir.path().join("m.kicad_pro"), serde_json::to_string(&v).unwrap()).unwrap();
    assert_eq!(part_of(&text, "unlocked", &[]), ["rules"]);
    std::fs::write(dir.path().join("m.kicad_pro"), &pro).unwrap();
    assert_eq!(fp_of(&text, &board, "unlocked", &[]).sha(), base.sha(), "restored");
}

// ─── The lock file ───────────────────────────────────────────────────────────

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

#[test]
fn the_lock_text_is_deterministic_round_trips_and_refuses_hand_edits() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let a = lock_of(&text, &board).to_text("m.kicad_pcb");
    let b = lock_of(&crate::tools::canonical::permuted(&text, 9, true), &board).to_text("m.kicad_pcb");
    assert_eq!(a, b, "the same board in another order and with new KIIDs gives the same lock text");
    let path = dir.path().join("m.routelock.json");
    std::fs::write(&path, &a).unwrap();
    let read = Lock::read(&path).unwrap();
    assert_eq!(read.to_text("m.kicad_pcb"), a);
    assert_eq!(read.items().count(), copper_items(&konnect_sexp::parse_sexp(&text).unwrap()).len());
    // One coordinate edited by hand: refused.
    let i = a.find("\"start\":[").unwrap() + "\"start\":[".len();
    std::fs::write(&path, format!("{}1{}", &a[..i], &a[i..])).unwrap();
    let e = Lock::read(&path).unwrap_err().to_string();
    assert!(e.contains("edited"), "{e}");
    // An item deleted (every other digest still right, the whole-body one
    // made to fit): the copper digest refuses it.
    let v: Value = serde_json::from_str(&a).unwrap();
    let mut dropped = v.clone();
    let first_net = dropped["nets"].as_object().unwrap().keys().next().unwrap().clone();
    dropped["nets"][&first_net].as_array_mut().unwrap().remove(0);
    dropped["lock_sha256"] = json!(body_sha(&dropped));
    std::fs::write(&path, serde_json::to_string(&dropped).unwrap()).unwrap();
    assert!(Lock::read(&path).unwrap_err().to_string().contains("copper digest"));
    // An item edited and the copper digest made to fit: the item's own
    // digest refuses it.
    let mut edited = v.clone();
    let item = &mut edited["nets"][&first_net][0];
    let key = if item["start"].is_array() { "start" } else { "at" };
    item[key][0] = json!(item[key][0].as_f64().unwrap() + 0.5);
    let items: Vec<CopperItem> = edited["nets"].as_object().unwrap().iter().flat_map(|(n, l)| l.as_array().unwrap().iter().map(move |i| CopperItem::from_json(n, i).unwrap())).collect();
    edited["copper"]["sha256"] = json!(copper_sha(items.iter()));
    edited["lock_sha256"] = json!(body_sha(&edited));
    std::fs::write(&path, serde_json::to_string(&edited).unwrap()).unwrap();
    let e = Lock::read(&path).unwrap_err().to_string();
    assert!(e.contains("its own digest"), "{e}");
    // A fingerprint item's digest edited, the whole-body digest made to
    // fit: the part digest refuses it; the part digests made to fit too:
    // the fingerprint digest refuses it.
    let mut fp = v.clone();
    fp["fingerprint_items"]["footprints"][0]["sha"] = json!("0".repeat(64));
    fp["lock_sha256"] = json!(body_sha(&fp));
    std::fs::write(&path, serde_json::to_string(&fp).unwrap()).unwrap();
    assert!(Lock::read(&path).unwrap_err().to_string().contains("fingerprint part 'footprints'"));
    let items: Vec<FpItem> = fp["fingerprint_items"]["footprints"].as_array().unwrap().iter().map(FpItem::from_json).collect();
    fp["fingerprint"]["parts"]["footprints"]["sha256"] = json!(Fingerprint::part_sha(&items));
    fp["lock_sha256"] = json!(body_sha(&fp));
    std::fs::write(&path, serde_json::to_string(&fp).unwrap()).unwrap();
    assert!(Lock::read(&path).unwrap_err().to_string().contains("fingerprint digest"));
    // An item's text: each item on one line.
    assert!(a.lines().filter(|l| l.contains("\"kind\":\"segment\"")).count() > 100);
}

// ─── The touched-net rule ───────────────────────────────────────────────────

#[test]
fn a_moved_part_touches_its_own_nets_and_neighbours_only_and_pour_nets_per_island() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    let ref_ = "C1";
    let after = moved(&stripped(&text, 3), ref_, 0.5);
    let now = fp_of(&after, &board, "all", &[]);
    let changes = compare(&lock.fingerprint, &now);
    assert_eq!(changes.len(), 1, "{:?}", changes.iter().map(|c| &c.key).collect::<Vec<_>>());
    let t = touched(&lock, &now, &changes, 0.21);
    assert!(!t.all);
    let own: BTreeSet<String> = changes[0].now.as_ref().unwrap().nets.iter().cloned().collect();
    for n in &own {
        assert!(t.nets.contains_key(n), "{n} has a pad on the moved part");
    }
    // Most nets are kept whole.
    assert!(t.kept.len() > lock.nets.len() / 2, "{} of {}", t.kept.len(), lock.nets.len());
    // A pour net (GND) keeps most of its islands.
    let gnd_kept = t.kept.get("GND").map(Vec::len).unwrap_or(0);
    assert!(gnd_kept > 0 && gnd_kept < lock.nets["GND"].len(), "GND kept {gnd_kept} of {}", lock.nets["GND"].len());
    // Kept + dropped = the lock, per net.
    for (net, items) in &lock.nets {
        assert_eq!(t.kept.get(net).map(Vec::len).unwrap_or(0) + t.dropped.get(net).copied().unwrap_or(0), items.len(), "{net}");
    }
    // The distance counts: none drops less than the clearance, which drops
    // less than 2 mm.
    let none = touched(&lock, &now, &changes, 0.0);
    let wide = touched(&lock, &now, &changes, 2.0);
    let sum = |t: &Touched| t.dropped.values().sum::<usize>();
    assert!(sum(&none) < sum(&t) || t.nets.len() > none.nets.len(), "0 mm {} vs 0.21 mm {}", sum(&none), sum(&t));
    assert!(sum(&wide) > sum(&t), "2 mm {} vs 0.21 mm {}", sum(&wide), sum(&t));
    // A rule change touches every net.
    let mut ruled = now.clone();
    ruled.parts.get_mut("rules").unwrap()[0].sha = "x".into();
    let changes = compare(&lock.fingerprint, &ruled);
    let all = touched(&lock, &ruled, &changes, 0.21);
    assert!(all.all && all.kept.is_empty());
}

#[test]
fn an_input_naming_its_nets_touches_only_those() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let mut lock = lock_of(&text, &board);
    let net = lock.nets.keys().find(|n| !n.contains("GND") && !n.contains("3V3")).unwrap().clone();
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    lock.fingerprint = fingerprint(&tree, &board, "all", &[Input { name: "hand".into(), digest: "a".into(), nets: vec![net.clone()] }]);
    let now = fingerprint(&tree, &board, "all", &[Input { name: "hand".into(), digest: "b".into(), nets: vec![net.clone()] }]);
    let changes = compare(&lock.fingerprint, &now);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].part, "inputs");
    let t = touched(&lock, &now, &changes, 0.2);
    assert_eq!(t.dropped.keys().cloned().collect::<Vec<_>>(), vec![net]);
}

// ─── The route log ───────────────────────────────────────────────────────────

#[test]
fn the_precheck_reads_only_the_events_since_the_replay_in_effect() {
    use crate::tools::route_log::{since_replay, Event};
    let ev = |kind: &str, sha: &str, before: Option<&str>| Event { kind: kind.into(), board_sha256: Some(sha.into()), before_sha256: before.map(str::to_string), nets: vec!["A".into()], job: Some("board".into()), ..Default::default() };
    let events = vec![ev("import", "b", Some("a")), ev("tool", "c", None), ev("replay", "d", Some("c")), ev("tool", "e", None)];
    let (since, nets) = since_replay(events.clone(), "e");
    assert_eq!(since.len(), 2);
    assert_eq!(since[0].kind, "replay");
    assert_eq!(nets, ["A".to_string()].into_iter().collect());
    // The board back before the replay (a restore): the replay is undone.
    let (all, none) = since_replay(events.clone(), "c");
    assert_eq!(all.len(), 4);
    assert!(none.is_empty());
    // A board the log does not know: the last logged state decides.
    assert_eq!(since_replay(events, "zzz").0.len(), 2);
}

// ─── Served, with kicad-cli ─────────────────────────────────────────────────

async fn served() -> crate::mcp::handler::McpHandler {
    handler_with(&kicad_cli(), "ipc:///nonexistent/konnect-pass37.sock").await
}

fn copper_digest(path: &Path) -> String {
    let t = std::fs::read_to_string(path).unwrap();
    copper_sha(copper_items(&konnect_sexp::parse_sexp(&t).unwrap()).iter())
}

/// The standing rule's chained test: save → a clean rebuild (no copper, new
/// KIIDs, another order) → replay → the same copper digest → the pre-check
/// has nothing to do and offers no rung, rip-up or resample.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn save_then_clean_rebuild_then_replay_gives_the_same_copper_and_nothing_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let handler = served().await;
    let copper = copper_digest(&board);
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "note": "test", "accept_drc_findings": true})).await;
    assert!(!err, "{saved}");
    assert_eq!(saved["copper"]["sha256"], copper.as_str());
    let lock_text = std::fs::read_to_string(dir.path().join("m.routelock.json")).unwrap();
    let text = std::fs::read_to_string(&board).unwrap();
    std::fs::write(&board, stripped(&text, 5)).unwrap();
    // The rebuild's route log is gone too.
    let _ = std::fs::remove_dir_all(dir.path().join(".konnect/route-log"));
    let (err, check) = call(&handler, "replay_route_lock", json!({"board": board, "mode": "check"})).await;
    assert!(!err && check["status"] == "would_replay", "{check}");
    let (err, done) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(!err, "{done}");
    assert_eq!(done["status"], "replayed");
    assert_eq!(done["copper"]["board_sha256"], copper.as_str());
    assert_eq!(copper_digest(&board), copper, "the board's copper equals the lock");
    assert_eq!(done["drc"]["new_errors"], 0);
    assert_eq!(std::fs::read_to_string(dir.path().join("m.routelock.json")).unwrap(), lock_text, "the lock is not rewritten");
    let log = crate::tools::route_log::read(&board);
    assert_eq!(log.last().map(|e| e.kind.as_str()), Some("replay"));
    let (err, pre) = call(&handler, "check_routability", json!({"board": board})).await;
    assert!(!err, "{pre}");
    assert!(pre["needs_action"].as_array().is_none_or(|a| a.is_empty()), "{}", pre["needs_action"]);
    assert!(pre["tiebreak"].is_null(), "{}", pre["tiebreak"]);
    assert!(pre["recommendation"].as_str().unwrap().starts_with("Nothing to route"), "{}", pre["recommendation"]);
    assert!(!pre["rip_up_state"]["replayed"].as_array().unwrap().is_empty());
    // The state echoes back through the (closed) previous_state schema.
    let (err, echoed) = call(&handler, "check_routability", json!({"board": board, "previous_state": pre["rip_up_state"].clone()})).await;
    assert!(!err, "{echoed}");
    // Replayed again on the same board: every item is already there.
    let (err, again) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(!err, "{again}");
    assert_eq!((again["items_written"].as_u64(), again["items_already_present"].as_u64()), (Some(0), Some(saved["copper"]["items"].as_u64().unwrap())));
    assert_eq!(copper_digest(&board), copper);
}

/// The changed-board case: a part moved 0.5 mm. Nothing is written, the
/// report names the part and the touched nets with options; the option's
/// apply_args replay the rest, and the pre-check routes only what is left.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_moved_part_is_reported_and_replay_untouched_keeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let handler = served().await;
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "accept_drc_findings": true, "route_seconds": 100})).await;
    assert!(!err, "{saved}");
    let text = std::fs::read_to_string(&board).unwrap();
    let rebuilt = moved(&stripped(&text, 11), "C1", 0.5);
    std::fs::write(&board, &rebuilt).unwrap();
    let (err, report) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(err, "a mismatch is not a replay: {report}");
    assert_eq!(report["status"], "fingerprint_mismatch");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), rebuilt, "nothing written");
    assert_eq!(report["changed_parts"][0]["part"], "footprints");
    assert_eq!(report["changed_parts"][0]["items"][0]["key"], "C1");
    let options = report["options"].as_array().unwrap();
    let untouched = options.iter().find(|o| o["option"] == "replay_untouched").unwrap();
    assert!(options.iter().any(|o| o["option"] == "reroute_all"));
    assert!(untouched["available"] == true && untouched["estimate_s"].as_f64().is_some(), "{untouched}");
    let to_route: BTreeSet<String> = untouched["nets_to_route"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    assert!(!to_route.is_empty());
    // A stale expect_fingerprint is refused.
    let mut stale = untouched["apply_args"].clone();
    stale["expect_fingerprint"] = json!("0000");
    let (err, refused) = call(&handler, "replay_route_lock", stale).await;
    assert!(err, "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), rebuilt);
    // mode check reports without an error.
    let (err, checked) = call(&handler, "replay_route_lock", json!({"board": board, "mode": "check"})).await;
    assert!(!err && checked["status"] == "fingerprint_mismatch", "{checked}");
    let (err, done) = call(&handler, "replay_route_lock", untouched["apply_args"].clone()).await;
    assert!(!err, "{done}");
    assert_eq!(done["status"], "replayed_untouched");
    assert_eq!(done["items_written"], untouched["items_kept"]);
    let (err, pre) = call(&handler, "check_routability", json!({"board": board})).await;
    assert!(!err, "{pre}");
    let open: BTreeSet<String> = pre["rip_up_state"]["open_nets"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    assert!(open.is_subset(&to_route), "open {open:?} beyond {to_route:?}");
    // No replayed net is proposed for a rip-up.
    let replayed: BTreeSet<String> = pre["rip_up_state"]["replayed"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    for a in pre["needs_action"].as_array().unwrap() {
        for n in a["rip_up_args"]["nets"].as_array().into_iter().flatten().chain(a["args"]["nets"].as_array().into_iter().flatten()) {
            assert!(!replayed.contains(n.as_str().unwrap()) || to_route.contains(n.as_str().unwrap()), "{a}");
        }
    }
}

/// Copper already on the board that the lock does not hold: refused, and
/// `replace` rips it first.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn copper_on_the_board_is_refused_unless_replace() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let handler = served().await;
    let copper = copper_digest(&board);
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "accept_drc_findings": true})).await;
    assert!(!err, "{saved}");
    // One unlocked track moved by 1 µm: another item on its net.
    let text = std::fs::read_to_string(&board).unwrap();
    let seg = text.find("(segment").unwrap();
    let start = seg + text[seg..].find("(start ").unwrap() + "(start ".len();
    let num_end = start + text[start..].find(' ').unwrap();
    let x: f64 = text[start..num_end].parse().unwrap();
    let edited = format!("{}{}{}", &text[..start], x + 0.001, &text[num_end..]);
    std::fs::write(&board, &edited).unwrap();
    let (err, refused) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(err, "{refused}");
    assert_eq!(refused["existing_copper"]["items"], 1, "{refused}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), edited);
    // replace alone is refused: it must name the copper it rips.
    let (err, bare) = call(&handler, "replay_route_lock", json!({"board": board, "replace": true})).await;
    assert!(err && bare["message"].as_str().unwrap().contains("expect_foreign_sha"), "{bare}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), edited);
    let sha = refused["would_rip"]["foreign_sha"].as_str().unwrap();
    assert_eq!(refused["would_rip"]["items"], 1);
    let (err, done) = call(&handler, "replay_route_lock", json!({"board": board, "replace": true, "expect_foreign_sha": sha})).await;
    assert!(!err, "{done}");
    assert_eq!((done["items_removed"].as_u64(), done["items_written"].as_u64()), (Some(1), Some(1)));
    assert_eq!(copper_digest(&board), copper);
    assert!(done["checkpoint_before"].as_str().is_some());
}

/// A replay whose copper fails the DRC gate writes nothing.
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_replay_that_fails_drc_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let handler = served().await;
    // The accepted board has a short: a GND track across the whole board.
    let text = std::fs::read_to_string(&board).unwrap();
    let close = text.rfind(')').unwrap();
    let short = format!("{}\t(segment (start 100 100) (end 140 100) (width 0.3) (layer \"F.Cu\") (net \"GND\") (uuid \"aaaaaaaa-0000-0000-0000-000000000001\"))\n{}", &text[..close], &text[close..]);
    std::fs::write(&board, &short).unwrap();
    let (err, refused) = call(&handler, "save_route_lock", json!({"board": board})).await;
    assert!(err, "DRC findings refuse a save: {refused}");
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "accept_drc_findings": true})).await;
    assert!(!err, "{saved}");
    // The rebuild: no copper, and a part moved into... nothing: the same
    // board, but the accepted errors are the lock's; a board with fewer
    // errors before the replay sees them as new.
    let rebuilt = stripped(&short, 2);
    std::fs::write(&board, &rebuilt).unwrap();
    let (err, r) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(err, "{r}");
    assert!(r["drc_trial"]["new_drc_errors"].as_u64().unwrap() > 0, "{r}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), rebuilt, "nothing written");
}

/// F3: a step after the committed write fails (read-back, parse, verify):
/// the reply says the write was committed, names the step, rolls back and
/// says so, and logs a `tool` event (no replay is in effect afterwards).
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_failure_after_the_write_says_committed_rolls_back_and_logs() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let handler = served().await;
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "accept_drc_findings": true})).await;
    assert!(!err, "{saved}");
    let text = std::fs::read_to_string(&board).unwrap();
    let rebuilt = stripped(&text, 4);
    let file = board.canonicalize().unwrap();
    for step in ["read_back", "parse", "verify"] {
        std::fs::write(&board, &rebuilt).unwrap();
        FAULTS.lock().unwrap().insert(file.clone(), step.into());
        let (err, r) = call(&handler, "replay_route_lock", json!({"board": board})).await;
        FAULTS.lock().unwrap().remove(&file);
        assert!(err, "{r}");
        assert_eq!(r["committed"], true, "{r}");
        assert_eq!(r["failed_step"], step, "{r}");
        assert_eq!(r["rolled_back"], true, "{r}");
        let msg = r["message"].as_str().unwrap();
        assert!(!msg.contains("refused") && msg.contains("wrote the board") && msg.contains("Rolled back") && msg.contains(step), "{msg}");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), rebuilt, "the saved file is put back");
        let events = crate::tools::route_log::read(&file);
        let last = events.last().unwrap();
        assert_eq!((last.kind.as_str(), last.tool.as_deref()), ("tool", Some("replay_route_lock")));
        assert_eq!(last.board_sha256.as_deref(), Some(crate::tools::route_log::sha256_hex(&rebuilt).as_str()));
        let (_, nets) = crate::tools::route_log::since_replay(events, &crate::tools::route_log::sha256_hex(&rebuilt));
        assert!(nets.is_empty(), "no replay in effect after a rolled-back failure");
    }
    // A plain replay afterwards works.
    let (err, ok) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(!err, "{ok}");
}

/// A hand-edited lock is refused before anything is read from the board.
#[tokio::test]
async fn a_hand_edited_lock_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board).to_text("m.kicad_pcb");
    let i = lock.find("\"width\":").unwrap() + "\"width\":".len();
    std::fs::write(dir.path().join("m.routelock.json"), format!("{}1{}", &lock[..i], &lock[i..])).unwrap();
    let handler = handler_with("kicad-cli-not-needed", "ipc:///nonexistent/konnect-pass37.sock").await;
    let (err, r) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(err, "{r}");
    assert!(r.to_string().contains("edited"), "{r}");
}

// ─── Fix round F4: replayed nets outside check_routability ─────────────────

fn ses_plan(group: Option<Vec<&str>>, all: &[&str], tracks: Vec<crate::specctra_ses::SesTrack>, vias: Vec<crate::specctra_ses::SesVia>) -> crate::specctra_ses::SesImportPlan {
    crate::specctra_ses::SesImportPlan {
        board_path: String::new(),
        source_sha256: String::new(),
        session_id: String::new(),
        locked_track_count: 0,
        locked_via_count: 0,
        existing_routing_fixed: group.is_some(),
        routing_group: group.map(|g| g.into_iter().map(str::to_string).collect()),
        job_nets: all.iter().map(|n| n.to_string()).collect(),
        refill_zones: false,
        duplicate_wires_dropped: 0,
        degenerate_wires_dropped: 0,
        tracks,
        arcs: Vec::new(),
        vias,
        outside_job: Default::default(),
    }
}

fn ses_track(net: &str, layer: &str, w: f64, a: (f64, f64), b: (f64, f64)) -> crate::specctra_ses::SesTrack {
    crate::specctra_ses::SesTrack { net_name: net.into(), layer: layer.into(), width_mm: w, x1_mm: a.0, y1_mm: a.1, x2_mm: b.0, y2_mm: b.1 }
}

/// F4 / open question 1: an import adds copper only to the job's nets. A
/// session wire on another net that equals board copper (to 0.2 µm, either
/// direction) is a repeat and dropped; any other is an anomaly, never
/// imported. A whole-board job leaves the replayed nets out unless the
/// call's nets name them.
#[test]
fn an_import_adds_copper_only_to_the_jobs_nets() {
    let text = fixture("pass33_module_board_575c5f7.kicad_pcb");
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let seg = copper_items(&tree).into_iter().find(|i| i.kind == "segment" && i.net != "GND").unwrap();
    let via = copper_items(&tree).into_iter().find(|i| i.kind == "via" && i.net != seg.net).unwrap();
    let mm = |p: (i64, i64)| (p.0 as f64 / 1e6, p.1 as f64 / 1e6);
    let (a, b) = (mm(seg.start.unwrap()), mm(seg.end.unwrap()));
    let w = seg.width.unwrap() as f64 / 1e6;
    let layer = seg.layer.clone().unwrap();
    let job = "JOBNET";
    let tracks = || {
        vec![
            ses_track(job, &layer, 0.2, (1.0, 1.0), (2.0, 1.0)),
            // A repeat of the board's copper, reversed and 0.1 µm off.
            ses_track(&seg.net, &layer, w, (b.0 + 0.0001, b.1), a),
            // New copper on the same non-job net: an anomaly.
            ses_track(&seg.net, &layer, w, a, (a.0 + 0.24, a.1)),
            // 0.5 µm off: not a repeat.
            ses_track(&seg.net, &layer, w, (a.0 + 0.0005, a.1), b),
        ]
    };
    let at = mm(via.at.unwrap());
    let vias = || vec![crate::specctra_ses::SesVia { net_name: via.net.clone(), padstack_name: "v".into(), x_mm: at.0, y_mm: at.1, drill_mm: 0.3, size_mm: 0.6 }];
    let all = [job, seg.net.as_str(), via.net.as_str()];
    let mut plan = ses_plan(Some(vec![job]), &all, tracks(), vias());
    plan.restrict_to_job(&text, None, &BTreeSet::new()).unwrap();
    assert_eq!(plan.tracks.len(), 1);
    assert_eq!(plan.tracks[0].net_name, job);
    assert!(plan.vias.is_empty());
    assert_eq!(plan.outside_job.repeats_dropped, 2, "{:?}", plan.outside_job);
    assert_eq!(plan.outside_job.anomalies.len(), 2, "{:?}", plan.outside_job);
    assert!(plan.outside_job.anomalies.iter().all(|x| x["net"] == seg.net.as_str() && x["kind"] == "segment"));
    assert_eq!(plan.outside_job.job, vec![job.to_string()]);
    // Whole-board job, no replay: every net is the job's.
    let mut plan = ses_plan(None, &all, tracks(), vias());
    plan.restrict_to_job(&text, None, &BTreeSet::new()).unwrap();
    assert_eq!((plan.tracks.len(), plan.vias.len()), (4, 1));
    assert_eq!(plan.outside_job.repeats_dropped + plan.outside_job.anomalies.len(), 0);
    // Whole-board job with seg's net replayed: left out, reported.
    let replayed: BTreeSet<String> = [seg.net.clone()].into_iter().collect();
    let mut plan = ses_plan(None, &all, tracks(), vias());
    plan.restrict_to_job(&text, None, &replayed).unwrap();
    assert_eq!((plan.tracks.len(), plan.vias.len()), (1, 1));
    assert_eq!(plan.outside_job.replayed_left_out, vec![seg.net.clone()]);
    assert_eq!((plan.outside_job.repeats_dropped, plan.outside_job.anomalies.len()), (1, 2));
    // ... unless the call's nets name it.
    let mut plan = ses_plan(None, &all, tracks(), vias());
    plan.restrict_to_job(&text, Some(&replayed), &replayed).unwrap();
    assert_eq!(plan.tracks.len(), 4);
    assert!(plan.outside_job.replayed_left_out.is_empty());
}

/// F4 / open question 4: tidy_routes leaves the replayed nets out of its
/// filter by default and lists them; include_replayed keeps them.
#[test]
fn tidy_leaves_the_replayed_nets_alone_unless_asked() {
    use crate::tools::route_quality::without_replayed;
    let text = fixture("pass33_module_board_575c5f7.kicad_pcb");
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let nets: BTreeSet<String> = copper_items(&tree).into_iter().map(|i| i.net).collect();
    let r: BTreeSet<String> = nets.iter().take(2).cloned().collect();
    let set = |v: &[&String]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
    // Whole board: every copper net but the replayed ones.
    let (only, left) = without_replayed(&tree, BTreeSet::new(), &r, false);
    assert_eq!(left, r.iter().cloned().collect::<Vec<_>>());
    assert_eq!(only, nets.difference(&r).cloned().collect());
    // include_replayed, or no replay: the filter as given.
    assert_eq!(without_replayed(&tree, BTreeSet::new(), &r, true), (BTreeSet::new(), vec![]));
    assert_eq!(without_replayed(&tree, BTreeSet::new(), &BTreeSet::new(), false), (BTreeSet::new(), vec![]));
    // Named nets: the replayed ones left out.
    let other = nets.iter().nth(3).unwrap();
    let first = r.iter().next().unwrap();
    assert_eq!(without_replayed(&tree, set(&[first, other]), &r, false), (set(&[other]), vec![first.clone()]));
    // Only replayed nets named: a filter that names no board net.
    let (only, left) = without_replayed(&tree, set(&[first]), &r, false);
    assert_eq!(left, vec![first.clone()]);
    assert!(only.len() == 1 && !nets.contains(only.iter().next().unwrap()));
}

// ─── Fix round: the review's surviving mutations (F11) ─────────────────────

fn keepout_zone(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    format!("\t(zone (net 0) (net_name \"\") (layers \"F.Cu\" \"B.Cu\") (uuid \"cccccccc-0000-0000-0000-00000000000{}\") (name \"ko\") (hatch edge 0.5) (connect_pads (clearance 0)) (min_thickness 0.25) (keepout (tracks not_allowed) (vias not_allowed) (pads allowed) (copperpour not_allowed) (footprints allowed)) (fill (thermal_gap 0.5) (thermal_bridge_width 0.5)) (polygon (pts (xy {x0} {y0}) (xy {x1} {y0}) (xy {x1} {y1}) (xy {x0} {y1}))))\n", (x0 as i64) % 10)
}

fn with_board_item(text: &str, item: &str) -> String {
    let close = text.rfind(')').unwrap();
    format!("{}{item}{}", &text[..close], &text[close..])
}

/// R21, R22: the locked flag and any extra child are part of an item's
/// digest (the lock tells a hand route from an autorouted one).
#[test]
fn the_locked_flag_and_extra_children_are_in_the_item_digest() {
    let t = konnect_sexp::parse_sexp("(kicad_pcb (segment (start 1 1) (end 2 1) (width 0.2) (layer \"F.Cu\") (net \"A\") (uuid \"u\")))").unwrap();
    let base = copper_items(&t).remove(0);
    let mut locked = base.clone();
    locked.locked = true;
    let mut extra = base.clone();
    extra.extra.push("(solder_mask_margin 0)".into());
    assert_ne!(base.sha(), locked.sha());
    assert_ne!(base.sha(), extra.sha());
    assert_ne!(locked.sha(), extra.sha());
    let t2 = konnect_sexp::parse_sexp("(kicad_pcb (segment (start 1 1) (end 2 1) (width 0.2) (layer \"F.Cu\") (locked yes) (net \"A\") (uuid \"v\")))").unwrap();
    assert_eq!(copper_items(&t2).remove(0).sha(), locked.sha(), "parsed (locked yes) is the locked item");
}

/// R6: copper islands join items that touch and only those.
#[test]
fn islands_join_touching_copper_only() {
    let t = konnect_sexp::parse_sexp(
        "(kicad_pcb (segment (start 0 0) (end 1 0) (width 0.2) (layer \"F.Cu\") (net \"G\")) (segment (start 1 0) (end 1 1) (width 0.2) (layer \"F.Cu\") (net \"G\")) (via (at 1 1) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"G\")) (segment (start 5 5) (end 6 5) (width 0.2) (layer \"F.Cu\") (net \"G\")) (segment (start 1 1) (end 1 3) (width 0.2) (layer \"B.Cu\") (net \"G\")))",
    )
    .unwrap();
    let items = copper_items(&t);
    let mut groups: Vec<Vec<usize>> = islands(&items).into_iter().map(|mut g| { g.sort(); g }).collect();
    groups.sort();
    assert_eq!(groups, vec![vec![0, 1, 2, 4], vec![3]]);
}

/// R8, R11: D reads clearances of `.kicad_dru` constraints, and `#`
/// comment lines (also a commented-out rule) change neither D nor the
/// fingerprint.
#[test]
fn d_reads_dru_clearances_and_ignores_comments() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let base = clearance_max(&board).0;
    assert!(base < 1.4, "{base}");
    let dru = std::fs::read_to_string(dir.path().join("m.kicad_dru")).unwrap();
    let fp0 = fp_of(&text, &board, "all", &[]).sha();
    std::fs::write(dir.path().join("m.kicad_dru"), format!("{dru}\n# (rule old (constraint clearance (min 3mm)))\n#(rule x (constraint clearance (min 4mm)))\n")).unwrap();
    assert_eq!(clearance_max(&board).0, base, "a commented-out rule is not read");
    assert_eq!(fp_of(&text, &board, "all", &[]).sha(), fp0, "comments do not change the fingerprint");
    std::fs::write(dir.path().join("m.kicad_dru"), format!("{dru}\n(rule wide (constraint clearance (min 1.5mm)) (condition \"A.NetName == '/X'\"))\n")).unwrap();
    assert!((clearance_max(&board).0 - 1.5).abs() < 1e-9, "{}", clearance_max(&board).0);
}

/// R3: a zone's fill flag (filled or not) is not a change.
#[test]
fn a_zones_fill_flag_is_not_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    assert!(text.contains("(fill yes"));
    let unfilled = text.replace("(fill yes", "(fill");
    assert_eq!(fp_of(&text, &board, "all", &[]).sha(), fp_of(&unfilled, &board, "all", &[]).sha());
}

/// R5 (and F5): a footprint's copper graphic is part of the footprint and
/// one of its shapes, in board coordinates.
#[test]
fn a_footprints_copper_graphic_is_in_its_digest_and_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let anchor = "\t\t(at 111.5 125.4 90)\n";
    assert_eq!(text.matches(anchor).count(), 1);
    let t = text.replacen(anchor, &format!("{anchor}\t\t(fp_poly (pts (xy 0 0) (xy 1 0) (xy 1 1)) (stroke (width 0.1) (type solid)) (fill solid) (layer \"B.Cu\") (uuid \"ffffffff-0000-0000-0000-000000000001\"))\n"), 1);
    let (a, b) = (fp_of(&text, &board, "all", &[]), fp_of(&t, &board, "all", &[]));
    let changes = compare(&a, &b);
    assert_eq!(changes.len(), 1);
    assert_eq!((changes[0].part.as_str(), changes[0].key.as_str()), ("footprints", "C1"));
    let shapes = &changes[0].now.as_ref().unwrap().shapes;
    let g = shapes.iter().find(|s| s.net.is_none() && s.pts.len() == 3).expect("the graphic's shape");
    assert!(g.filled && g.closed && g.layers == vec!["B.Cu".to_string()]);
    assert!(g.pts.iter().all(|p| (p.0 - 111.5).abs() <= 1.01 && (p.1 - 125.4).abs() <= 1.01), "{:?}", g.pts);
    assert!(g.pts.iter().any(|p| (p.0 - 111.5).abs() > 0.5 || (p.1 - 125.4).abs() > 0.5));
}

/// R7: a change near another footprint's pad touches the pad's net, even
/// when that net has no lock copper near the change.
#[test]
fn a_change_near_a_pad_touches_its_net() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let mut lock = lock_of(&text, &board);
    let d = clearance_max(&board).0 + TOUCH_MARGIN_MM;
    // A pad of a net other than GND; its net's copper taken out of the lock.
    let pad = lock.fingerprint.parts["footprints"].iter().flat_map(|i| i.shapes.iter()).find(|s| s.net.as_deref().is_some_and(|n| n != "GND" && !n.is_empty() && lock.nets.contains_key(n))).unwrap().clone();
    let net = pad.net.clone().unwrap();
    lock.nets.remove(&net);
    let (cx, cy) = (pad.pts.iter().map(|p| p.0).sum::<f64>() / pad.pts.len() as f64, pad.pts.iter().map(|p| p.1).sum::<f64>() / pad.pts.len() as f64);
    let t = with_board_item(&text, &keepout_zone(cx - 0.05, cy - 0.05, cx + 0.05, cy + 0.05));
    let now = fp_of(&t, &board, "all", &[]);
    let changes = compare(&lock.fingerprint, &now);
    assert_eq!(changes.len(), 1, "{changes:?}");
    let tt = touched(&lock, &now, &changes, d);
    assert!(tt.nets.get(&net).is_some_and(|w| w.iter().any(|x| x.contains("its pad"))), "{net}: {:?}", tt.nets.get(&net));
}

/// R19: a pour net's island near a change is dropped even when it is on no
/// changed pad; its other islands are kept.
#[test]
fn a_pour_island_near_a_change_is_dropped_and_the_others_kept() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    let d = clearance_max(&board).0 + TOUCH_MARGIN_MM;
    let gnd = &lock.nets["GND"];
    let groups = islands(gnd);
    assert!(groups.len() > 3, "GND has islands: {}", groups.len());
    // A small via island (a keep-out has no pads: only "near a change" can
    // drop it).
    let via = groups.iter().filter(|g| g.len() <= 3).flat_map(|g| g.iter().copied()).find(|&i| gnd[i].kind == "via").expect("a small GND via island");
    let (x, y) = gnd[via].at.map(|(x, y)| (x as f64 / 1e6, y as f64 / 1e6)).unwrap();
    let t = with_board_item(&text, &keepout_zone(x - 0.05, y - 0.05, x + 0.05, y + 0.05));
    let now = fp_of(&t, &board, "all", &[]);
    let changes = compare(&lock.fingerprint, &now);
    let tt = touched(&lock, &now, &changes, d);
    assert!(tt.dropped.get("GND").copied().unwrap_or(0) >= 1, "{:?}", tt.nets.get("GND"));
    assert!(tt.kept.get("GND").is_some_and(|k| k.len() > gnd.len() / 2), "the far islands are kept");
}

/// R14: a replay that leaves a replayed net more unconnected than the lock
/// recorded is refused (the lock's record made to say 0 for a net whose
/// copper leaves one item open, its digest recomputed).
#[tokio::test]
#[ignore = "needs kicad-cli"]
async fn a_replay_leaving_a_net_more_unconnected_than_the_lock_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    // One segment of a signal net taken out: that net is left open.
    let tree = konnect_sexp::parse_sexp(&text).unwrap();
    let seg = copper_items(&tree).into_iter().find(|i| i.kind == "segment" && i.net.starts_with('/') && !i.locked).unwrap();
    let uuid = seg.uuid.clone().unwrap();
    let at = text.find(&format!("(uuid \"{uuid}\")")).unwrap();
    let start = text[..at].rfind("(segment").unwrap();
    let end = at + text[at..].find(")\n").unwrap() + 2;
    let end = end + text[end..].find(")\n").unwrap() + 2;
    let open = format!("{}{}", &text[..start], &text[end..]);
    konnect_sexp::parse_sexp(&open).expect("still a board");
    std::fs::write(&board, &open).unwrap();
    let handler = served().await;
    let (err, saved) = call(&handler, "save_route_lock", json!({"board": board, "accept_drc_findings": true})).await;
    assert!(!err, "{saved}");
    let path = dir.path().join("m.routelock.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let was = v["drc"]["unconnected_by_net"][&seg.net].as_u64().unwrap_or(0);
    assert!(was > 0, "the lock records {} open: {}", seg.net, v["drc"]);
    v["drc"]["unconnected_by_net"][&seg.net] = json!(0);
    v["lock_sha256"] = json!(body_sha(&v));
    std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    let rebuilt = stripped(&open, 3);
    std::fs::write(&board, &rebuilt).unwrap();
    let (err, r) = call(&handler, "replay_route_lock", json!({"board": board})).await;
    assert!(err, "{r}");
    assert!(r["incomplete_nets"].as_array().is_some_and(|a| a.iter().any(|x| x.as_str().unwrap().starts_with(&seg.net))), "{r}");
    assert_eq!(std::fs::read_to_string(&board).unwrap(), rebuilt, "nothing written");
}

/// Fix round (eth shrunk outline): a pair or skew group is kept or
/// dropped whole, also through chained groups.
#[test]
fn a_pair_is_kept_or_dropped_whole() {
    let dir = tempfile::tempdir().unwrap();
    let board = module_board(dir.path());
    let text = std::fs::read_to_string(&board).unwrap();
    let lock = lock_of(&text, &board);
    let nets: Vec<String> = lock.nets.keys().filter(|n| *n != "GND").take(4).cloned().collect();
    let mut t = Touched::default();
    for n in &nets {
        t.kept.insert(n.clone(), lock.nets[n].iter().map(CopperItem::sha).collect());
    }
    t.kept.remove(&nets[0]);
    t.dropped.insert(nets[0].clone(), 1);
    let g = |a: &str, b: &str| (BTreeSet::from([a.to_string(), b.to_string()]), "test pair");
    close_groups(&mut t, &lock, &[g(&nets[0], &nets[1]), g(&nets[1], &nets[2])]);
    for n in &nets[..3] {
        assert_eq!(t.dropped.get(n), Some(&lock.nets[n].len()), "{n}");
        assert!(!t.kept.contains_key(n));
    }
    assert!(t.nets[&nets[2]][0].contains("pair or skew group"));
    assert!(t.kept.contains_key(&nets[3]) && !t.dropped.contains_key(&nets[3]), "an unrelated net stays kept");
}
