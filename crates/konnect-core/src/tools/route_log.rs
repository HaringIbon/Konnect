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
//! - `export` (Pass 35): an `export_specctra_dsn` job (whole board or
//!   group, its `order_seed`, the DSN's hash, the board it read in
//!   `exported_sha256`); it reads the board only ([`reads_only`]);
//! - `tool`: another Konnect tool call that may have changed the board;
//! - `replay` (Pass 37): `replay_route_lock` wrote a route lock's copper
//!   (`nets`: the replayed nets, `open_nets`: the lock's nets left to
//!   route, `before_sha256`, `checkpoint`). The memory before a replay in
//!   effect is not read ([`since_replay`]): the replayed copper is the
//!   accepted copper, a new start for the pre-check and its ladder;
//! - `pin_swap`: an applied `apply_pin_swaps` (Pass 29), with the board's
//!   hash before and after and the swap, so a swap undone back to its
//!   starting state is remembered as tried from it ([`tried_swaps`]).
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
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Pass 35: 200 (was 50). The ladder's memory is derived from the window,
/// and a run that follows the advice through `RESAMPLE_CAP` whole-board
/// resamples logs about 8–10 events per sample (pre-checks, restore,
/// exports, imports, a grouped rung): the chained test
/// `a_precheck_between_the_restore_and_the_export_keeps_the_resample_in_progress`
/// re-offered a rung already run on the same basis once its events left a
/// 50-event window. Events are 0.5–2 KB (eth board log 2026-12-03), so the
/// log stays a few hundred KB.
pub(crate) const MAX_EVENTS: usize = 200;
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
    /// `precheck` with `tried`: what that memory depends on (Pass 28 review
    /// M3), so it can outlive an unrelated edit: the open and blocked nets,
    /// and per open, blocked or tried net its copper and its pads' places
    /// (`routability::tried_basis`). Internal, never in a response.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tried_basis: BTreeMap<String, String>,
    /// `pin_swap` (Pass 29): the board's hash before the swap, so a return
    /// to that state (a restore, Ctrl-Z) marks the swap as tried from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    /// `pin_swap`: the applied swap, as `optimise::swap_key` writes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub swaps: Vec<String>,
    /// `pin_swap` (Pass 32 #8): per moved net, the pads (`REF.PAD`) it left.
    /// Kept as `pin_swap_history` (hashes dropped) once the event falls out
    /// of the window, so the pin-swap advice remembers every applied swap.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub left: BTreeMap<String, Vec<String>>,
    /// `precheck` (Pass 34 review M1/M2): the tiebreak rungs it offered,
    /// each with its basis on this board (`routability::ladder`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rungs_offered: Vec<RungRecord>,
    /// `precheck`: the basis on this board of every rung the ladder knows
    /// (key → basis), so a tried rung's end basis is the one its import left.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rung_bases: BTreeMap<String, String>,
    /// `import` (Pass 34 final check N1): per rung offered since the
    /// previous import (key → basis), its basis on the board this import
    /// left (`ladder::import_end_bases`). The end basis is known here and
    /// nowhere later: a refill, a save or a pre-check that never sees this
    /// exact board hash must not lose it. Empty when the board after the
    /// import could not be read (then the first pre-check that saw the
    /// import's hash gives it, as before).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rung_end_bases: BTreeMap<String, String>,
    /// `precheck` (Pass 34 re-check RN1): per known rung, its basis without
    /// the copper of the rip sets this pre-check offers (pads of every net
    /// kept): what the ladder's own next step may change and nothing else.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rung_kept_bases: BTreeMap<String, String>,
    /// `import` (RN1): the same, on the board just before the import (what
    /// its before-import checkpoint holds), with the rip sets of the step's
    /// offering pre-check. Equal to that pre-check's `rung_kept_bases` when
    /// nothing but the step's own rip-up touched the rung's nets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rung_before_bases: BTreeMap<String, String>,
    /// `precheck` (re-check 2, RN3): per net of the rip sets it offers, its
    /// copper items (`ladder::copper_items`). `import`: the same nets (the
    /// step's offering pre-check's rip sets) on the board just before it. A
    /// rip-up only removes copper, so the second must be a subset of the
    /// first; new copper on a rip net is a hand edit inside the step.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rip_copper: BTreeMap<String, Vec<String>>,
    /// `import` (Pass 35 review M2): per rung offered since the previous
    /// import, the digest of the rest of the job on the board just before
    /// it (`ladder::rest_basis`: every other net's copper and pads). A rung
    /// record of another whole-board sample holds only where the rest is
    /// this one again (the same job, byte for byte in what Freerouting sees).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rung_rest_bases: BTreeMap<String, String>,
    /// `export`, `import` (Pass 35): the job's routing-order sample
    /// (`export_specctra_dsn.order_seed`; 0 or absent: canonical). The import
    /// reads it from the job's manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_seed: Option<u64>,
    /// `export`, `import` (Pass 35): `board` for a whole-board job, `group`
    /// for a grouped one (`nets` / `net_classes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// `export` (Pass 35): the hash (as `board_sha256`) of the board the job
    /// was exported from. Not `board_sha256`: an export changes nothing, so
    /// it takes no place in the board-state logic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported_sha256: Option<String>,
    /// `export` (Pass 35): SHA-256 of the DSN text written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_sha256: Option<String>,
    /// `sample_history` (Pass 35): the start state (board hash before the
    /// import) of a whole-board sample that fell out of the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_start: Option<String>,
}

/// Pass 35: events that only read the board (a pre-check, an export). They
/// carry no `board_sha256` place of their own (an export's hash is
/// `exported_sha256`), explain no board change, and leave a ladder step's
/// claim to be its own step intact.
pub(crate) fn reads_only(e: &Event) -> bool {
    matches!(e.kind.as_str(), "precheck" | "export")
}

/// One tiebreak rung as a pre-check offered it (Pass 34 review M1/M2): its
/// job (kind, group, rip set), the basis of that job on the offering board,
/// and whether its rip set had copper to rip.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RungRecord {
    pub kind: String,
    pub nets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rip: Vec<String>,
    pub basis: String,
    #[serde(default)]
    pub rip_needed: bool,
    /// Pass 35: the routing-order sample the offer names
    /// (`export_args.order_seed`; 0: canonical). A run with another seed is
    /// another sample, not a run of this rung. For `kind: "resample"` (a
    /// whole-board pass again from its start state) `basis` is that start
    /// state's board hash.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub order_seed: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Applied pin swaps kept beyond the window, at most.
const MAX_SWAP_HISTORY: usize = 100;

/// Pass 35: whole-board routing-order samples kept beyond the window, at most.
const MAX_SAMPLE_HISTORY: usize = 100;

/// Pass 35: an event as whole-board sample history: a whole-board import
/// with its start state (`sample_start`: the board before it), its seed and
/// the job nets it left open; an existing history event as it is. `None`
/// for anything else.
pub(crate) fn sample_history(e: &Event) -> Option<Event> {
    match e.kind.as_str() {
        "sample_history" => Some(e.clone()),
        "import" if e.job.as_deref() == Some("board") && e.before_sha256.is_some() => Some(Event {
            kind: "sample_history".into(),
            at_unix: e.at_unix,
            sample_start: e.before_sha256.clone(),
            order_seed: Some(e.order_seed.unwrap_or(0)),
            open_nets: e.open_nets.clone(),
            job: Some("board".into()),
            ..Event::default()
        }),
        _ => None,
    }
}

/// Pass 32 (#8): what the applied swaps say, for the pin-swap advice's tabu
/// memory (`wikipedia-tabu-search`: the attributes a move changed are tabu,
/// an aspiration criterion overrides).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SwapHistory {
    /// Per net, every pad an applied swap moved it off.
    pub left: BTreeMap<String, BTreeSet<String>>,
    /// Nets that an import after their last swap still left open: the
    /// aspiration criterion (the current assignment was routed and failed).
    pub failed: BTreeSet<String>,
}

/// Pass 32 review L1: whether the board is the result of an import (or a
/// later state of it): the last `import` event or an event after it carries
/// this board's hash. `lock_routing` locks autorouted copper, so the lock
/// state alone cannot tell an autorouted board from a hand-routed one.
///
/// Pass 33 (P32 L-a): a state the board held before that import (logged by an
/// earlier event, or the import's own `before_sha256`) is not after it, even
/// when a pre-check after a restore logged it again.
pub(crate) fn after_import(events: &[Event], board_sha256: &str) -> bool {
    let Some(k) = events.iter().rposition(|e| e.kind == "import") else { return false };
    let earlier = events[..k].iter().any(|e| e.board_sha256.as_deref() == Some(board_sha256)) || events[k].before_sha256.as_deref() == Some(board_sha256);
    !earlier && events[k..].iter().any(|e| e.board_sha256.as_deref() == Some(board_sha256))
}

pub(crate) fn swap_history(events: &[Event]) -> SwapHistory {
    let mut h = SwapHistory::default();
    let mut last_swap: BTreeMap<String, usize> = BTreeMap::new();
    for (i, e) in events.iter().enumerate() {
        if matches!(e.kind.as_str(), "pin_swap" | "pin_swap_history") {
            for (net, pads) in &e.left {
                h.left.entry(net.clone()).or_default().extend(pads.iter().cloned());
                last_swap.insert(net.clone(), i);
            }
        }
    }
    for (net, &i) in &last_swap {
        if events[i + 1..].iter().any(|e| e.kind == "import" && e.open_nets.iter().any(|n| n == net)) {
            h.failed.insert(net.clone());
        }
    }
    h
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
///
/// Pass 33 (board run N1): the hash names the board, not KiCad's listing of
/// it. KiCad 10 lists tracks by net code, which a reload renumbers, and its
/// loader writes a text angle held as `-90` as `270`; the same board read
/// before and after `restore_checkpoint` must hash the same, or the rewind
/// and stage tests miss the restored state. So the top-level items are
/// hashed as a sorted multiset of their canonical token strings, and angles
/// (`(at x y a)`, `(angle a)`) modulo 360°.
pub(crate) fn sha256_hex(text: &str) -> String {
    let tokens = canonical_tokens(text);
    let mut items: Vec<String> = Vec::new();
    let mut header: Vec<String> = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    let mut heads: Vec<(String, usize)> = Vec::new();
    let mut k = 0;
    while k < tokens.len() {
        let t = tokens[k];
        match t {
            "(" => {
                depth += 1;
                heads.push((tokens.get(k + 1).copied().unwrap_or("").to_string(), 0));
                if depth >= 2 {
                    current.push_str("(\n");
                }
            }
            ")" => {
                heads.pop();
                if depth >= 2 {
                    current.push_str(")\n");
                }
                if depth == 2 {
                    items.push(std::mem::take(&mut current));
                }
                depth = depth.saturating_sub(1);
            }
            _ => {
                let angle = heads.last_mut().map(|(head, n)| {
                    *n += 1;
                    (head == "at" && *n == 4) || (head == "angle" && *n == 2)
                });
                let value = if angle == Some(true) { normal_angle(t) } else { t.to_string() };
                if depth >= 2 {
                    current.push_str(&value);
                    current.push('\n');
                } else {
                    header.push(value);
                }
            }
        }
        k += 1;
    }
    items.sort_unstable();
    let mut hasher = Sha256::new();
    for token in header.iter() {
        hasher.update(token.as_bytes());
        hasher.update(b"\n");
    }
    for item in &items {
        hasher.update(item.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// An angle token modulo 360° in [0, 360), written without a trailing
/// `.0`; a token that is not a number is kept.
fn normal_angle(token: &str) -> String {
    match token.parse::<f64>() {
        Ok(a) => {
            let r = a.rem_euclid(360.0);
            let r = if (360.0 - r).abs() < 1e-9 { 0.0 } else { r };
            let s = format!("{:.6}", r);
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        }
        Err(_) => token.to_string(),
    }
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

/// The route log's events. Each event is parsed on its own (review D3):
/// one event a newer or older Konnect wrote differently, or a hand edit,
/// costs that event, not the history. [`health`] says what was skipped.
pub(crate) fn read(board: &Path) -> Vec<Event> {
    match read_raw(&log_path(board)) {
        RawLog::Entries(entries) => entries.into_iter().filter_map(|e| e.ok()).collect(),
        RawLog::Missing | RawLog::Unreadable(_) => Vec::new(),
    }
}

/// The log as stored: each entry parsed, or kept as the JSON it was.
enum RawLog {
    Missing,
    Entries(Vec<Result<Event, (serde_json::Value, String)>>),
    /// Not a JSON array of objects, or not readable at all.
    Unreadable(String),
}

fn read_raw(path: &Path) -> RawLog {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RawLog::Missing,
        Err(e) => return RawLog::Unreadable(format!("read {}: {e}", path.display())),
    };
    match serde_json::from_str::<Vec<serde_json::Value>>(&text) {
        Ok(values) => RawLog::Entries(
            values
                .into_iter()
                .map(|v| serde_json::from_value::<Event>(v.clone()).map_err(|e| (v, e.to_string())))
                .collect(),
        ),
        Err(e) => RawLog::Unreadable(format!("{} is not a JSON list of events: {e}", path.display())),
    }
}

/// Review D3: what is wrong with the route log, for the reply's
/// `rip_up_state.log_note`. `None` when the log is missing or every event
/// reads. Names events that were skipped (kept in the file as written) and
/// logs set aside because they could not be read at all.
pub(crate) fn health(board: &Path) -> Option<String> {
    let path = log_path(board);
    let mut notes = Vec::new();
    match read_raw(&path) {
        RawLog::Entries(entries) => {
            let bad: Vec<String> = entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| e.as_ref().err().map(|(_, why)| format!("event {} ({why})", i + 1)))
                .collect();
            if !bad.is_empty() {
                notes.push(format!(
                    "{} of {} route-log events could not be read and are not used (they stay in {} as written): {}",
                    bad.len(),
                    entries.len(),
                    path.display(),
                    bad.iter().take(3).cloned().collect::<Vec<_>>().join("; ")
                ));
            }
        }
        RawLog::Unreadable(why) => notes.push(format!("the route log cannot be read ({why}); its history is not used until it is fixed or set aside")),
        RawLog::Missing => {}
    }
    let aside = set_aside_logs(&path);
    if !aside.is_empty() {
        notes.push(format!(
            "an unreadable route log was set aside as {} (its history, tried rungs and samples are not used; read it, then delete it)",
            aside.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
    }
    (!notes.is_empty()).then(|| notes.join(". "))
}

/// Logs [`append`] moved aside: `<stem>.json.corrupt-<unix seconds>`.
fn set_aside_logs(path: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().map(|n| n.to_string_lossy().to_string())) else { return Vec::new() };
    let prefix = format!("{name}.corrupt-");
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| entries.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&prefix))).collect())
        .unwrap_or_default();
    found.sort();
    found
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
    // Review D3: an unreadable log is never read as empty and overwritten.
    // A log that is not a list at all is set aside (renamed, never
    // deleted) and a new one started; check_routability names it in
    // `rip_up_state.log_note`. Events that do not parse stay as written.
    let mut events: Vec<Result<Event, (serde_json::Value, String)>> = match read_raw(&path) {
        RawLog::Missing => Vec::new(),
        RawLog::Entries(entries) => entries,
        RawLog::Unreadable(why) => {
            // Review 2b2 N-2: a free name, never an earlier set-aside.
            let mut aside = path.with_extension(format!("json.corrupt-{}", event.at_unix));
            let mut n = 1;
            while aside.exists() {
                n += 1;
                aside = path.with_extension(format!("json.corrupt-{}-{n}", event.at_unix));
            }
            std::fs::rename(&path, &aside).map_err(|e| anyhow::anyhow!("the route log cannot be read ({why}) and could not be set aside as {}: {e}; nothing was written", aside.display()))?;
            Vec::new()
        }
    };
    events.push(Ok(event));
    let start = events.len().saturating_sub(MAX_EVENTS);
    // Pass 32 (#8): applied swaps outside the window stay as history (no
    // board hashes, so no state logic reads them as a place in the log).
    let old: Vec<&Event> = events[..start].iter().filter_map(|e| e.as_ref().ok()).collect();
    let mut kept: Vec<Event> = old
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "pin_swap" | "pin_swap_history") && !e.left.is_empty())
        .map(|e| Event { kind: "pin_swap_history".into(), at_unix: e.at_unix, swaps: e.swaps.clone(), nets: e.nets.clone(), left: e.left.clone(), ..Event::default() })
        .collect();
    let drop = kept.len().saturating_sub(MAX_SWAP_HISTORY);
    kept.drain(..drop);
    // Pass 35: whole-board samples outside the window stay as history (no
    // board hashes), so a resample never repeats a seed from one start.
    let mut samples: Vec<Event> = old.iter().copied().filter_map(sample_history).collect();
    let drop = samples.len().saturating_sub(MAX_SAMPLE_HISTORY);
    samples.drain(..drop);
    kept.extend(samples);
    let mut out: Vec<serde_json::Value> = kept.iter().map(serde_json::to_value).collect::<Result<_, _>>()?;
    for entry in &events[start..] {
        out.push(match entry {
            Ok(event) => serde_json::to_value(event)?,
            Err((raw, _)) => raw.clone(),
        });
    }
    let text = serde_json::to_string_pretty(&out)?;
    konnect_sexp::writer::write_atomic(&path, &text).map_err(|e| anyhow::anyhow!("write {}: {e}", path.display()))?;
    Ok(())
}

/// Tools that take a `board` and never change it (Pass 28, Low 1: an
/// explicit list, not name prefixes), and the two that log themselves. A
/// tool missing here is checked after its call: logged only if the board's
/// hash changed, so a missing entry costs one board read, never a wrong log.
const NOT_LOGGED: &[&str] = &[
    "rip_up_nets", "apply_specctra_ses", "check_routability", "apply_pin_swaps", "suggest_pin_swaps",
    "check_net_pieces", "list_far_parts",
    "audit_manufacturing", "check_clearance", "checkpoint_board", "diff_board", "estimate_cost",
    "export_3d", "export_dxf", "export_gencad", "export_gerber", "export_ipc2581", "export_manufacturing_package",
    "export_netlist", "export_odb", "export_pdf", "export_position_file", "export_specctra_dsn", "export_svg",
    "find_component", "get_board_2d_view", "get_board_extents", "get_board_info", "get_board_stackup",
    "get_component_list", "get_component_pads", "get_design_rules", "get_layer_list", "get_netclasses",
    "get_nets_list", "get_pad_position", "get_predefined_sizes", "list_board_footprint_graphics",
    "plan_bga_fanout", "plan_specctra_ses_import", "query_traces", "render_board_png", "run_design_review",
    "score_placement", "set_active_layer", "save_route_lock", "replay_route_lock",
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

/// The call an event stands for, as the AI knows it.
fn call_name(e: &Event) -> String {
    e.tool.clone().unwrap_or_else(|| match e.kind.as_str() {
        "rip_up" => "rip_up_nets".into(),
        "import" => "apply_specctra_ses".into(),
        "pin_swap" => "apply_pin_swaps".into(),
        "precheck" => "check_routability".into(),
        "export" => "export_specctra_dsn".into(),
        "replay" => "replay_route_lock".into(),
        other => other.into(),
    })
}

/// Events that change the board (a pre-check only reads it).
fn changes_board(e: &Event) -> bool {
    matches!(e.kind.as_str(), "rip_up" | "import" | "tool" | "pin_swap" | "replay")
}

/// Pass 37: the events from the route-lock replay in effect on the board
/// whose hash is `board_sha256` (the replay event first), and the nets it
/// replayed that no later rip-up or import (up to the board's place in the
/// log) has changed. A replay is in effect unless the board is back in a state the
/// log saw before it (an earlier event's hash, or the replay's own
/// `before_sha256`), as `ladder::imports_in_effect` reads an import. With
/// no replay in effect: every event, no nets. The pre-check reads only
/// these events, so nothing before the replay (imports, samples, rungs,
/// `lock_routing` locks) counts: a replayed board is never resampled, and
/// no rung or rip-up is offered from a state the replay replaced.
pub(crate) fn since_replay(events: Vec<Event>, board_sha256: &str) -> (Vec<Event>, BTreeSet<String>) {
    let hashed = |h: &str| events.iter().any(|e| e.board_sha256.as_deref() == Some(h) || e.before_sha256.as_deref() == Some(h));
    let current = if hashed(board_sha256) { Some(board_sha256.to_string()) } else { events.iter().rev().find_map(|e| e.board_sha256.clone()) };
    let Some(h) = current else { return (events, BTreeSet::new()) };
    let in_effect = events.iter().enumerate().rev().filter(|(_, e)| e.kind == "replay").find(|(k, e)| {
        let is_result = e.board_sha256.as_deref() == Some(h.as_str());
        let from_before = events[..*k].iter().any(|x| x.board_sha256.as_deref() == Some(h.as_str())) || e.before_sha256.as_deref() == Some(h.as_str());
        is_result || !from_before
    });
    match in_effect.map(|(k, _)| k) {
        Some(k) => {
            // Pass 37 fix F8: a later rip-up or import of a replayed net
            // ends the replay's effect for that net (its copper is no longer
            // the lock's). Only the events up to the board's place in the
            // log count: the last event that left the board as it is now
            // (none after the replay: the replay's own result, or a state
            // the log never saw, which every later event explains).
            let upto = events.iter().rposition(|e| e.board_sha256.as_deref() == Some(h.as_str())).filter(|p| *p >= k).unwrap_or(events.len() - 1);
            let mut nets: BTreeSet<String> = events[k].nets.iter().cloned().collect();
            for e in &events[k + 1..=upto] {
                if matches!(e.kind.as_str(), "rip_up" | "import") {
                    for n in &e.nets {
                        nets.remove(n);
                    }
                }
            }
            (events[k..].to_vec(), nets)
        }
        None => (events, BTreeSet::new()),
    }
}

/// Swaps tried from the board state `board_sha256` (Pass 29): every logged
/// `pin_swap` that started from this state while the board is no longer in
/// the state it left, i.e. it was undone (a restore, Ctrl-Z) back here.
/// The optimiser never proposes them again from this state.
pub(crate) fn tried_swaps(events: &[Event], board_sha256: &str) -> BTreeSet<String> {
    events
        .iter()
        .filter(|e| e.kind == "pin_swap" && e.before_sha256.as_deref() == Some(board_sha256) && e.board_sha256.as_deref() != Some(board_sha256))
        .flat_map(|e| e.swaps.iter().cloned())
        .collect()
}

fn same_scope<'a>(scope: &'a str) -> impl Fn(&Event) -> bool + 'a {
    move |e: &Event| e.kind == "precheck" && e.scope.as_deref().unwrap_or("board") == scope
}

/// The state the pre-check reads, from the events since its last call in
/// the same `scope`: the `previous_state` shape plus `ripped_since`, the
/// undo route of the calls since, and `source`. `None` when this scope has
/// no pre-check yet. When the board matches no logged state and no logged
/// call explains the change, the memory is stale: `source:
/// "route_log_stale"` with a note, and only `tried` may be carried (M3).
///
/// Internal keys the pre-check reads and never returns: `tried_basis` (what
/// `tried` depends on; when present, the pre-check keeps `tried` only if the
/// board still matches it) and `tried_changed_by` (the calls since).
pub(crate) fn state_since_last_precheck(events: &[Event], board_sha256: &str, scope: &str) -> Option<Value> {
    // The board's place in the log, from every event (any scope): the latest
    // event with a hash must match it. If an earlier one does (an undo back
    // to a logged state, e.g. Ctrl-Z in KiCad), rewind there and keep what
    // was tried after it (Pass 28, F1). Otherwise a call after the latest
    // hash may explain the change; else the log is stale.
    if let Some(k) = events.iter().rposition(|e| e.board_sha256.is_some()) {
        if events[k].board_sha256.as_deref() != Some(board_sha256) {
            if let Some(j) = events.iter().rposition(|e| e.board_sha256.as_deref() == Some(board_sha256)) {
                return rewound(events, j, scope);
            }
            // Pass 35: an export after the last hashed state explains
            // no change (it only read the board).
            let explained = events[k + 1..].iter().any(|e| e.kind != "export");
            if !explained {
                return Some(stale(events, k, scope));
            }
        }
    }
    let last = events.iter().rposition(same_scope(scope))?;
    // Pass 32 (#9): nothing happened since the last pre-check of this
    // scope (only other pre-checks) and the board is the one it saw: this
    // call sees what that pre-check saw, so consecutive pre-checks with no
    // board change give the same advice. Before, the second one lost the
    // import the first had seen ("then_route_group", "rerouted") and its
    // advice flipped between blocked_by_protected_or_recent_nets,
    // rip_up_and_reroute and stop_rip_up (board run, module NRF_IRQ and
    // eth VBUS/CC1). A first pre-check had no state; the old reading stays.
    if events[last].board_sha256.as_deref() == Some(board_sha256) && events[last + 1..].iter().all(reads_only) {
        if let Some(mut seen) = state_since_last_precheck(&events[..last], board_sha256, scope) {
            seen["board_unchanged_since_last_precheck"] = json!(true);
            return Some(seen);
        }
    }
    // The call that left the board as it is decides (Pass 28 review M4).
    // A rip-up or import after the pre-check is a forward step, even when
    // it reproduces a state logged earlier (a rip-up creates no new UUIDs,
    // so ripping the same nets from the same state hashes as before). A
    // tool call (restore_checkpoint, a move back) that returned the board
    // to a state logged before it, with other states in between, is an
    // undo back there, also when that state is the last pre-check's own.
    if let Some(m) = events.iter().rposition(|e| e.board_sha256.as_deref() == Some(board_sha256)).filter(|&m| m > last) {
        if matches!(events[m].kind.as_str(), "rip_up" | "import") {
            return Some(forward_state(events, last, board_sha256));
        }
        if let Some(j) = events[..m].iter().rposition(|e| e.board_sha256.as_deref() == Some(board_sha256)) {
            if events[j + 1..m].iter().any(|e| e.board_sha256.is_some() && e.board_sha256.as_deref() != Some(board_sha256)) {
                return rewound(events, j, scope);
            }
        }
    }
    Some(forward_state(events, last, board_sha256))
}

/// The board moved on from the pre-check at `last` through the logged
/// events after it (`events` ends where the board's state is).
fn forward_state(events: &[Event], last: usize, board_sha256: &str) -> Value {
    let p = &events[last];
    let after = &events[last + 1..];
    let ripped: BTreeSet<String> = after.iter().filter(|e| e.kind == "rip_up").flat_map(|e| e.nets.iter().cloned()).collect();
    let routed: BTreeSet<String> = after.iter().filter(|e| e.kind == "import").flat_map(|e| e.nets.iter().cloned()).collect();
    let rerouted = after.iter().any(|e| e.kind == "import");
    // Review M2: the nets an import had in its job and left open.
    let import_open: BTreeSet<String> = after.iter().filter(|e| e.kind == "import").flat_map(|e| e.open_nets.iter().cloned()).collect();
    let mut earlier: BTreeSet<String> = p.earlier.iter().cloned().collect();
    earlier.extend(ripped.iter().cloned());
    let unchanged = p.board_sha256.as_deref() == Some(board_sha256);
    let mut state = json!({
        "source": "route_log",
        "round": p.round,
        "open_nets": p.open_nets,
        "blocked_nets": p.blocked_nets,
        "ripped": earlier,
        "ripped_since": ripped,
        "then_route_group": routed,
        "rerouted": rerouted,
        "import_open": import_open,
        "calls_since": calls(after),
        "tried": [],
        "board_unchanged_since_last_precheck": unchanged,
    });
    carry_tried(&mut state, p, after, unchanged);
    state
}

/// What was tried from the last checked state, and how far it still holds
/// (Pass 28, F1; review M3).
///
/// The memory says "ripping up and rerouting these nets from this state was
/// tried and undone". Its key is not the whole board's hash: the stop
/// advice itself asks for edits (route an airwire by hand, move a part),
/// and any edit changed that hash, so the next check proposed the undone
/// round again. What decides how that round turns out is the open and
/// blocked nets and, for the open, blocked and tried nets, their copper and
/// their pads' places; that is the key (`tried_basis`, compared by the
/// pre-check, which has the board model). A part elsewhere (a mounting
/// hole moved 0.1 mm) leaves it; a part with a pad on one of those nets, or
/// a change to their copper, may change the outcome, so it releases the
/// memory, and the pre-check says so (`tried_note`).
///
/// - Same board as the pre-check: kept, nothing to check.
/// - A rip-up or import since: a new round from another state; released.
/// - Only other calls since (or, for a stale log, an unlogged change):
///   carried with its basis; the pre-check keeps it only if the basis
///   still holds.
fn carry_tried(state: &mut Value, p: &Event, after: &[Event], unchanged: bool) {
    if p.tried.is_empty() {
        return;
    }
    if unchanged {
        state["tried"] = json!(p.tried);
        return;
    }
    let round: BTreeSet<String> = after.iter().filter(|e| matches!(e.kind.as_str(), "rip_up" | "import")).map(call_name).collect();
    if !round.is_empty() {
        state["tried_note"] = json!(format!(
            "the {} net(s) tried from the last checked state ({}) are no longer held back: {} changed the board since, a new round from another state",
            p.tried.len(),
            p.tried.join(", "),
            round.into_iter().collect::<Vec<_>>().join(" and ")
        ));
        return;
    }
    let by: BTreeSet<String> = after.iter().filter(|e| changes_board(e)).map(call_name).collect();
    state["tried"] = json!(p.tried);
    state["tried_basis"] = json!(p.tried_basis);
    state["tried_changed_by"] = json!(if by.is_empty() { "a change no logged Konnect call explains".to_string() } else { by.into_iter().collect::<Vec<_>>().join(", ") });
}

/// The board matches no logged state and no logged call explains it.
fn stale(events: &[Event], k: usize, scope: &str) -> Value {
    let hash = events[k].board_sha256.as_deref().unwrap_or("");
    let short = &hash[..12.min(hash.len())];
    let carried = events.iter().rposition(same_scope(scope)).map(|last| &events[last]).filter(|p| !p.tried.is_empty());
    let mut state = json!({
        "source": "route_log_stale",
        "round": 0,
        "rerouted": false,
        "stale_note": format!(
            "the board matches no state in the route log (the last was after a {} call, hash {short}…) and no logged Konnect call explains the change (a hand edit, a checkout, or another board at this path): the rip-up memory starts fresh{}",
            call_name(&events[k]),
            if carried.is_some() { ", except the nets tried from the last checked state while their copper and pads are unchanged (see tried_note)" } else { "" }
        ),
    });
    if let Some(p) = carried {
        // A hand edit in KiCad is what the stop advice asks for (M3).
        carry_tried(&mut state, p, &[], false);
    }
    state
}

/// The calls after a pre-check that changed the board, with their undo
/// entries and the checkpoint taken before them.
fn calls(after: &[Event]) -> Vec<Value> {
    after
        .iter()
        .filter(|e| changes_board(e))
        .map(|e| json!({"call": call_name(e), "undo_entries": e.undo_entries, "last_entry": e.undo_last_entry, "checkpoint": e.checkpoint}))
        .collect()
}

/// The board is back in the state of event `j` (an undo, a restore): the
/// calls logged after it, up to the one that brought the board back, were
/// undone, and every net they ripped or imported was tried from this state
/// and is remembered as `tried`, so the same proposal is not made again.
///
/// The open and blocked nets come from a pre-check of this very state (the
/// latest one of `scope` with `j`'s hash). When no pre-check saw it (`j` is
/// a rip-up or import between two pre-checks, e.g. a refill after a rip-up
/// undone by Ctrl-Z), the board is that call's result: the state forward
/// from the pre-check before it, with only the later calls undone (M4:
/// never another state's counts).
fn rewound(events: &[Event], j: usize, scope: &str) -> Option<Value> {
    let hash = events[j].board_sha256.clone();
    let base = events[..=j].iter().rposition(|e| same_scope(scope)(e) && e.board_sha256 == hash);
    // The calls undone: those after `j` up to the first later event with
    // its hash (the restore or revert that brought the board back), if any.
    let back = events[j + 1..].iter().position(|e| e.board_sha256 == hash).map_or(events.len(), |i| j + 1 + i);
    let undone: Vec<&Event> = events[j + 1..back].iter().filter(|e| changes_board(e)).collect();
    // Pass 35 review M1: a whole-board import from this very state is one
    // routing-order sample of the whole-board pass, not a rip-up round: back
    // here (a resample's restore, or the caller's own) it and everything
    // done on top of it are not "tried from this state". Only the calls
    // before it are (a rip-up from this state, then the whole-board pass).
    let sample_at = undone.iter().position(|e| e.kind == "import" && e.job.as_deref() == Some("board") && e.before_sha256.is_some() && e.before_sha256 == hash);
    let rounds = &undone[..sample_at.unwrap_or(undone.len())];
    let mut tried: BTreeSet<String> = rounds.iter().filter(|e| matches!(e.kind.as_str(), "rip_up" | "import")).flat_map(|e| e.nets.iter().cloned()).collect();
    let mut state = match base {
        Some(b) => {
            let p = &events[b];
            tried.extend(p.tried.iter().cloned());
            json!({
                "source": "route_log_rewound",
                "round": p.round,
                "open_nets": p.open_nets,
                "blocked_nets": p.blocked_nets,
                "ripped": p.earlier,
                "ripped_since": [],
                "then_route_group": [],
                "rerouted": false,
                "calls_since": [],
                "board_unchanged_since_last_precheck": true,
            })
        }
        None => match events[..=j].iter().rposition(same_scope(scope)) {
            Some(pb) => {
                let mut s = forward_state(&events[..=j], pb, hash.as_deref().unwrap_or(""));
                s["source"] = json!("route_log_rewound");
                for key in ["tried_basis", "tried_changed_by", "tried_note"] {
                    if let Value::Object(m) = &mut s {
                        m.remove(key);
                    }
                }
                s
            }
            None => json!({"source": "route_log_rewound", "round": 0, "rerouted": false, "board_unchanged_since_last_precheck": false}),
        },
    };
    let swaps: BTreeSet<String> = rounds.iter().filter(|e| e.kind == "pin_swap").flat_map(|e| e.swaps.iter().cloned()).collect();
    if !swaps.is_empty() {
        state["tried_swaps"] = json!(swaps);
    }
    let names: Vec<String> = undone.iter().map(|e| call_name(e)).collect();
    let mut note = format!(
        "the board is back in a state the route log knows (after a {} call){}. {} net(s) ripped or rerouted from this state ({}) are not proposed again",
        call_name(&events[j]),
        if undone.is_empty() { String::new() } else { format!(": the {} later call(s) that changed it ({}) were undone", undone.len(), names.join(", ")) },
        tried.len(),
        tried.iter().cloned().collect::<Vec<_>>().join(", ")
    );
    if let Some(k) = sample_at {
        note.push_str(&format!(
            "; the whole-board pass from this state (order_seed {}) is among them: a sample of that pass, not a rip-up round, so its nets and the {} call(s) after it are not held back (check_routability offers another order_seed)",
            undone[k].order_seed.unwrap_or(0),
            undone.len() - k - 1
        ));
    }
    if !swaps.is_empty() {
        note.push_str(&format!("; the {} pin swap(s) undone back to it (rip_up_state.tried_swaps) are not proposed again either, nor any swap that repeats half or more of their moves", swaps.len()));
    }
    state["tried"] = json!(tried);
    state["rewind_note"] = json!(note);
    Some(state)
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

    /// Pass 33 (board run N1): a board reloaded by KiCad lists its tracks in
    /// another order and writes `-90` as `270`; it is the same state.
    #[test]
    fn a_reloaded_board_hashes_as_the_state_it_is() {
        let a = "(kicad_pcb (version 1) (footprint \"R\" (at 1 2 -90) (uuid \"f1\") (property \"Reference\" \"R1\" (at 0 1 -90))) (segment (start 0 0) (end 1 0) (net \"A\") (uuid \"s1\")) (segment (start 2 0) (end 3 0) (net \"B\") (uuid \"s2\")))";
        let b = "(kicad_pcb (version 1) (footprint \"R\" (at 1 2 270) (uuid \"f1\") (property \"Reference\" \"R1\" (at 0 1 270))) (segment (start 2 0) (end 3 0) (net \"B\") (uuid \"s2\")) (segment (start 0 0) (end 1 0) (net \"A\") (uuid \"s1\")))";
        assert_eq!(sha256_hex(a), sha256_hex(b));
        assert_ne!(sha256_hex(a), sha256_hex(&b.replace("(end 3 0)", "(end 3.1 0)")));
        assert_ne!(sha256_hex(a), sha256_hex(&b.replace("(at 1 2 270)", "(at 1 2 90)")));
        // A duplicated item is another board.
        assert_ne!(sha256_hex(a), sha256_hex(&a.replace(")))", ")) (segment (start 2 0) (end 3 0) (net \"B\") (uuid \"s2\")))")));
        // Coordinates are not angles: (start x y) keeps its values.
        assert_ne!(sha256_hex("(k (segment (start 0 -90)))"), sha256_hex("(k (segment (start 0 270)))"));
    }

    /// The board run's real pair: a live checkpoint and KiCad's own load and
    /// save of it (`reviews/pass33-artefacts/boards`, `scripts/roundtrip.py`).
    #[test]
    #[ignore = "needs PASS33_BOARDS (reviews/pass33-artefacts/boards)"]
    fn the_board_runs_reloaded_checkpoint_hashes_as_the_checkpoint() {
        let dir = std::path::PathBuf::from(std::env::var("PASS33_BOARDS").unwrap());
        for id in ["20261127-193659-before-autoroute", "20261127-193907-before-reroute-1", "ps"] {
            let a = std::fs::read_to_string(dir.join(format!("{id}.kicad_pcb"))).unwrap();
            let b = std::fs::read_to_string(dir.join(format!("{id}.rt.kicad_pcb"))).unwrap();
            assert_eq!(sha256_hex(&a), sha256_hex(&b), "{id}");
            assert_eq!(crate::tools::board_history::same_board_difference(&a, &b), None, "{id}");
        }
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

    /// Pass 32 (#9): two pre-checks in a row with no board change see the
    /// same state (the import before the first), so their advice cannot flip.
    #[test]
    fn consecutive_prechecks_with_no_change_see_the_same_state() {
        let mut p0 = pre("a", None);
        p0.open_nets = vec!["X".into(), "Y".into()];
        p0.blocked_nets = vec!["X".into()];
        p0.proposed = vec!["Z".into()];
        let mut import = ev("import", &["Z", "Y"]);
        import.board_sha256 = Some("c".into());
        import.open_nets = vec!["X".into()];
        let events = vec![p0, import];
        let first = state_since_last_precheck(&events, "c", "board").unwrap();
        assert_eq!((first["rerouted"].as_bool(), first["then_route_group"].clone()), (Some(true), json!(["Y", "Z"])));
        // The first pre-check logs itself at the same board.
        let mut p1 = pre("c", None);
        p1.open_nets = vec!["X".into()];
        p1.round = 1;
        let mut events = events;
        events.push(p1);
        let second = state_since_last_precheck(&events, "c", "board").unwrap();
        for key in ["rerouted", "then_route_group", "open_nets", "blocked_nets", "ripped", "ripped_since", "round", "tried"] {
            assert_eq!(second[key], first[key], "{key}: {second} vs {first}");
        }
        assert_eq!(second["board_unchanged_since_last_precheck"], true);
        // And a third, after a pre-check of another scope only.
        let mut other = pre("c", None);
        other.scope = Some("group:X".into());
        events.push(other);
        let mut p2 = pre("c", None);
        p2.round = 1;
        events.push(p2);
        let third = state_since_last_precheck(&events, "c", "board").unwrap();
        assert_eq!(third["then_route_group"], first["then_route_group"]);
        // A real change after the pre-check still moves the state on.
        let mut rip = ev("rip_up", &["Q"]);
        rip.board_sha256 = Some("d".into());
        events.push(rip);
        let moved = state_since_last_precheck(&events, "d", "board").unwrap();
        assert_eq!(moved["ripped_since"], json!(["Q"]));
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

    fn hashed(mut e: Event, sha: &str) -> Event {
        e.board_sha256 = Some(sha.into());
        e
    }

    fn tool(name: &str, sha: &str) -> Event {
        Event { kind: "tool".into(), tool: Some(name.into()), board_sha256: Some(sha.into()), undo_entries: Some(1), ..Event::default() }
    }

    /// Pass 33 (P32 L-a): a restore to the pre-import state, then a
    /// pre-check, is the pre-import stage again; the import's result and a
    /// later state of it are after the import.
    #[test]
    fn a_restore_to_the_pre_import_state_is_not_after_the_import() {
        let import = Event { kind: "import".into(), board_sha256: Some("C".into()), before_sha256: Some("A".into()), ..Event::default() };
        let mut log = vec![pre("A", None), import.clone(), pre("C", None), tool("tidy_routes", "D")];
        assert!(after_import(&log, "C") && after_import(&log, "D"));
        log.push(pre("A", None));
        assert!(!after_import(&log, "A"), "logged before the import");
        // Without an earlier pre-check, the import's own before hash says so.
        let log = vec![import, pre("A", None)];
        assert!(!after_import(&log, "A"));
        assert!(!after_import(&[], "A"));
    }

    /// pA, rip X+Y (B), import (C), pC, restore to A, pA again (tried X, Y).
    fn undone_round() -> Vec<Event> {
        let mut p2 = pre("c", None);
        p2.open_nets = vec!["M".into(), "N".into()];
        let mut p3 = pre("a", None);
        p3.tried = vec!["X".into(), "Y".into()];
        vec![pre("a", None), hashed(ev("rip_up", &["X", "Y"]), "b"), hashed(ev("import", &["X", "Y"]), "c"), p2, tool("restore_checkpoint", "a"), p3]
    }

    #[test]
    fn an_undo_counts_only_the_calls_it_undid() {
        // Review M4: "N later event(s) undone" counted pre-checks and the
        // restore itself. The restore is the undo; the round was 2 calls.
        let events = undone_round();
        let s = state_since_last_precheck(&events[..5], "a", "board").unwrap();
        assert_eq!(s["source"], "route_log_rewound");
        let note = s["rewind_note"].as_str().unwrap();
        assert!(note.contains("the 2 later call(s) that changed it (rip_up_nets, apply_specctra_ses) were undone"), "{note}");
        assert_eq!(s["tried"], json!(["X", "Y"]));
    }

    #[test]
    fn a_repeated_rip_up_from_an_earlier_state_is_a_forward_step_not_an_undo() {
        // Review M4: from the restored state A, the same rip-up again. A
        // rip-up creates no new UUIDs, so the board hashes as event 1 did.
        // That is the rip-up just done, not an undo of 5 events.
        let mut events = undone_round();
        events.push(hashed(ev("rip_up", &["X", "Y"]), "b"));
        let s = state_since_last_precheck(&events, "b", "board").unwrap();
        assert_eq!(s["source"], "route_log", "{s}");
        assert_eq!(s["ripped_since"], json!(["X", "Y"]), "the rip-up is seen");
        assert_eq!(s["open_nets"], json!(["N"]), "the open nets before it, from the pre-check at A");
        assert!(s.get("rewind_note").is_none(), "{s}");
        // A new round from another state releases `tried`, and says so.
        assert_eq!(s["tried"], json!([]));
        assert!(s["tried_note"].as_str().unwrap().contains("rip_up_nets changed the board since"), "{s}");
        // Then a refill, then Ctrl-Z of the refill in KiCad: back to B. No
        // pre-check saw B; B is the rip-up's result, forward from the
        // pre-check at A, with only the refill undone.
        events.push(tool("refill_zones", "d"));
        let s = state_since_last_precheck(&events, "b", "board").unwrap();
        assert_eq!(s["source"], "route_log_rewound", "{s}");
        assert_eq!(s["ripped_since"], json!(["X", "Y"]), "{s}");
        assert_eq!(s["open_nets"], json!(["N"]));
        assert_eq!(s["calls_since"].as_array().unwrap().len(), 1, "the rip-up, the call to undo back to A");
        let note = s["rewind_note"].as_str().unwrap();
        assert!(note.contains("the 1 later call(s) that changed it (refill_zones) were undone"), "{note}");
        assert!(s.get("tried_basis").is_none());
    }

    #[test]
    fn a_restore_back_to_the_last_prechecks_own_state_is_an_undo() {
        // Live re-run (Pass 28 review fixes, e5): check at A, rip W, save,
        // restore to A, check. The board is the last pre-check's own state,
        // but the rip-up was undone: it is not "ripped since", and W joins
        // what was tried from A.
        let mut p = pre("a", None);
        p.tried = vec!["X".into()];
        let events = vec![p, hashed(ev("rip_up", &["W"]), "b"), tool("restore_checkpoint", "a")];
        let s = state_since_last_precheck(&events, "a", "board").unwrap();
        assert_eq!(s["source"], "route_log_rewound", "{s}");
        assert_eq!(s["ripped_since"], json!([]));
        assert_eq!(s["tried"], json!(["W", "X"]));
        assert!(s["rewind_note"].as_str().unwrap().contains("the 1 later call(s) that changed it (rip_up_nets) were undone"), "{s}");
        // A grouped pass that imported nothing leaves the hash as it was:
        // nothing left this state, so it is no undo (F4 still applies).
        let events = vec![pre("a", None), hashed(ev("import", &[]), "a")];
        assert_eq!(state_since_last_precheck(&events, "a", "board").unwrap()["source"], "route_log");
    }

    #[test]
    fn tried_is_carried_across_other_calls_with_its_basis_and_released_by_a_new_round() {
        // Review M3: a pre-check at A that holds `tried` and its basis.
        let mut p = pre("a", None);
        p.tried = vec!["X".into(), "Y".into()];
        p.tried_basis = [("open".to_string(), "N".to_string())].into();
        // A mounting hole moved through Konnect: carried for the pre-check
        // to compare.
        let events = vec![p.clone(), tool("move_component", "z")];
        let s = state_since_last_precheck(&events, "z", "board").unwrap();
        assert_eq!((s["source"].as_str(), s["tried"].clone()), (Some("route_log"), json!(["X", "Y"])));
        assert_eq!(s["tried_basis"], json!({"open": "N"}));
        assert_eq!(s["tried_changed_by"], "move_component");
        // The same by hand in KiCad (stale): still carried, and said so.
        let s = state_since_last_precheck(&[p.clone()], "z", "board").unwrap();
        assert_eq!(s["source"], "route_log_stale");
        assert_eq!(s["tried"], json!(["X", "Y"]));
        assert!(s["stale_note"].as_str().unwrap().contains("except the nets tried"), "{s}");
        assert_eq!(s["tried_changed_by"], "a change no logged Konnect call explains");
        // A rip-up since: a new round, released with a note.
        let events = vec![p, hashed(ev("rip_up", &["W"]), "y")];
        let s = state_since_last_precheck(&events, "y", "board").unwrap();
        assert_eq!(s["tried"], json!([]));
        assert!(s.get("tried_basis").is_none() && s["tried_note"].is_string(), "{s}");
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

    /// Review D3 (the reviewer's trigger): one field of one event changes
    /// type. That event is skipped and named; the other four are read; the
    /// next append keeps all five, the bad one as written.
    #[test]
    fn one_unreadable_event_costs_that_event_not_the_history() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("d.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb)").unwrap();
        for i in 0..5 {
            let mut e = ev("precheck", &[&format!("N{i}")]);
            e.round = i + 1;
            append(&board, e).unwrap();
        }
        let path = log_path(&board);
        let mut raw: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw[2]["round"] = json!("3");
        std::fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
        assert_eq!(read(&board).len(), 4, "the other events are read");
        let note = health(&board).expect("the skipped event is said");
        assert!(note.contains("1 of 5 route-log events could not be read") && note.contains("event 3"), "{note}");
        append(&board, ev("rip_up", &["N9"])).unwrap();
        let after: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after.len(), 6, "nothing is lost on the next append");
        assert_eq!(after[2]["round"], json!("3"), "the unreadable event stays as written");
        assert_eq!(read(&board).len(), 5);
    }

    /// Review D3: a log that is not a JSON list at all is set aside (never
    /// overwritten), a new one is started, and the reply note names it.
    #[test]
    fn an_unreadable_log_is_set_aside_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("e.kicad_pcb");
        std::fs::write(&board, "(kicad_pcb)").unwrap();
        append(&board, ev("rip_up", &["A"])).unwrap();
        let path = log_path(&board);
        let damaged = std::fs::read_to_string(&path).unwrap().replace("]", "");
        std::fs::write(&path, &damaged).unwrap();
        assert!(read(&board).is_empty());
        assert!(health(&board).unwrap().contains("cannot be read"));
        let mut e = ev("rip_up", &["B"]);
        e.at_unix = 1_700_000_000;
        append(&board, e).unwrap();
        let aside = path.with_extension("json.corrupt-1700000000");
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), damaged, "the damaged log is kept byte for byte");
        assert_eq!(read(&board).len(), 1, "a new log starts");
        let note = health(&board).unwrap();
        assert!(note.contains("set aside as") && note.contains("corrupt-1700000000"), "{note}");
        // Review 2b2 N-2: damaged again in the same second, the first
        // set-aside is kept and the second gets a free name.
        std::fs::write(&path, "not a list").unwrap();
        let mut e = ev("rip_up", &["C"]);
        e.at_unix = 1_700_000_000;
        append(&board, e).unwrap();
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), damaged, "the first set-aside is not overwritten");
        assert_eq!(std::fs::read_to_string(path.with_extension("json.corrupt-1700000000-2")).unwrap(), "not a list");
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
