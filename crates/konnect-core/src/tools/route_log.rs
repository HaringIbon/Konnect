//! The routing record behind `check_routability`'s rip-up memory (Pass 27
//! review P2, re-review R1/R2): what the tools actually did, kept with the
//! project's per-board state so it survives restarts and a caller that
//! forgets to echo `previous_state`.
//!
//! **Where:** `<board dir>/.konnect/route-log/<board stem>.json`, beside
//! Konnect's checkpoints (`.konnect/checkpoints/`). The directory carries its
//! own `.gitignore` (`*`), so the log never shows as an untracked file and
//! the user's own `.gitignore` is never touched.
//!
//! **What:** the last [`MAX_EVENTS`] events:
//! - `precheck`: what `check_routability` saw (open nets, blocked nets, the
//!   rip-up it proposed, its round, its scope: the whole board or a group);
//! - `rip_up`: the nets `rip_up_nets` actually deleted copper of;
//! - `import`: the nets `apply_specctra_ses` imported, and those still open;
//! - `tool`: another Konnect tool call that may have changed the board.
//!
//! Every event that can carries the board's hash after it (`board_sha256`).
//! A board on disk that matches no logged state, with no logged call to
//! explain the change (a hand edit, a checkout, another board copied over),
//! makes the memory stale: the pre-check starts fresh and says so.
//!
//! Writes are read-modify-write under an advisory lock file (create-new,
//! retried; a lock older than [`LOCK_STALE`] is broken), then atomic.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(crate) const MAX_EVENTS: usize = 50;
const LOCK_STALE: Duration = Duration::from_secs(10);
const LOCK_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Event {
    /// `precheck`, `rip_up`, `import` or `tool`.
    pub kind: String,
    #[serde(default)]
    pub at_unix: u64,
    /// SHA-256 of the board text (whitespace-normalised) the event saw
    /// (pre-check) or left (rip-up, import); `None` when it is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_sha256: Option<String>,
    /// `tool`: the tool's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// `precheck`: `board`, or `group:<nets and classes>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// `rip_up`: nets whose copper was deleted. `import`: nets imported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<String>,
    /// `precheck`: open demand nets; `import`: nets still open after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_nets: Vec<String>,
    /// `precheck`: nets whose airwires were blocked on every layer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_nets: Vec<String>,
    /// `precheck`: the rip-up it proposed (not what was done).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposed: Vec<String>,
    /// `precheck`: nets ripped or routed in earlier rounds, carried forward.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<String>,
    #[serde(default)]
    pub round: u64,
    /// KiCad undo entries the call added (`None`: not known), and the
    /// newest one's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_entries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_last_entry: Option<String>,
    /// `rip_up`, `import`: the checkpoint (`checkpoint_board` id) taken of
    /// the board just before the call (Pass 28, F2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    /// `precheck`: nets whose rip-up and reroute were tried from this exact
    /// board state and did not help (a round undone back to it; Pass 28, F1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tried: Vec<String>,
}

/// `<board dir>/.konnect/route-log/<stem>.json` (the board path resolved
/// when it exists, so every tool names the same log).
pub(crate) fn log_path(board: &Path) -> PathBuf {
    let board = board.canonicalize().unwrap_or_else(|_| board.to_path_buf());
    let stem = board.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    log_dir(&board).join(format!("{stem}.json"))
}

fn log_dir(board: &Path) -> PathBuf {
    board.parent().unwrap_or(Path::new(".")).join(".konnect").join("route-log")
}

/// SHA-256 of the board's canonical token form (Pass 28, F3): parentheses,
/// quoted strings and atoms as tokens, so layout differences vanish (the
/// saved file writes `0)` and `)` on two lines where KiCad's live text writes
/// `0))`), and without the `(version …)`, `(generator …)` and
/// `(generator_version …)` that KiCad's live text repeats inside every
/// footprint and the file writes only at the top. The saved file and the
/// live text of one state hash the same (tested on a real pair).
pub(crate) fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    for token in canonical_tokens(text) {
        hasher.update(token.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

fn canonical_tokens(text: &str) -> Vec<&str> {
    // Tokenise.
    let bytes = text.as_bytes();
    let mut tokens: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b')' => {
                tokens.push(&text[i..i + 1]);
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(bytes.len());
                tokens.push(&text[start..i]);
            }
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                let start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'(' | b')' | b'"') {
                    i += 1;
                }
                tokens.push(&text[start..i]);
            }
        }
    }
    // Drop the live-only per-footprint header lists.
    let mut out = Vec::with_capacity(tokens.len());
    let mut heads: Vec<&str> = Vec::new();
    let mut k = 0;
    while k < tokens.len() {
        match tokens[k] {
            "(" => {
                let head = tokens.get(k + 1).copied().unwrap_or("");
                if heads.last() == Some(&"footprint") && matches!(head, "version" | "generator" | "generator_version") {
                    let mut depth = 0usize;
                    while k < tokens.len() {
                        match tokens[k] {
                            "(" => depth += 1,
                            ")" => depth -= 1,
                            _ => {}
                        }
                        k += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    continue;
                }
                heads.push(head);
                out.push("(");
            }
            ")" => {
                heads.pop();
                out.push(")");
            }
            t => out.push(t),
        }
        k += 1;
    }
    out
}

pub(crate) fn read(board: &Path) -> Vec<Event> {
    std::fs::read_to_string(log_path(board)).ok().and_then(|t| serde_json::from_str::<Vec<Event>>(&t).ok()).unwrap_or_default()
}

pub(crate) fn exists(board: &Path) -> bool {
    log_path(board).is_file()
}

struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn lock(path: &Path) -> anyhow::Result<Lock> {
    let lock = path.with_extension("json.lock");
    let start = std::time::Instant::now();
    loop {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(_) => return Ok(Lock(lock)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let old = std::fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
                if old.is_some_and(|age| age > LOCK_STALE) {
                    let _ = std::fs::remove_file(&lock);
                    continue;
                }
                if start.elapsed() > LOCK_WAIT {
                    anyhow::bail!("the route log is locked by another Konnect process ({})", lock.display());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(anyhow::anyhow!("lock {}: {e}", lock.display())),
        }
    }
}

/// Ensure `<dir>/.gitignore` ignores the directory, itself included
/// (`*`). Only that file is written; the user's own `.gitignore` and the rest
/// of `.konnect/` are left alone.
pub(crate) fn ensure_ignored(dir: &Path, what: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("create {}: {e}", dir.display()))?;
    let ignore = dir.join(".gitignore");
    let text = std::fs::read_to_string(&ignore).unwrap_or_default();
    if !text.lines().any(|l| l.trim() == "*") {
        let body = format!("# {what}: local state, never committed.\n*\n{text}");
        konnect_sexp::writer::write_atomic(&ignore, &body).map_err(|e| anyhow::anyhow!("write {}: {e}", ignore.display()))?;
    }
    Ok(())
}

/// Append one event (the log keeps the last [`MAX_EVENTS`]), under the lock.
/// A failure is returned, never fatal to the tool that called it.
pub(crate) fn append(board: &Path, mut event: Event) -> anyhow::Result<()> {
    if event.at_unix == 0 {
        event.at_unix = SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    }
    let path = log_path(board);
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    std::fs::create_dir_all(&dir).map_err(|e| anyhow::anyhow!("create {}: {e}", dir.display()))?;
    ensure_ignored(&dir, "Konnect's route logs (check_routability's rip-up memory)")?;
    let _guard = lock(&path)?;
    let mut events = read(board);
    events.push(event);
    let start = events.len().saturating_sub(MAX_EVENTS);
    let text = serde_json::to_string_pretty(&events[start..])?;
    konnect_sexp::writer::write_atomic(&path, &text).map_err(|e| anyhow::anyhow!("write {}: {e}", path.display()))?;
    Ok(())
}

/// Tools that take a `board` and never change it (Pass 28, Low 1: an
/// explicit list, not name prefixes), and the two that log themselves. A
/// tool missing here is checked after its call: logged only if the board's
/// hash changed, so a missing entry costs one board read, never a wrong log.
const NOT_LOGGED: &[&str] = &[
    "rip_up_nets", "apply_specctra_ses", "check_routability",
    "audit_manufacturing", "check_clearance", "checkpoint_board", "diff_board", "estimate_cost",
    "export_3d", "export_dxf", "export_gencad", "export_gerber", "export_ipc2581", "export_manufacturing_package",
    "export_netlist", "export_odb", "export_pdf", "export_position_file", "export_specctra_dsn", "export_svg",
    "find_component", "get_board_2d_view", "get_board_extents", "get_board_info", "get_board_stackup",
    "get_component_list", "get_component_pads", "get_design_rules", "get_layer_list", "get_netclasses",
    "get_nets_list", "get_pad_position", "get_predefined_sizes", "list_board_footprint_graphics",
    "plan_bga_fanout", "plan_specctra_ses_import", "query_traces", "render_board_png", "run_design_review",
    "score_placement", "set_active_layer",
];

/// KiCad undo entries a call's response says it added: an explicit count
/// (`undo_entries`, `drc_gate.undo_entries`, `undo.entries_added`), else the
/// `undo` text ("nothing changed" 0, "one KiCad undo step" or "Ctrl-Z
/// reverses" 1), else the tool (`refill_zones`: KiCad adds "Fill Zone(s)").
/// `None` when nothing says (Pass 28, F2).
pub(crate) fn undo_entries_of(name: &str, result: &Value) -> Option<usize> {
    for count in [&result["undo_entries"], &result["drc_gate"]["undo_entries"], &result["undo"]["entries_added"]] {
        if let Some(n) = count.as_u64() {
            return Some(n as usize);
        }
    }
    if let Some(text) = result["undo"].as_str().map(str::to_ascii_lowercase) {
        if text.contains("nothing changed") {
            return Some(0);
        }
        if text.contains("one kicad undo step") || text.contains("ctrl-z reverses") {
            return Some(1);
        }
    }
    if result["drc_gate"].is_object() {
        return Some(1);
    }
    match name {
        "refill_zones" if result["method"] == "ipc" => Some(1),
        _ => None,
    }
}

/// After a successful tool call on a board that has a route log: the
/// board's hash after it (the live text when KiCad holds the board, else the
/// saved file). A call that changed the board is logged as a `tool` event
/// with that hash and its undo entries, so its change is explained and a
/// later hand edit is not (Pass 28, Low 1). Unchanged boards, dry runs and
/// listed read-only tools add nothing.
pub(crate) async fn note_tool_call(ctx: &crate::tools::ToolContext, name: &str, args: &Value, result: &Value) {
    if NOT_LOGGED.contains(&name) || args["dry_run"].as_bool() == Some(true) {
        return;
    }
    let Some(board) = args["board"].as_str().filter(|b| b.ends_with(".kicad_pcb")) else { return };
    let board = PathBuf::from(board);
    if !exists(&board) {
        return;
    }
    let live = crate::tools::with_board_ipc_classified(ctx, &board, |client, document| client.save_document_to_string_in(document)).await;
    let text = match live {
        Ok(Ok(text)) => Some(text),
        _ => konnect_sexp::writer::read_consistent(&board).ok(),
    };
    let Some(text) = text else { return };
    let sha = sha256_hex(&text);
    let events = read(&board);
    if events.iter().rev().find_map(|e| e.board_sha256.as_deref()) == Some(sha.as_str()) {
        return;
    }
    let _ = append(&board, Event { kind: "tool".into(), tool: Some(name.to_string()), board_sha256: Some(sha), undo_entries: undo_entries_of(name, result), ..Default::default() });
}

/// The state the pre-check reads, from the events since its last call in
/// the same `scope`: the `previous_state` shape plus `rerouted` (an import
/// happened since), the undo route of the calls since, and `source`.
/// `None` when this scope has no pre-check yet. When the board matches no
/// logged state and no logged call explains the change, the memory is
/// stale: `source: "route_log_stale"` with a note and no memory.
pub(crate) fn state_since_last_precheck(events: &[Event], board_sha256: &str, scope: &str) -> Option<Value> {
    // The board's place in the log, from every event (any scope): the latest
    // event with a hash must match it. If an earlier one does (an undo back
    // to a logged state), rewind there and keep what was tried after it
    // (Pass 28, F1). Otherwise a call after the latest hash may explain the
    // change; else the log is stale.
    if let Some(k) = events.iter().rposition(|e| e.board_sha256.is_some()) {
        if events[k].board_sha256.as_deref() != Some(board_sha256) {
            if let Some(j) = events.iter().rposition(|e| e.board_sha256.as_deref() == Some(board_sha256)) {
                return rewound(events, j, scope);
            }
            let explained = k + 1 < events.len();
            if !explained {
                let short = &events[k].board_sha256.as_deref().unwrap_or("")[..12.min(events[k].board_sha256.as_deref().unwrap_or("").len())];
                return Some(json!({
                    "source": "route_log_stale",
                    "round": 0,
                    "rerouted": false,
                    "stale_note": format!(
                        "the board matches no state in the route log (the last was after a {} call, hash {short}…) and no logged Konnect call explains the change (a hand edit, a checkout, or another board at this path): the rip-up memory starts fresh",
                        events[k].tool.as_deref().unwrap_or(match events[k].kind.as_str() { "rip_up" => "rip_up_nets", "import" => "apply_specctra_ses", "precheck" => "check_routability", other => other })
                    ),
                }));
            }
        }
    }
    let same_scope = |e: &Event| e.kind == "precheck" && e.scope.as_deref().unwrap_or("board") == scope;
    let last = events.iter().rposition(same_scope)?;
    let p = &events[last];
    // Back in a state logged before the last pre-check, through a logged
    // call (restore_checkpoint, or calls that undid the round): rewind too.
    if p.board_sha256.as_deref() != Some(board_sha256) {
        if let Some(j) = events[..last].iter().rposition(|e| e.board_sha256.as_deref() == Some(board_sha256)) {
            return rewound(events, j, scope);
        }
    }
    let after = &events[last + 1..];
    let ripped: BTreeSet<String> = after.iter().filter(|e| e.kind == "rip_up").flat_map(|e| e.nets.iter().cloned()).collect();
    let routed: BTreeSet<String> = after.iter().filter(|e| e.kind == "import").flat_map(|e| e.nets.iter().cloned()).collect();
    let rerouted = after.iter().any(|e| e.kind == "import");
    let mut earlier: BTreeSet<String> = p.earlier.iter().cloned().collect();
    earlier.extend(ripped.iter().cloned());
    let unchanged = p.board_sha256.as_deref() == Some(board_sha256);
    Some(json!({
        "source": "route_log",
        "round": p.round,
        "open_nets": p.open_nets,
        "blocked_nets": p.blocked_nets,
        "ripped": earlier,
        "ripped_since": ripped,
        "then_route_group": routed,
        "rerouted": rerouted,
        "calls_since": calls(after),
        // What was tried from this state stays with it while the board is
        // in it (F1).
        "tried": if unchanged { p.tried.clone() } else { Vec::new() },
        "board_unchanged_since_last_precheck": unchanged,
    }))
}

/// The calls after a pre-check that changed the board, with their undo
/// entries and the checkpoint taken before them.
fn calls(after: &[Event]) -> Vec<Value> {
    after
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "rip_up" | "import" | "tool"))
        .map(|e| {
            let call = e.tool.clone().unwrap_or_else(|| match e.kind.as_str() {
                "rip_up" => "rip_up_nets".into(),
                "import" => "apply_specctra_ses".into(),
                other => other.into(),
            });
            json!({"call": call, "undo_entries": e.undo_entries, "last_entry": e.undo_last_entry, "checkpoint": e.checkpoint})
        })
        .collect()
}

/// The board is back in the state of event `j` (an undo, a restore): the
/// last pre-check of `scope` at or before it gives the open and blocked
/// nets; every net ripped or imported after it was tried from this state
/// and is remembered as `tried`, so the same proposal is not made again.
fn rewound(events: &[Event], j: usize, scope: &str) -> Option<Value> {
    let same_scope = |e: &Event| e.kind == "precheck" && e.scope.as_deref().unwrap_or("board") == scope;
    let base = events[..=j].iter().rposition(same_scope);
    let after = &events[j + 1..];
    let mut tried: BTreeSet<String> = base.map(|b| events[b].tried.iter().cloned().collect()).unwrap_or_default();
    tried.extend(after.iter().filter(|e| matches!(e.kind.as_str(), "rip_up" | "import")).flat_map(|e| e.nets.iter().cloned()));
    let p = base.map(|b| &events[b]);
    let note = format!(
        "the board is back in a state the route log knows (after a {} call{}): the round(s) since were undone. {} net(s) ripped or rerouted from this state ({}) are not proposed again",
        events[j].tool.as_deref().unwrap_or(match events[j].kind.as_str() { "rip_up" => "rip_up_nets", "import" => "apply_specctra_ses", "precheck" => "check_routability", other => other }),
        if after.is_empty() { String::new() } else { format!("; {} later event(s) undone", after.len()) },
        tried.len(),
        tried.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
    );
    Some(json!({
        "source": "route_log_rewound",
        "round": p.map_or(0, |p| p.round),
        "open_nets": p.map(|p| p.open_nets.clone()).unwrap_or_default(),
        "blocked_nets": p.map(|p| p.blocked_nets.clone()).unwrap_or_default(),
        "ripped": p.map(|p| p.earlier.clone()).unwrap_or_default(),
        "ripped_since": [],
        "then_route_group": [],
        "rerouted": false,
        "calls_since": [],
        "tried": tried,
        "rewind_note": note,
        "board_unchanged_since_last_precheck": p.is_some_and(|p| events[j].board_sha256 == p.board_sha256),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, nets: &[&str]) -> Event {
        Event { kind: kind.into(), nets: nets.iter().map(|s| s.to_string()).collect(), ..Event::default() }
    }

    fn pre(sha: &str, scope: Option<&str>) -> Event {
        Event { kind: "precheck".into(), open_nets: vec!["N".into()], blocked_nets: vec!["N".into()], proposed: vec!["X".into(), "Y".into()], round: 1, board_sha256: Some(sha.into()), scope: scope.map(str::to_string), ..Event::default() }
    }

    #[test]
    fn the_saved_file_and_kicads_live_text_of_one_state_hash_the_same() {
        // A real pair from the Fable review's live run (the same state as the
        // saved file and as KiCad's SaveDocumentToString), cut to three
        // footprints and two segments: they differ in layout (`0)` / `)` on
        // two lines against `0))`) and in the live per-footprint
        // version/generator lists.
        const SAVED: &str = include_str!("../../tests/fixtures/live_vs_saved_saved.kicad_pcb");
        const LIVE: &str = include_str!("../../tests/fixtures/live_vs_saved_live.kicad_pcb");
        assert_ne!(SAVED, LIVE);
        let words = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_ne!(words(SAVED), words(LIVE), "the Pass 27 hash told them apart");
        assert_eq!(sha256_hex(SAVED), sha256_hex(LIVE));
        // A real change still changes it, and the top-level version counts.
        assert_ne!(sha256_hex(SAVED), sha256_hex(&SAVED.replacen("(width 0.2)", "(width 0.25)", 1)));
        assert_ne!(sha256_hex("(kicad_pcb (version 1))"), sha256_hex("(kicad_pcb (version 2))"));
        assert_eq!(sha256_hex("(a (footprint \"x\" (version 1) (generator \"pcbnew\") (at 0 0)))"), sha256_hex("(a\n\t(footprint \"x\"\n\t\t(at 0 0)\n\t)\n)"));
    }

    #[test]
    fn state_comes_from_what_happened_since_the_last_precheck() {
        assert!(state_since_last_precheck(&[], "x", "board").is_none());
        let p = pre("a", None);
        // Nothing done since: not a reroute.
        let s = state_since_last_precheck(&[p.clone()], "a", "board").unwrap();
        assert_eq!((s["rerouted"].as_bool(), s["board_unchanged_since_last_precheck"].as_bool()), (Some(false), Some(true)));
        assert_eq!(s["ripped"], json!([]), "proposed is not ripped");
        // Ripped X only (not Y), then an import of X: a reroute. The round
        // is the last pre-check's; the pre-check adds one per reroute.
        let mut rip = ev("rip_up", &["X"]);
        rip.board_sha256 = Some("b".into());
        rip.undo_entries = Some(1);
        let mut import = ev("import", &["X"]);
        import.board_sha256 = Some("c".into());
        import.undo_entries = Some(2);
        let s = state_since_last_precheck(&[p, rip, import], "c", "board").unwrap();
        assert_eq!((s["rerouted"].as_bool(), s["round"].as_u64()), (Some(true), Some(1)));
        assert_eq!(s["ripped"], json!(["X"]));
        assert_eq!(s["then_route_group"], json!(["X"]));
        assert_eq!(s["source"], "route_log");
        assert_eq!(s["calls_since"].as_array().unwrap().iter().map(|c| c["undo_entries"].as_u64().unwrap()).sum::<u64>(), 3);
        assert_eq!(s["ripped_since"], json!(["X"]));
    }

    #[test]
    fn a_board_no_logged_call_explains_makes_the_log_stale() {
        let p = pre("a", None);
        // Same board: fresh.
        assert_eq!(state_since_last_precheck(&[p.clone()], "a", "board").unwrap()["source"], "route_log");
        // Changed, nothing logged since: stale (hand edit, checkout).
        let s = state_since_last_precheck(&[p.clone()], "z", "board").unwrap();
        assert_eq!(s["source"], "route_log_stale");
        assert!(s["stale_note"].as_str().unwrap().contains("starts fresh"));
        // Changed after a rip-up whose hash is known: stale unless a later
        // call explains it.
        let mut rip = ev("rip_up", &["X"]);
        rip.board_sha256 = Some("b".into());
        assert_eq!(state_since_last_precheck(&[p.clone(), rip.clone()], "z", "board").unwrap()["source"], "route_log_stale");
        assert_eq!(state_since_last_precheck(&[p.clone(), rip.clone()], "b", "board").unwrap()["source"], "route_log");
        let fan = Event { kind: "tool".into(), tool: Some("fanout_to_plane".into()), ..Event::default() };
        assert_eq!(state_since_last_precheck(&[p, rip, fan], "z", "board").unwrap()["source"], "route_log", "a Konnect call explains it");
    }

    #[test]
    fn an_undo_back_to_a_logged_state_rewinds_and_remembers_what_was_tried() {
        // precheck at A, rip X+Y (B), import (C), precheck at C, then the user
        // undoes back to A.
        let p = pre("a", None);
        let mut rip = ev("rip_up", &["X", "Y"]);
        rip.board_sha256 = Some("b".into());
        let mut import = ev("import", &["X", "Y", "Z"]);
        import.board_sha256 = Some("c".into());
        let mut p2 = pre("c", None);
        p2.round = 2;
        p2.open_nets = vec!["M".into(), "N".into()];
        let events = vec![p, rip, import, p2];
        let s = state_since_last_precheck(&events, "a", "board").unwrap();
        assert_eq!(s["source"], "route_log_rewound");
        assert_eq!(s["open_nets"], json!(["N"]), "the state before the round");
        assert_eq!(s["tried"], json!(["X", "Y", "Z"]));
        assert_eq!(s["rerouted"], false);
        assert!(s["rewind_note"].as_str().unwrap().contains("not proposed again"));
        // The pre-check at the rewound state logs `tried`; the next call in
        // the same state keeps it, a new state drops it.
        let mut p3 = pre("a", None);
        p3.tried = vec!["X".into(), "Y".into(), "Z".into()];
        let mut events = events;
        events.push(p3);
        assert_eq!(state_since_last_precheck(&events, "a", "board").unwrap()["tried"], json!(["X", "Y", "Z"]));
        // Undo again to A after another round from A: still remembered.
        let mut rip2 = ev("rip_up", &["W"]);
        rip2.board_sha256 = Some("d".into());
        events.push(rip2);
        let again = state_since_last_precheck(&events, "a", "board").unwrap();
        assert_eq!(again["tried"], json!(["W", "X", "Y", "Z"]));
    }

    #[test]
    fn group_and_board_prechecks_compare_like_with_like() {
        let board = pre("a", None);
        let mut group = pre("a", Some("group:nets=/A"));
        group.open_nets = vec!["/A".into()];
        let events = [board, group];
        assert_eq!(state_since_last_precheck(&events, "a", "board").unwrap()["open_nets"], json!(["N"]));
        assert_eq!(state_since_last_precheck(&events, "a", "group:nets=/A").unwrap()["open_nets"], json!(["/A"]));
        assert!(state_since_last_precheck(&events, "a", "group:nets=/B").is_none());
    }

    #[test]
    fn the_log_lives_in_dot_konnect_ignored_and_keeps_the_last_events() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb)").unwrap();
        for i in 0..(MAX_EVENTS + 5) {
            append(&board, ev("rip_up", &[&format!("N{i}")])).unwrap();
        }
        let events = read(&board);
        assert_eq!(events.len(), MAX_EVENTS);
        assert_eq!(events.last().unwrap().nets, vec![format!("N{}", MAX_EVENTS + 4)]);
        let dir = dir.path().canonicalize().unwrap();
        assert_eq!(log_path(&board), dir.join(".konnect/route-log/b.json"));
        assert!(!dir.join("b.konnect-route-log.json").exists(), "nothing beside the board");
        let ignore = std::fs::read_to_string(dir.join(".konnect/route-log/.gitignore")).unwrap();
        assert!(ignore.lines().any(|l| l == "*"));
        assert!(!dir.join(".gitignore").exists() && !dir.join(".konnect/.gitignore").exists(), "no other .gitignore is written");
        assert!(!dir.join(".konnect/route-log/b.json.lock").exists(), "the lock is released");
    }

    #[test]
    fn concurrent_appends_lose_no_event() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("c.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb)").unwrap();
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let board = board.clone();
                std::thread::spawn(move || {
                    for i in 0..5 {
                        append(&board, ev("rip_up", &[&format!("T{t}N{i}")])).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(read(&board).len(), 20);
    }

    #[test]
    fn undo_entries_come_from_what_each_response_says() {
        assert_eq!(undo_entries_of("rip_up_nets", &json!({"undo": "one KiCad undo step ('Rip up nets')"})), Some(1));
        assert_eq!(undo_entries_of("x", &json!({"undo": "nothing changed"})), Some(0));
        assert_eq!(undo_entries_of("apply_specctra_ses", &json!({"undo": {"entries_added": 3, "last_entry": "x"}})), Some(3));
        assert_eq!(undo_entries_of("fanout_to_plane", &json!({"drc_gate": {"undo_entries": 2}})), Some(2));
        assert_eq!(undo_entries_of("fanout_to_plane", &json!({"drc_gate": {"ran": true}})), Some(1));
        assert_eq!(undo_entries_of("refill_zones", &json!({"method": "ipc", "zones_refilled": true})), Some(1), "KiCad adds 'Fill Zone(s)'");
        assert_eq!(undo_entries_of("move_component", &json!({"success": true})), None);
    }

    #[test]
    fn read_only_tools_are_listed_by_name() {
        for name in ["render_board_png", "plan_specctra_ses_import", "set_active_layer", "plan_bga_fanout", "check_routability"] {
            assert!(NOT_LOGGED.contains(&name), "{name}");
        }
        for name in ["fanout_to_plane", "refill_zones", "route_path", "restore_checkpoint", "run_drc"] {
            assert!(!NOT_LOGGED.contains(&name), "{name}");
        }
    }
}
