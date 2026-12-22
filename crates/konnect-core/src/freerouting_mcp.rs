//! Local Freerouting MCP orchestration.
//!
//! Konnect deliberately does not reimplement the router. It starts the local
//! Freerouting JAR in its documented headless stdio MCP mode, follows the
//! server's routing state machine, and returns only compact job evidence.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};

#[cfg(test)]
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(test)]
static LAST_CHILD_PID: AtomicU32 = AtomicU32::new(0);

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
// Freerouting's whole log is kept: it is the only place the router says how
// many connections it left unrouted (see `RoutingSummary`). Under MCP its
// stderr also carries JSON-RPC traffic, which overflowed the old 64 KB cap
// before the final score lines were written.
const MAX_STDERR_BYTES: usize = 16 * 1024 * 1024;
// Review D10: the session is read whole and parsed into a tree; the eth
// board's is 31 KB. 32 MiB leaves a thousandfold margin.
const MAX_SES_BYTES: u64 = 32 * 1024 * 1024;

/// Launch arguments for one run, with the API and MCP HTTP servers on the
/// given loopback ports. Konnect talks to Freerouting over stdio; the HTTP
/// servers only have to exist (the MCP tools call the API), so each run gets
/// fresh ports: two jobs at once do not collide, and a process already
/// holding a well-known port never receives the board.
fn server_arguments(api_port: u16, mcp_port: u16) -> Vec<String> {
    vec![
        "--api_server.enabled=true".to_string(),
        "--api_server.authentication.enabled=false".to_string(),
        format!("--api_server-endpoints=http://127.0.0.1:{api_port}"),
        "--mcp_server.enabled=true".to_string(),
        "--mcp_server.authentication.enabled=false".to_string(),
        format!("--mcp_server-endpoints=http://127.0.0.1:{mcp_port}"),
        "--mcp_server.stdio=true".to_string(),
        // Freerouting 2.3.0 (build 2026-08-07) refuses a plain-HTTP endpoint
        // unless allowed ("Can't use the endpoint … because HTTP is not
        // allowed"); its MCP tools then fail with "Internal error" because
        // they call that API. Both endpoints are loopback-only (see test).
        "--api_server.http_allowed=true".to_string(),
        "--mcp_server.http_allowed=true".to_string(),
        // It also reports usage to api.freerouting.app by default. This tool
        // promises never to send anything to a cloud service.
        "--usage_and_diagnostic_data.disable_analytics=true".to_string(),
        "--gui.enabled=false".to_string(),
    ]
}

/// Two different loopback ports free right now (the OS picks them). Both
/// listeners are held at once, so the OS cannot hand out the same port twice
/// (review D8: two binds one after the other could).
fn two_free_loopback_ports() -> Result<(u16, u16)> {
    let first = std::net::TcpListener::bind(("127.0.0.1", 0)).context("find a free loopback port")?;
    let second = std::net::TcpListener::bind(("127.0.0.1", 0)).context("find a free loopback port")?;
    Ok((first.local_addr()?.port(), second.local_addr()?.port()))
}

const REQUIRED_TOOLS: &[&str] = &[
    "create_session",
    "enqueue_job",
    "upload_job_input_from_local_file",
    "start_job",
    "get_job_details",
    "download_job_output_to_local_file",
];

#[derive(Debug, Clone)]
pub(crate) struct RouteSettings {
    pub max_passes: Option<u32>,
    pub optimizer_enabled: Option<bool>,
    /// Freerouting's own SMD fanout pre-pass (Pass 31, board run #1): off
    /// unless asked for, because its escapes neck traces to 3/4, 3/5 or 1/2
    /// of the class width and run on a wall-clock budget.
    pub freerouting_fanout: bool,
    /// The optimizer stops when a pass improves the board score by less than
    /// this fraction (Freerouting's default 0.01). With connections left
    /// unrouted the score is dominated by their penalty, so tidying gains
    /// read as 0 % and the optimizer stopped after one pass (Pass 31 #18).
    pub optimizer_improvement_threshold: Option<f64>,
    pub optimizer_max_passes: Option<u32>,
    /// Freerouting's `trace_pull_tight_accuracy` (its default 500; smaller
    /// pulls traces tighter, slower). Pass 31 review M3.
    pub pull_tight_accuracy: Option<u32>,
    pub job_timeout_seconds: Option<u64>,
    pub poll_interval: Duration,
    pub overall_timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RouteEvidence {
    pub session_id: String,
    pub job_id: String,
    pub final_state: String,
    pub poll_count: u32,
    pub elapsed_seconds: f64,
    pub ses_bytes: u64,
    pub server_protocol_version: String,
    pub diagnostics_path: Option<String>,
    /// Why Freerouting's log was not saved, when it was not.
    pub diagnostics_note: Option<String>,
    /// The router's own account of the result, parsed from its log. `None`
    /// when the log holds no score line (an older or changed Freerouting).
    pub routing: Option<RoutingSummary>,
    /// What Freerouting says it ran with, for every key Konnect set (its
    /// merged `router_settings` in the last job details), and the keys whose
    /// echoed value differs from what was sent.
    pub router_settings_applied: Value,
    pub router_settings_mismatch: Vec<String>,
}

/// The job settings Konnect sends, under the names Freerouting's
/// `POST /v1/jobs/{id}/settings` reads: it parses the body with Gson into
/// `RouterSettings`, so only the `@SerializedName`s count (docdb
/// `freerouting-2-3-0-jobcontrollerv1-java`, `-routersettings-java`). The
/// Swagger schema the MCP tool lists shows Java field names (`maxPasses`,
/// `jobTimeoutString`), which Gson ignores: until Pass 31 Konnect's
/// `max_passes` and `job_timeout_seconds` never reached the router (eth run:
/// sent `{"maxPasses":40}`, ran with `"max_passes": 9999`).
///
/// Neck-down (board run #1): `automatic_neckdown` narrows a trace to a pin
/// narrower than it (`MazeSearchAlgo`, `Pin.get_trace_neckdown_halfwidth`)
/// and the SMD fanout pre-pass retries failed escapes at 3/4, 3/5 and 1/2
/// of the class half-width (`InsertFoundConnectionAlgo
/// .insert_fanout_micro_neckdown`); both default on
/// (`freerouting-2-3-0-defaultsettings-java`). Both are always sent off,
/// the fanout unless the caller opts in. No other path in 2.3.0 lays a
/// trace under its class width (`neck_width_um` stays 0).
pub(crate) fn job_settings_body(settings: &RouteSettings) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("automatic_neckdown".to_string(), json!(false));
    body.insert("fanout".to_string(), json!({ "enabled": settings.freerouting_fanout }));
    if let Some(max_passes) = settings.max_passes {
        body.insert("max_passes".to_string(), json!(max_passes));
    }
    let mut optimizer = Map::new();
    if let Some(enabled) = settings.optimizer_enabled {
        optimizer.insert("enabled".to_string(), json!(enabled));
    }
    if let Some(threshold) = settings.optimizer_improvement_threshold {
        optimizer.insert("improvement_threshold".to_string(), json!(threshold));
    }
    if let Some(passes) = settings.optimizer_max_passes {
        optimizer.insert("max_passes".to_string(), json!(passes));
    }
    if !optimizer.is_empty() {
        body.insert("optimizer".to_string(), Value::Object(optimizer));
    }
    if let Some(seconds) = settings.job_timeout_seconds {
        body.insert("job_timeout".to_string(), Value::String(duration_string(seconds)));
    }
    if let Some(accuracy) = settings.pull_tight_accuracy {
        body.insert("trace_pull_tight_accuracy".to_string(), json!(accuracy));
    }
    body
}

/// The first value under `key` anywhere in a tool result (its parsed
/// content nests the job under `parsedTextContent[].body`).
fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(key).or_else(|| map.values().find_map(|v| find_key(v, key))),
        Value::Array(items) => items.iter().find_map(|v| find_key(v, key)),
        _ => None,
    }
}

/// The echoed value of every key Konnect sent (nested objects key by key),
/// and the keys that differ. Numbers compare as f64 (Gson echoes 0.001 as a
/// float).
pub(crate) fn applied_settings(sent: &Map<String, Value>, echoed: &Value) -> (Value, Vec<String>) {
    fn walk(prefix: &str, sent: &Map<String, Value>, echoed: &Value, applied: &mut Map<String, Value>, mismatch: &mut Vec<String>) {
        for (key, value) in sent {
            let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
            let got = echoed.get(key).cloned().unwrap_or(Value::Null);
            match value {
                Value::Object(inner) => walk(&path, inner, &got, applied, mismatch),
                _ => {
                    let same = match (value.as_f64(), got.as_f64()) {
                        (Some(a), Some(b)) => (a - b).abs() <= 1e-6 * a.abs().max(1.0),
                        _ => *value == got,
                    };
                    if !same {
                        mismatch.push(path.clone());
                    }
                    applied.insert(path, got);
                }
            }
        }
    }
    let mut applied = Map::new();
    let mut mismatch = Vec::new();
    walk("", sent, echoed, &mut applied, &mut mismatch);
    (Value::Object(applied), mismatch)
}

/// One score as Freerouting 2.x logs it: "660.59 (12 unrouted and 52 violations)".
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct RouterScore {
    pub score: f64,
    pub unrouted: u32,
    pub violations: u32,
}

/// What Freerouting reported about a job. The job state says only that the
/// job ended ("COMPLETED" even with nets left open); these numbers are the
/// router's own count of what it could not do.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct RoutingSummary {
    /// "Auto-routing stage started on board … for N unrouted items."
    pub initial_unrouted: Option<u32>,
    /// One score per auto-routing pass, in order.
    pub autoroute_passes: Vec<RouterScore>,
    /// The last final score the log states (optimizer stage if it ran,
    /// otherwise the auto-routing stage, otherwise the last pass).
    pub final_score: Option<RouterScore>,
    /// `final_score` is the last pass's score because the log has no
    /// stage-completed or optimizer line (a truncated or killed run): an
    /// estimate, not the router's final result.
    pub final_score_estimated: bool,
}

impl RoutingSummary {
    /// Complete only when the router itself reports nothing unrouted and no
    /// violations. `None` when the log said nothing either way.
    pub fn complete(&self) -> Option<bool> {
        self.final_score.map(|s| s.unrouted == 0 && s.violations == 0)
    }
}

/// Parse "S (U unrouted and V violations)" at the start of `text`.
fn parse_score(text: &str) -> Option<RouterScore> {
    let (score, rest) = text.trim_start().split_once(" (")?;
    let (unrouted, rest) = rest.split_once(" unrouted and ")?;
    let (violations, _) = rest.split_once(" violations)")?;
    Some(RouterScore {
        score: score.trim().parse().ok()?,
        unrouted: unrouted.trim().parse().ok()?,
        violations: violations.trim().parse().ok()?,
    })
}

/// Read Freerouting 2.x's log (format confirmed against 2.3.0's
/// `BatchAutorouter`, `BatchOptimizer` and `RoutingJobSchedulerActionThread`
/// messages; fixture `tests/fixtures/freerouting_2_3_0_run.log`). Lines that
/// are not log messages (MCP JSON on the same stream) are ignored.
pub(crate) fn parse_routing_log(log: &str) -> Option<RoutingSummary> {
    let mut summary = RoutingSummary { initial_unrouted: None, autoroute_passes: Vec::new(), final_score: None, final_score_estimated: false };
    let mut stage_final = None;
    let mut optimizer_final = None;
    for line in log.lines() {
        if let Some(i) = line.find("Auto-routing stage started on board") {
            if let Some(n) = line[i..].split(" for ").nth(1).and_then(|t| t.split_whitespace().next()) {
                summary.initial_unrouted = n.parse().ok().or(summary.initial_unrouted);
            }
        } else if line.contains("Auto-routing pass #") {
            if let Some(score) = line.split("with the score of ").nth(1).and_then(parse_score) {
                summary.autoroute_passes.push(score);
            }
        } else if line.contains("Auto-routing stage completed") {
            if summary.initial_unrouted.is_none() {
                summary.initial_unrouted = line
                    .split("started with ")
                    .nth(1)
                    .and_then(|t| t.split_whitespace().next())
                    .and_then(|n| n.parse().ok());
            }
            stage_final = line.split("final score: ").nth(1).and_then(parse_score).or(stage_final);
        } else if line.contains("Optimization stage completed") {
            optimizer_final = line.split("final score: ").nth(1).and_then(parse_score).or(optimizer_final);
        }
    }
    summary.final_score = optimizer_final.or(stage_final);
    if summary.final_score.is_none() {
        summary.final_score = summary.autoroute_passes.last().copied();
        summary.final_score_estimated = summary.final_score.is_some();
    }
    (summary.initial_unrouted.is_some() || summary.final_score.is_some()).then_some(summary)
}

/// The configured Java executable, set once at start-up from `java_path`.
static JAVA_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Use `path` for every Freerouting run of this process. A blank path means
/// "not configured"; the first nonblank one wins.
pub fn configure_java(path: &Path) {
    if !path.as_os_str().to_string_lossy().trim().is_empty() {
        let _ = JAVA_PATH.set(path.to_path_buf());
    }
}

/// The Java executable Freerouting is started with: `java_path` from the
/// configuration, else `java` from `PATH`.
pub(crate) fn java_program() -> PathBuf {
    JAVA_PATH.get().cloned().unwrap_or_else(|| PathBuf::from("java"))
}

/// The Java releases named by an `UnsupportedClassVersionError`: (needed by
/// the JAR, provided by the runtime). A class file version is the Java
/// release plus 44 (JVM specification, table 4.1-A).
pub(crate) fn java_version_mismatch(log: &str) -> Option<(u32, u32)> {
    let number_after = |marker: &str| -> Option<u32> {
        let rest = &log[log.find(marker)? + marker.len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()?.checked_sub(44)
    };
    if !log.contains("UnsupportedClassVersionError") {
        return None;
    }
    Some((number_after("(class file version ")?, number_after("class file versions up to ")?))
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BridgeProbe {
    pub native_mcp_available: bool,
    pub bridge_available: bool,
    pub server_protocol_version: Option<String>,
    pub tool_count: usize,
    pub diagnostics: Option<String>,
    pub error: Option<String>,
}

pub(crate) async fn probe_local(jar: &Path) -> BridgeProbe {
    let mut client = match LocalMcpClient::start(jar).await {
        Ok(client) => client,
        Err(error) => {
            return BridgeProbe {
                native_mcp_available: false,
                bridge_available: false,
                server_protocol_version: None,
                tool_count: 0,
                diagnostics: None,
                error: Some(format!("{error:#}")),
            };
        }
    };
    let server_protocol_version = Some(client.server_protocol_version.clone());
    let contract = async {
        let tools = client.list_tools().await?;
        validate_tool_contracts(&tools)?;
        let missing = REQUIRED_TOOLS
            .iter()
            .filter(|name| !tools.contains_key(**name))
            .copied()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            bail!(
                "Freerouting MCP is missing required tool(s): {}",
                missing.join(", ")
            );
        }
        Ok::<usize, anyhow::Error>(tools.len())
    }
    .await;
    let diagnostics = client.close().await;
    match contract {
        Ok(tool_count) => BridgeProbe {
            native_mcp_available: true,
            bridge_available: true,
            server_protocol_version,
            tool_count,
            diagnostics: (!diagnostics.is_empty()).then_some(diagnostics),
            error: None,
        },
        Err(error) => BridgeProbe {
            native_mcp_available: true,
            bridge_available: false,
            server_protocol_version,
            tool_count: 0,
            diagnostics: (!diagnostics.is_empty()).then_some(diagnostics),
            error: Some(format!("{error:#}")),
        },
    }
}

pub(crate) async fn route_local(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
) -> Result<RouteEvidence> {
    validate_inputs(jar, dsn, ses_output, settings)?;
    if let Some(parent) = ses_output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create SES output directory {}", parent.display()))?;
    }
    let temporary = temporary_output_path(ses_output)?;
    if temporary.exists() {
        bail!(
            "temporary SES output already exists: {}",
            temporary.display()
        );
    }
    // Review D1, D7: the hidden temporary SES goes on every way out of this
    // function, a dropped (cancelled) call included.
    let temporary = RemoveOnDrop(temporary);

    let mut client = match LocalMcpClient::start_logged(jar).await {
        Ok(client) => client,
        Err((error, diagnostics)) => {
            let (log, _) = write_diagnostics(ses_output, &diagnostics).await;
            return Err(router_error(error, &diagnostics, log.as_deref()));
        }
    };
    let started = Instant::now();
    let route_result = match timeout(
        settings.overall_timeout,
        run_state_machine(&mut client, dsn, &temporary.0, settings, started),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "Freerouting MCP job exceeded the overall timeout of {} seconds",
            settings.overall_timeout.as_secs()
        )),
    };
    let diagnostics = client.close().await;
    // Review D1: the log is diagnostics. A name already taken (an earlier
    // failed run's log) gets a fresh name, and a log that cannot be written
    // never throws a finished route away.
    let (diagnostics_path, diagnostics_note) = write_diagnostics(ses_output, &diagnostics).await;
    let evidence = route_result.map_err(|error| router_error(error, &diagnostics, diagnostics_path.as_deref()))?;
    let log_hint = || match &diagnostics_path {
        Some(path) => format!("Freerouting's log: {path}"),
        None => "Freerouting's log was not saved".to_string(),
    };

    let metadata = tokio::fs::metadata(&temporary.0)
        .await
        .with_context(|| format!("Freerouting did not create {} ({})", temporary.0.display(), log_hint()))?;
    if metadata.len() == 0 || metadata.len() > MAX_SES_BYTES {
        bail!(
            "Freerouting SES size {} is outside the supported range 1..={MAX_SES_BYTES} ({})",
            metadata.len(),
            log_hint()
        );
    }
    let ses_source = tokio::fs::read_to_string(&temporary.0)
        .await
        .with_context(|| format!("read Freerouting SES {}", temporary.0.display()))?;
    let tree = konnect_sexp::parse_sexp(&ses_source).with_context(|| format!("parse Freerouting SES output ({})", log_hint()))?;
    if tree.head() != Some("session") {
        bail!("Freerouting output is not a Specctra SES session ({})", log_hint());
    }
    konnect_sexp::write_new_atomic(ses_output, &ses_source)
        .with_context(|| format!("create SES output {}", ses_output.display()))?;
    drop(temporary);
    Ok(RouteEvidence {
        ses_bytes: metadata.len(),
        diagnostics_path,
        diagnostics_note,
        routing: parse_routing_log(&diagnostics),
        ..evidence
    })
}

/// A file removed when this guard goes out of scope, however that happens.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Lines and bytes of Freerouting's log an error message carries (review
/// D2): the reason comes first, then this tail; the whole log is on disk.
const ERROR_TAIL_LINES: usize = 40;
const ERROR_TAIL_BYTES: usize = 4 * 1024;

/// The last `ERROR_TAIL_LINES` lines of the log, cut to its last
/// `ERROR_TAIL_BYTES` bytes (on a character boundary).
fn log_tail(diagnostics: &str) -> String {
    let lines: Vec<&str> = diagnostics.lines().collect();
    let tail = lines[lines.len().saturating_sub(ERROR_TAIL_LINES)..].join("\n");
    if tail.len() <= ERROR_TAIL_BYTES {
        return tail;
    }
    let mut cut = tail.len() - ERROR_TAIL_BYTES;
    while !tail.is_char_boundary(cut) {
        cut += 1;
    }
    format!("…{}", &tail[cut..])
}

/// A routing error: the reason first, then a bounded tail of Freerouting's
/// log and where the whole log is (review D2: the error used to be the
/// whole stderr, up to 16 MiB, with the reason on its last line).
fn router_error(error: anyhow::Error, diagnostics: &str, log_path: Option<&str>) -> anyhow::Error {
    if diagnostics.is_empty() {
        return error;
    }
    let whole = match log_path {
        Some(path) => format!("whole log, {} bytes: {path}", diagnostics.len()),
        None => format!("the whole log ({} bytes) could not be saved", diagnostics.len()),
    };
    anyhow::anyhow!("{error:#}. Last lines of Freerouting's log ({whole}):\n{}", log_tail(diagnostics))
}

/// Save Freerouting's log beside the session as `<stem>.freerouting.log`,
/// or `<stem>.freerouting-<n>.log` when that name is taken (a log of an
/// earlier run is never overwritten). Returns the path, or a note saying
/// why nothing was saved; never an error.
async fn write_diagnostics(output: &Path, diagnostics: &str) -> (Option<String>, Option<String>) {
    if diagnostics.is_empty() {
        return (None, None);
    }
    let mut last_error = None;
    for n in 1..=100u32 {
        let path = if n == 1 { output.with_extension("freerouting.log") } else { output.with_extension(format!("freerouting-{n}.log")) };
        if path.exists() {
            continue;
        }
        match konnect_sexp::write_new_atomic(&path, diagnostics) {
            Ok(()) => return (Some(path.display().to_string()), None),
            Err(error) => last_error = Some(format!("{}: {error}", path.display())),
        }
    }
    let note = format!(
        "Freerouting's log was not saved ({})",
        last_error.unwrap_or_else(|| "100 log names beside the session are taken".to_string())
    );
    tracing::warn!("{note}");
    (None, Some(note))
}

fn validate_inputs(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
) -> Result<()> {
    if !jar.is_file() {
        bail!("Freerouting JAR does not exist: {}", jar.display());
    }
    if !dsn.is_file() || !extension_is(dsn, "dsn") {
        bail!("DSN input must be an existing .dsn file: {}", dsn.display());
    }
    if !extension_is(ses_output, "ses") {
        bail!("SES output must have the .ses extension");
    }
    if ses_output.exists() {
        bail!("SES output already exists: {}", ses_output.display());
    }
    if let Some(max_passes) = settings.max_passes {
        if !(1..=100).contains(&max_passes) {
            bail!("max_passes must be between 1 and 100");
        }
    }
    if settings.poll_interval < Duration::from_secs(2)
        || settings.poll_interval > Duration::from_secs(5)
    {
        bail!("poll interval must be between 2 and 5 seconds");
    }
    let minimum_overall_timeout = if cfg!(test) {
        Duration::from_millis(1)
    } else {
        Duration::from_secs(10)
    };
    if settings.overall_timeout < minimum_overall_timeout
        || settings.overall_timeout > Duration::from_secs(86_400)
    {
        bail!("overall timeout must be between 10 and 86400 seconds");
    }
    if settings
        .job_timeout_seconds
        .is_some_and(|seconds| seconds == 0 || seconds > 86_400)
    {
        bail!("job_timeout_seconds must be between 1 and 86400");
    }
    // Review D9: a job timeout at or past the overall timeout means Konnect
    // kills the job before Freerouting returns what it has: everything lost.
    if let Some(seconds) = settings.job_timeout_seconds {
        if Duration::from_secs(seconds) >= settings.overall_timeout {
            bail!(
                "job_timeout_seconds ({seconds}) must be less than the overall timeout ({} s): Konnect would kill the job before Freerouting returns its result. Omit job_timeout_seconds for the default, or raise overall_timeout_seconds",
                settings.overall_timeout.as_secs_f64()
            );
        }
    }
    if let Some(threshold) = settings.optimizer_improvement_threshold {
        if !threshold.is_finite() || !(0.0..=0.1).contains(&threshold) {
            bail!("optimizer_improvement_threshold must be between 0 and 0.1 (got {threshold})");
        }
    }
    if settings.optimizer_max_passes.is_some_and(|passes| !(1..=1000).contains(&passes)) {
        bail!("optimizer_max_passes must be between 1 and 1000");
    }
    if settings.pull_tight_accuracy.is_some_and(|accuracy| !(1..=10_000).contains(&accuracy)) {
        bail!("pull_tight_accuracy must be between 1 and 10000");
    }
    Ok(())
}

async fn run_state_machine(
    client: &mut LocalMcpClient,
    dsn: &Path,
    temporary: &Path,
    settings: &RouteSettings,
    started: Instant,
) -> Result<RouteEvidence> {
    let tools = client.list_tools().await?;
    validate_tool_contracts(&tools)?;
    let missing = REQUIRED_TOOLS
        .iter()
        .filter(|name| !tools.contains_key(**name))
        .copied()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        bail!(
            "Freerouting MCP is missing required tool(s): {}",
            missing.join(", ")
        );
    }

    let session = client.call_tool("create_session", json!({})).await?;
    let session_id = required_string(&session, &["sessionId", "session_id", "id"], "session id")?;
    let job = client
        .call_tool(
            "enqueue_job",
            json!({ "body": { "session_id": session_id } }),
        )
        .await?;
    let job_id = required_string(&job, &["jobId", "job_id", "id"], "job id")?;
    client
        .call_tool(
            "upload_job_input_from_local_file",
            json!({ "jobId": job_id, "filePath": absolute_utf8(dsn)? }),
        )
        .await?;

    let job_settings = job_settings_body(settings);
    {
        if !tools.contains_key("update_job_settings") {
            bail!("Freerouting MCP does not expose update_job_settings");
        }
        client
            .call_tool(
                "update_job_settings",
                json!({ "path": { "jobId": job_id }, "body": job_settings }),
            )
            .await?;
    }
    client
        .call_tool("start_job", json!({ "path": { "jobId": job_id } }))
        .await?;

    let mut poll_count = 0u32;
    let mut echoed = Value::Null;
    let final_state = loop {
        let details = client
            .call_tool("get_job_details", json!({ "path": { "jobId": job_id } }))
            .await?;
        poll_count = poll_count.saturating_add(1);
        if let Some(router) = find_key(&details, "router_settings").filter(|r| r.get("automatic_neckdown").is_some()) {
            echoed = router.clone();
        }
        let state = required_string(&details, &["state", "status"], "job state")?;
        match state.to_ascii_uppercase().as_str() {
            "COMPLETED" => break "COMPLETED".to_string(),
            "FAILED" | "CANCELLED" | "CANCELED" => {
                bail!("Freerouting job {job_id} ended in state {state}")
            }
            _ => tokio::time::sleep(settings.poll_interval).await,
        }
    };

    let applied = if echoed.is_null() {
        (Value::Null, vec!["(Freerouting echoed no router_settings)".to_string()])
    } else {
        applied_settings(&job_settings, &echoed)
    };
    client
        .call_tool(
            "download_job_output_to_local_file",
            json!({ "jobId": job_id, "filePath": absolute_utf8(temporary)? }),
        )
        .await?;
    Ok(RouteEvidence {
        session_id,
        job_id,
        final_state,
        poll_count,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        ses_bytes: 0,
        server_protocol_version: client.server_protocol_version.clone(),
        diagnostics_path: None,
        diagnostics_note: None,
        routing: None,
        router_settings_applied: applied.0,
        router_settings_mismatch: applied.1,
    })
}

fn validate_tool_contracts(tools: &BTreeMap<String, Value>) -> Result<()> {
    for (tool, paths) in [
        ("enqueue_job", &[(&["body", "session_id"][..], false)][..]),
        (
            "upload_job_input_from_local_file",
            &[(&["jobId"][..], true), (&["filePath"][..], true)][..],
        ),
        ("start_job", &[(&["path", "jobId"][..], true)][..]),
        ("get_job_details", &[(&["path", "jobId"][..], true)][..]),
        (
            "download_job_output_to_local_file",
            &[(&["jobId"][..], true), (&["filePath"][..], true)][..],
        ),
    ] {
        let schema = tools
            .get(tool)
            .with_context(|| format!("Freerouting MCP is missing required tool '{tool}'"))?;
        for (path, leaf_must_be_required) in paths {
            require_schema_path(tool, schema, path, *leaf_must_be_required)?;
        }
    }
    Ok(())
}

fn require_schema_path(
    tool: &str,
    schema: &Value,
    path: &[&str],
    leaf_must_be_required: bool,
) -> Result<()> {
    let mut current = schema;
    for (index, key) in path.iter().enumerate() {
        if current.get("type").and_then(Value::as_str) != Some("object") {
            bail!(
                "Freerouting MCP tool '{tool}' has an incompatible input schema at '{}'",
                path.join(".")
            );
        }
        let required = current
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(key)));
        if !required && (index + 1 < path.len() || leaf_must_be_required) {
            bail!(
                "Freerouting MCP tool '{tool}' does not require argument '{}'",
                path.join(".")
            );
        }
        current = current
            .get("properties")
            .and_then(|properties| properties.get(*key))
            .with_context(|| {
                format!(
                    "Freerouting MCP tool '{tool}' has no argument '{}'",
                    path.join(".")
                )
            })?;
    }
    Ok(())
}

struct LocalMcpClient {
    child: Option<Child>,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_task: Option<JoinHandle<String>>,
    next_id: u64,
    server_protocol_version: String,
}

impl LocalMcpClient {
    /// Start for a probe: a start-up error carries a bounded tail of
    /// Freerouting's log (review D2).
    async fn start(jar: &Path) -> Result<Self> {
        Self::start_logged(jar).await.map_err(|(error, diagnostics)| router_error(error, &diagnostics, None))
    }

    /// Start and initialize; on failure, the error and Freerouting's whole
    /// stderr. A start that fails fast (not the start-up timeout, not a
    /// missing `java`) is tried once more with new ports (review D8: another
    /// process may take a port between Konnect choosing it and Java binding
    /// it).
    async fn start_logged(jar: &Path) -> std::result::Result<Self, (anyhow::Error, String)> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut client = Self::spawn(jar).map_err(|error| (error, String::new()))?;
            match client.initialize().await {
                Ok(()) => return Ok(client),
                Err(error) => {
                    let diagnostics = client.close().await;
                    let timed_out = format!("{error:#}").contains("timed out");
                    if attempt >= 2 || timed_out {
                        return Err((error, diagnostics));
                    }
                    tracing::warn!("Freerouting MCP start failed ({error:#}); retrying once with new ports");
                }
            }
        }
    }

    fn spawn(jar: &Path) -> Result<Self> {
        let mut command = Command::new(java_program());
        command
            .arg("-jar")
            .arg(jar)
            .args({
                let (api, mcp) = two_free_loopback_ports()?;
                server_arguments(api, mcp)
            })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .context("start local Freerouting MCP server")?;
        #[cfg(test)]
        if let Some(pid) = child.id() {
            LAST_CHILD_PID.store(pid, Ordering::SeqCst);
        }
        let stdin = child.stdin.take().context("Freerouting MCP has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("Freerouting MCP has no stdout")?;
        let stderr = child
            .stderr
            .take()
            .context("Freerouting MCP has no stderr")?;
        let stderr_task = tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut bytes = Vec::new();
            let _ = reader
                .take(MAX_STDERR_BYTES as u64)
                .read_to_end(&mut bytes)
                .await;
            String::from_utf8_lossy(&bytes).trim().to_string()
        });
        Ok(Self {
            child: Some(child),
            stdin,
            stdout: BufReader::new(stdout).lines(),
            stderr_task: Some(stderr_task),
            next_id: 1,
            server_protocol_version: String::new(),
        })
    }

    async fn initialize(&mut self) -> Result<()> {
        let initialize = timeout(
            STARTUP_TIMEOUT,
            self.request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "Konnect", "version": env!("CARGO_PKG_VERSION") }
                }),
                STARTUP_TIMEOUT,
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Freerouting MCP initialization timed out"))??;
        self.server_protocol_version = find_string(&initialize, &["protocolVersion"])
            .unwrap_or_else(|| MCP_PROTOCOL_VERSION.to_string());
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    async fn list_tools(&mut self) -> Result<BTreeMap<String, Value>> {
        let result = self
            .request("tools/list", json!({}), REQUEST_TIMEOUT)
            .await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .context("Freerouting tools/list returned no tools array")?;
        tools
            .iter()
            .map(|tool| {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .context("Freerouting tools/list contains an unnamed tool")?;
                let schema = tool
                    .get("inputSchema")
                    .cloned()
                    .context("Freerouting tools/list contains a tool without inputSchema")?;
                Ok((name, schema))
            })
            .collect()
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let result = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
                REQUEST_TIMEOUT,
            )
            .await
            .with_context(|| format!("call Freerouting MCP tool '{name}'"))?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            bail!(
                "Freerouting MCP tool '{name}' returned an error: {}",
                compact(&result)
            );
        }
        Ok(expand_text_content(result))
    }

    async fn request(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await?;
        let deadline = Instant::now() + limit;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("Freerouting MCP request '{method}' timed out");
            }
            let line = timeout(remaining, self.stdout.next_line())
                .await
                .map_err(|_| anyhow::anyhow!("Freerouting MCP request '{method}' timed out"))??
                .context("Freerouting MCP closed stdout before responding")?;
            if line.trim().is_empty() {
                continue;
            }
            let response: Value = serde_json::from_str(&line)
                .with_context(|| format!("Freerouting MCP emitted non-JSON stdout: {line}"))?;
            if response.get("id") != Some(&json!(id)) {
                if response.get("method").is_some() {
                    continue;
                }
                bail!("Freerouting MCP returned an unexpected response id");
            }
            if let Some(error) = response.get("error") {
                bail!(
                    "Freerouting MCP request '{method}' failed: {}",
                    compact(error)
                );
            }
            return response
                .get("result")
                .cloned()
                .context("Freerouting MCP response has no result");
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.write_json(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    async fn write_json(&mut self, value: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .context("write Freerouting MCP stdin")?;
        self.stdin
            .flush()
            .await
            .context("flush Freerouting MCP stdin")
    }

    async fn close(mut self) -> String {
        let _ = self.stdin.shutdown().await;
        if let Some(mut child) = self.child.take() {
            if timeout(SHUTDOWN_TIMEOUT, child.wait()).await.is_err() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        match self.stderr_task.take() {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        }
    }
}

impl Drop for LocalMcpClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

fn expand_text_content(mut result: Value) -> Value {
    let parsed = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .collect::<Vec<_>>();
    if let Some(object) = result.as_object_mut() {
        object.insert("parsedTextContent".to_string(), Value::Array(parsed));
    }
    result
}

fn required_string(value: &Value, keys: &[&str], label: &str) -> Result<String> {
    find_string(value, keys).with_context(|| {
        format!(
            "Freerouting MCP response has no {label}: {}",
            compact(value)
        )
    })
}

fn find_string(value: &Value, keys: &[&str]) -> Option<String> {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if keys
                    .iter()
                    .any(|candidate| key.eq_ignore_ascii_case(candidate))
                {
                    if let Some(value) = value.as_str() {
                        return Some(value.to_string());
                    }
                }
            }
            object.values().find_map(|value| find_string(value, keys))
        }
        Value::Array(values) => values.iter().find_map(|value| find_string(value, keys)),
        _ => None,
    }
}

fn absolute_utf8(path: &Path) -> Result<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    absolute
        .to_str()
        .map(str::to_string)
        .with_context(|| format!("path is not UTF-8: {}", absolute.display()))
}

fn temporary_output_path(output: &Path) -> Result<PathBuf> {
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .context("SES output has no UTF-8 filename")?;
    Ok(parent.join(format!(".{name}.konnect-{}.tmp.ses", uuid::Uuid::new_v4())))
}

fn duration_string(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

fn extension_is(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

fn compact(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 2_000 {
        let truncated: String = text.chars().take(2_000).collect();
        format!("{truncated}...")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use konnect_ipc::{IpcEffectiveRoutingRules, IpcRoutingRules};

    #[cfg(windows)]
    fn process_is_running(pid: u32) -> bool {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .expect("run tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    }

    #[cfg(not(windows))]
    fn process_is_running(pid: u32) -> bool {
        std::process::Command::new("sh")
            .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
            .status()
            .expect("probe process")
            .success()
    }

    async fn wait_for_process_exit(pid: u32) -> bool {
        for _ in 0..50 {
            if !process_is_running(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    fn routing_rules() -> IpcEffectiveRoutingRules {
        ["GND", "VCC"]
            .into_iter()
            .map(|net| {
                (
                    net.to_string(),
                    IpcRoutingRules {
                        class_name: "Default".to_string(),
                        constituents: vec!["Default".to_string()],
                        track_width_mm: Some(0.25),
                        clearance_mm: Some(0.2),
                        via_diameter_mm: Some(0.6),
                        via_drill_mm: Some(0.3),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn nested_and_text_wrapped_identifiers_are_found() {
        let value = expand_text_content(json!({
            "content": [{ "type": "text", "text": "{\"data\":{\"sessionId\":\"abc\"}}" }]
        }));
        assert_eq!(find_string(&value, &["sessionId"]), Some("abc".to_string()));
    }

    #[test]
    fn duration_settings_use_documented_shape() {
        assert_eq!(duration_string(5 * 60), "00:05:00");
        assert_eq!(duration_string(25 * 60 * 60), "25:00:00");
    }

    #[test]
    fn output_path_is_unique_and_stays_beside_destination() {
        let output = Path::new("build/board.ses");
        let first = temporary_output_path(output).unwrap();
        let second = temporary_output_path(output).unwrap();
        assert_eq!(first.parent(), output.parent());
        assert_ne!(first, second);
        assert!(extension_is(&first, "ses"));
    }

    #[test]
    fn each_run_gets_its_own_free_ports() {
        for _ in 0..200 {
            let (a, b) = two_free_loopback_ports().unwrap();
            assert!(a > 0 && b > 0);
            assert_ne!(a, b, "the API and MCP servers were given one port");
        }
    }

    #[test]
    fn unauthenticated_servers_are_forced_to_loopback() {
        let arguments = server_arguments(41001, 41002);
        let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
        assert!(has("--api_server.authentication.enabled=false"));
        assert!(has("--api_server-endpoints=http://127.0.0.1:41001"));
        assert!(has("--mcp_server.authentication.enabled=false"));
        assert!(has("--mcp_server-endpoints=http://127.0.0.1:41002"));
        assert!(has("--usage_and_diagnostic_data.disable_analytics=true"));
        assert!(!arguments
            .iter()
            .any(|argument| argument.contains("0.0.0.0")));
    }

    #[test]
    fn required_tool_schema_drift_is_refused_before_routing() {
        let object = |properties: Value, required: Value| json!({ "type": "object", "properties": properties, "required": required });
        let mut tools = BTreeMap::new();
        tools.insert("enqueue_job".into(), object(json!({"body": object(json!({"session_id": {"type":"string"}}), json!(["session_id"]))}), json!(["body"])));
        tools.insert(
            "upload_job_input_from_local_file".into(),
            object(
                json!({"jobId":{"type":"string"},"filePath":{"type":"string"}}),
                json!(["jobId", "filePath"]),
            ),
        );
        tools.insert(
            "start_job".into(),
            object(
                json!({"path": object(json!({"jobId":{"type":"string"}}), json!(["jobId"]))}),
                json!(["path"]),
            ),
        );
        tools.insert("get_job_details".into(), tools["start_job"].clone());
        tools.insert(
            "download_job_output_to_local_file".into(),
            tools["upload_job_input_from_local_file"].clone(),
        );
        validate_tool_contracts(&tools).unwrap();

        tools.get_mut("start_job").unwrap()["properties"]["path"]["required"] = json!([]);
        let error = validate_tool_contracts(&tools).unwrap_err().to_string();
        assert!(
            error.contains("start_job") && error.contains("path.jobId"),
            "{error}"
        );
    }

    /// Review D1: a log left by an earlier run keeps its name and content;
    /// this run's log gets the next free name, and nothing fails.
    #[tokio::test]
    async fn a_leftover_log_is_kept_and_the_new_log_gets_a_free_name() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("board.ses");
        std::fs::write(temp.path().join("board.freerouting.log"), "earlier run").unwrap();
        let (path, note) = write_diagnostics(&output, "this run").await;
        let path = path.expect("the log is saved under another name");
        assert!(note.is_none());
        assert!(path.ends_with("board.freerouting-2.log"), "{path}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "this run");
        assert_eq!(std::fs::read_to_string(temp.path().join("board.freerouting.log")).unwrap(), "earlier run");
        let (third, _) = write_diagnostics(&output, "third").await;
        assert!(third.unwrap().ends_with("board.freerouting-3.log"));
        assert_eq!(write_diagnostics(&output, "").await, (None, None));
    }

    /// Review D1: a log that cannot be written at all is a note, not an error.
    #[tokio::test]
    async fn an_unwritable_log_is_a_note_not_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("missing-dir").join("board.ses");
        let (path, note) = write_diagnostics(&output, "log").await;
        assert!(path.is_none());
        assert!(note.unwrap().contains("not saved"));
    }

    /// Review D2: a routing error starts with the reason, carries a bounded
    /// tail of the log, and names the saved log.
    #[test]
    fn a_routing_error_is_the_reason_a_bounded_tail_and_the_log_path() {
        let mut log = String::new();
        let mut i = 0;
        while log.len() < 141_000 {
            log.push_str(&format!("2026-12-04 19:24:{:02}.262 INFO line {i} {}\n", i % 60, "x".repeat(120)));
            i += 1;
        }
        log.push_str("2026-12-04 19:24:44.000 INFO the last line");
        let reason = anyhow::anyhow!("Freerouting MCP job exceeded the overall timeout of 25 seconds");
        let text = format!("Freerouting MCP routing failed: {:#}", router_error(reason, &log, Some("/x/job.freerouting.log")));
        assert!(text.starts_with("Freerouting MCP routing failed: Freerouting MCP job exceeded the overall timeout of 25 seconds."), "{}", &text[..200]);
        assert!(text.len() < ERROR_TAIL_BYTES + 400, "error text {} bytes", text.len());
        assert!(text.contains("/x/job.freerouting.log") && text.contains(&format!("{} bytes", log.len())));
        assert!(text.ends_with("the last line"));
        assert!(text.lines().count() <= ERROR_TAIL_LINES + 2);
        // Multi-byte characters at the cut never split.
        let wide = "é".repeat(10_000);
        assert!(log_tail(&wide).len() <= ERROR_TAIL_BYTES + 4);
        // Without a saved log the error still says how long it was.
        let unsaved = format!("{:#}", router_error(anyhow::anyhow!("boom"), "a\nb", None));
        assert!(unsaved.starts_with("boom. ") && unsaved.contains("could not be saved") && unsaved.ends_with("a\nb"), "{unsaved}");
        // No log: the reason alone.
        assert_eq!(format!("{:#}", router_error(anyhow::anyhow!("boom"), "", None)), "boom");
    }

    /// Review D7: the temporary SES guard removes its file when the future
    /// holding it is dropped mid-await (a cancelled tool call).
    #[tokio::test]
    async fn the_temporary_session_goes_when_the_call_is_cancelled() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".board.ses.konnect-x.tmp.ses");
        std::fs::write(&path, "(session)").unwrap();
        let held = path.clone();
        let task = tokio::spawn(async move {
            let _guard = RemoveOnDrop(held);
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(path.exists());
        task.abort();
        let _ = task.await;
        assert!(!path.exists(), "a cancelled call left the temporary session");
    }

    /// Review D9: numbers that would lose the job or that Freerouting does
    /// not take are refused before the router starts.
    #[test]
    fn job_timeouts_and_router_numbers_are_range_checked() {
        let temp = tempfile::tempdir().unwrap();
        let jar = temp.path().join("fr.jar");
        let dsn = temp.path().join("b.dsn");
        std::fs::write(&jar, "").unwrap();
        std::fs::write(&dsn, "(pcb x)").unwrap();
        let ses = temp.path().join("b.ses");
        let base = RouteSettings {
            max_passes: Some(2),
            optimizer_enabled: Some(true),
            freerouting_fanout: false,
            optimizer_improvement_threshold: Some(0.001),
            optimizer_max_passes: Some(10),
            pull_tight_accuracy: Some(500),
            job_timeout_seconds: Some(810),
            poll_interval: Duration::from_secs(3),
            overall_timeout: Duration::from_secs(900),
        };
        validate_inputs(&jar, &dsn, &ses, &base).unwrap();
        let refused = |change: &dyn Fn(&mut RouteSettings)| {
            let mut s = base.clone();
            change(&mut s);
            format!("{:#}", validate_inputs(&jar, &dsn, &ses, &s).unwrap_err())
        };
        assert!(refused(&|s| s.job_timeout_seconds = Some(900)).contains("must be less than the overall timeout"));
        assert!(refused(&|s| s.job_timeout_seconds = Some(3000)).contains("must be less than the overall timeout"));
        assert!(refused(&|s| s.optimizer_improvement_threshold = Some(f64::NAN)).contains("optimizer_improvement_threshold"));
        assert!(refused(&|s| s.optimizer_improvement_threshold = Some(-0.1)).contains("optimizer_improvement_threshold"));
        assert!(refused(&|s| s.optimizer_improvement_threshold = Some(0.5)).contains("optimizer_improvement_threshold"));
        assert!(refused(&|s| s.pull_tight_accuracy = Some(0)).contains("pull_tight_accuracy"));
        assert!(refused(&|s| s.optimizer_max_passes = Some(0)).contains("optimizer_max_passes"));
        let mut ok = base.clone();
        ok.job_timeout_seconds = Some(899);
        validate_inputs(&jar, &dsn, &ses, &ok).unwrap();
        ok.job_timeout_seconds = None;
        validate_inputs(&jar, &dsn, &ses, &ok).unwrap();
    }

    #[tokio::test]
    async fn stderr_diagnostics_are_preserved_beside_the_requested_output() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("board.ses");
        let path = write_diagnostics(&output, "router failed at pass 3")
            .await
            .0
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "router failed at pass 3"
        );
    }

    /// Optional local parity check for Freerouting's actual stdio MCP state
    /// machine. CI does not install Java or Freerouting.
    #[tokio::test]
    #[ignore = "requires Java and FREEROUTING_JAR"]
    async fn native_mcp_routes_the_export_fixture() {
        let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
        let source = include_str!("../tests/fixtures/specctra_two_resistors.kicad_pcb");
        let temp = tempfile::tempdir().unwrap();
        let board = temp.path().join("board.kicad_pcb");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&board, source).unwrap();
        let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
        std::fs::write(&dsn, export.dsn).unwrap();

        let evidence = route_local(
            &jar,
            &dsn,
            &ses,
            &RouteSettings {
                max_passes: Some(2),
                optimizer_enabled: Some(false),
                freerouting_fanout: false,
                optimizer_improvement_threshold: None,
                optimizer_max_passes: None,
                pull_tight_accuracy: None,
                job_timeout_seconds: Some(240),
                poll_interval: Duration::from_secs(2),
                overall_timeout: Duration::from_secs(300),
            },
        )
        .await
        .unwrap();
        assert_eq!(evidence.final_state, "COMPLETED");
        assert!(evidence.ses_bytes > 0);
        assert!(ses.is_file());
        // Pass 31 #1: Freerouting echoes the settings Konnect sent.
        assert!(evidence.router_settings_mismatch.is_empty(), "{:?} {}", evidence.router_settings_mismatch, evidence.router_settings_applied);
        assert_eq!(evidence.router_settings_applied["automatic_neckdown"], false);
        assert_eq!(evidence.router_settings_applied["fanout.enabled"], false);
        assert_eq!(evidence.router_settings_applied["max_passes"], 2);
    }

    #[tokio::test]
    #[ignore = "requires Java and FREEROUTING_JAR"]
    async fn overall_timeout_closes_child_and_removes_partial_output() {
        let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
        let source = include_str!("../tests/fixtures/specctra_two_resistors.kicad_pcb");
        let temp = tempfile::tempdir().unwrap();
        let board = temp.path().join("board.kicad_pcb");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&board, source).unwrap();
        let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
        std::fs::write(&dsn, export.dsn).unwrap();

        let error = format!(
            "{:#}",
            route_local(
                &jar,
                &dsn,
                &ses,
                &RouteSettings {
                    max_passes: Some(100),
                    optimizer_enabled: Some(true),
                    freerouting_fanout: false,
                    optimizer_improvement_threshold: None,
                    optimizer_max_passes: None,
                    pull_tight_accuracy: None,
                    job_timeout_seconds: None,
                    poll_interval: Duration::from_secs(5),
                    overall_timeout: Duration::from_millis(100),
                },
            )
            .await
            .unwrap_err()
        );
        assert!(error.contains("overall timeout"), "{error}");
        let pid = LAST_CHILD_PID.load(Ordering::SeqCst);
        assert!(
            wait_for_process_exit(pid).await,
            "Freerouting child {pid} survived timeout"
        );
        assert!(!ses.exists());
        assert!(
            std::fs::read_dir(temp.path()).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp.ses")),
            "timeout left a temporary SES"
        );
    }

    #[tokio::test]
    #[ignore = "requires Java and FREEROUTING_JAR"]
    async fn cancelling_route_reaps_the_owned_child() {
        let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
        let source = include_str!("../tests/fixtures/specctra_two_resistors.kicad_pcb");
        let temp = tempfile::tempdir().unwrap();
        let board = temp.path().join("board.kicad_pcb");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&board, source).unwrap();
        let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
        std::fs::write(&dsn, export.dsn).unwrap();

        LAST_CHILD_PID.store(0, Ordering::SeqCst);
        let task = tokio::spawn(async move {
            route_local(
                &jar,
                &dsn,
                &ses,
                &RouteSettings {
                    max_passes: Some(100),
                    optimizer_enabled: Some(true),
                    freerouting_fanout: false,
                    optimizer_improvement_threshold: None,
                    optimizer_max_passes: None,
                    pull_tight_accuracy: None,
                    job_timeout_seconds: Some(240),
                    poll_interval: Duration::from_secs(5),
                    overall_timeout: Duration::from_secs(300),
                },
            )
            .await
        });
        let pid = loop {
            let pid = LAST_CHILD_PID.load(Ordering::SeqCst);
            if pid != 0 {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        task.abort();
        let _ = task.await;
        assert!(
            wait_for_process_exit(pid).await,
            "Freerouting child {pid} survived cancellation"
        );
    }
}

#[cfg(test)]
mod routing_log_tests {
    use super::*;

    const RUN: &str = include_str!("../tests/fixtures/freerouting_2_3_0_run.log");

    /// A real Freerouting 2.3.0 run on the module board's DSN (5 passes):
    /// the job ends "COMPLETED", but the router itself reports 12 unrouted
    /// and 52 violations.
    #[test]
    fn a_real_log_yields_the_routers_own_counts() {
        let summary = parse_routing_log(RUN).expect("score lines present");
        assert_eq!(summary.initial_unrouted, Some(64));
        assert_eq!(summary.autoroute_passes.len(), 5);
        assert_eq!(summary.autoroute_passes[0], RouterScore { score: 478.78, unrouted: 24, violations: 52 });
        assert_eq!(summary.autoroute_passes[4].unrouted, 14);
        assert_eq!(summary.final_score, Some(RouterScore { score: 660.59, unrouted: 12, violations: 52 }));
        assert_eq!(summary.complete(), Some(false));
    }

    #[test]
    fn mcp_json_lines_between_log_lines_are_ignored() {
        let mixed = format!("{{\"jsonrpc\":\"2.0\",\"result\":{{\"unrouted\":3}}}}\n{RUN}\n{{\"id\":9}}");
        assert_eq!(parse_routing_log(&mixed), parse_routing_log(RUN));
    }

    #[test]
    fn a_clean_finish_is_complete_and_a_silent_log_is_unknown() {
        let clean = "x INFO Auto-routing stage completed: started with 3 unrouted nets, completed in 1.0 seconds, final score: 990.00 (0 unrouted and 0 violations), using 1 total CPU seconds";
        let summary = parse_routing_log(clean).unwrap();
        assert_eq!(summary.initial_unrouted, Some(3));
        assert_eq!(summary.complete(), Some(true));
        assert_eq!(parse_routing_log("Freerouting v2.3.0 started\nno scores here"), None);
    }

    /// Review 3 #10: a log cut off after the passes (no stage-completed or
    /// optimizer line) gives the last pass's score, marked as an estimate.
    #[test]
    fn a_score_from_the_last_pass_is_marked_as_an_estimate() {
        let full = parse_routing_log(RUN).unwrap();
        assert!(!full.final_score_estimated);
        let cut: String = RUN.lines().filter(|l| !l.contains("stage completed")).map(|l| format!("{l}\n")).collect();
        let summary = parse_routing_log(&cut).unwrap();
        assert_eq!(summary.final_score, summary.autoroute_passes.last().copied());
        assert!(summary.final_score_estimated);
    }

    #[test]
    fn scores_parse_only_in_the_logged_shape() {
        assert_eq!(parse_score("660.59 (12 unrouted and 52 violations), using"), Some(RouterScore { score: 660.59, unrouted: 12, violations: 52 }));
        assert_eq!(parse_score("660.59"), None);
        assert_eq!(parse_score("abc (1 unrouted and 2 violations)"), None);
    }
}

/// One session wire narrower than its net's class in the routing job.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct NeckedWire {
    pub net: String,
    pub layer: String,
    pub width_mm: f64,
    pub class_width_mm: f64,
    /// The wire's first point, board mm (KiCad's y axis).
    pub at: (f64, f64),
}

fn dsn_atom(node: &konnect_sexp::SexpNode) -> Option<&str> {
    node.as_str()
}

/// Wires Freerouting laid narrower than the class width the DSN gave their
/// net (Pass 31, board run #1): with the neck-downs off there should be none;
/// any that remain are reported before the import, which would reject the net
/// by DRC. DSN values are in its `(unit um)`; SES values in 1/resolution µm.
pub(crate) fn necked_wires(dsn: &str, ses: &str) -> Result<Vec<NeckedWire>> {
    use konnect_sexp::SexpNode;
    let dsn_tree = crate::specctra::parse_dsn_sexp(dsn)?;
    let ses_tree = crate::specctra::parse_dsn_sexp(ses)?;
    fn find<'a>(node: &'a SexpNode, head: &str, out: &mut Vec<&'a SexpNode>) {
        if node.head() == Some(head) {
            out.push(node);
        }
        for child in node.children().unwrap_or(&[]) {
            find(child, head, out);
        }
    }
    let mut units = Vec::new();
    find(&dsn_tree, "unit", &mut units);
    if units.iter().any(|u| u.children().and_then(|c| c.get(1)).and_then(dsn_atom) != Some("um")) {
        bail!("the DSN is not in um");
    }
    // Net → class width (µm).
    let mut class_width: BTreeMap<String, f64> = BTreeMap::new();
    let mut classes = Vec::new();
    find(&dsn_tree, "class", &mut classes);
    for class in classes {
        let children = class.children().unwrap_or(&[]);
        let mut rules = Vec::new();
        for child in children {
            find(child, "width", &mut rules);
        }
        let Some(width) = rules.first().and_then(|w| w.children()?.get(1)?.as_str()?.parse::<f64>().ok()) else { continue };
        for net in children.iter().skip(2).filter_map(|c| match c {
            SexpNode::Atom(a) | SexpNode::Str(a) => Some(a.clone()),
            SexpNode::List(_) => None,
        }) {
            class_width.insert(net, width);
        }
    }
    let mut resolutions = Vec::new();
    find(&ses_tree, "resolution", &mut resolutions);
    let resolution = resolutions
        .iter()
        .filter(|r| r.children().and_then(|c| c.get(1)).and_then(dsn_atom) == Some("um"))
        .find_map(|r| r.children()?.get(2)?.as_str()?.parse::<f64>().ok())
        .context("the session has no um resolution")?;
    let mut nets = Vec::new();
    find(&ses_tree, "net", &mut nets);
    let mut out = Vec::new();
    for net in nets {
        let children = net.children().unwrap_or(&[]);
        let Some(name) = children.get(1).and_then(dsn_atom) else { continue };
        let Some(&class_um) = class_width.get(name) else { continue };
        let mut paths = Vec::new();
        for child in children {
            if child.head() == Some("wire") {
                for part in child.children().unwrap_or(&[]) {
                    if matches!(part.head(), Some("path" | "qarc")) {
                        paths.push(part);
                    }
                }
            }
        }
        for path in paths {
            let values = path.children().unwrap_or(&[]);
            let (Some(layer), Some(width)) = (values.get(1).and_then(dsn_atom), values.get(2).and_then(|v| v.as_str()?.parse::<f64>().ok())) else { continue };
            let width_um = width / resolution;
            if width_um + 0.5 < class_um {
                let coord = |i: usize| values.get(i).and_then(|v| v.as_str()?.parse::<f64>().ok()).unwrap_or(0.0) / resolution / 1000.0;
                out.push(NeckedWire {
                    net: name.to_string(),
                    layer: layer.to_string(),
                    width_mm: (width_um / 1000.0 * 1e4).round() / 1e4,
                    class_width_mm: (class_um / 1000.0 * 1e4).round() / 1e4,
                    at: ((coord(3) * 1e4).round() / 1e4, (-coord(4) * 1e4).round() / 1e4),
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod pass31_settings_tests {
    use super::*;

    fn settings() -> RouteSettings {
        RouteSettings {
            max_passes: Some(40),
            optimizer_enabled: Some(true),
            freerouting_fanout: false,
            optimizer_improvement_threshold: Some(0.001),
            optimizer_max_passes: None,
            pull_tight_accuracy: None,
            job_timeout_seconds: Some(120),
            poll_interval: Duration::from_secs(2),
            overall_timeout: Duration::from_secs(180),
        }
    }

    /// Board run #1: the body uses Freerouting's Gson names (`maxPasses`
    /// was ignored by f443ecc's Freerouting) and turns both neck-downs off.
    #[test]
    fn the_job_body_uses_gson_names_and_turns_the_neckdowns_off() {
        let body = Value::Object(job_settings_body(&settings()));
        assert_eq!(body, json!({
            "automatic_neckdown": false,
            "fanout": {"enabled": false},
            "max_passes": 40,
            "optimizer": {"enabled": true, "improvement_threshold": 0.001},
            "job_timeout": "00:02:00",
        }));
        assert!(body.get("maxPasses").is_none() && body.get("jobTimeoutString").is_none());
        let tight = Value::Object(job_settings_body(&RouteSettings { pull_tight_accuracy: Some(100), ..settings() }));
        assert_eq!(tight["trace_pull_tight_accuracy"], 100, "review M3: Freerouting's own key");
        let opted = Value::Object(job_settings_body(&RouteSettings { freerouting_fanout: true, ..settings() }));
        assert_eq!(opted["fanout"]["enabled"], true);
        assert_eq!(opted["automatic_neckdown"], false, "the pin neck-down stays off");
    }

    #[test]
    fn the_echo_is_compared_key_by_key() {
        let sent = job_settings_body(&settings());
        // Freerouting 2.3.0's merged echo, as in the eth log, with the keys honoured.
        let echoed = json!({"automatic_neckdown": false, "fanout": {"enabled": false, "max_passes": 20}, "max_passes": 40, "job_timeout": "00:02:00", "optimizer": {"enabled": true, "improvement_threshold": 0.0010000000474974513, "max_passes": 100}});
        let (applied, mismatch) = applied_settings(&sent, &echoed);
        assert!(mismatch.is_empty(), "{mismatch:?}");
        assert_eq!(applied["fanout.enabled"], false);
        // The f443ecc echo: defaults kept.
        let old = json!({"automatic_neckdown": true, "fanout": {"enabled": true}, "max_passes": 9999, "job_timeout": "12:00:00", "optimizer": {"enabled": true, "improvement_threshold": 0.01}});
        let (_, mut mismatch) = applied_settings(&sent, &old);
        mismatch.sort();
        assert_eq!(mismatch, vec!["automatic_neckdown", "fanout.enabled", "job_timeout", "max_passes", "optimizer.improvement_threshold"]);
    }

    #[test]
    fn necked_wires_are_found_against_the_dsn_class() {
        let dsn = "(pcb x (parser (string_quote \")) (resolution um 10) (unit um) (network (class kicad_default A B (rule (width 200))) (class intent_VBUS VBUS (circuit (use_via V)) (rule (width 150) (clearance 200)))))";
        let ses = "(session x (routes (resolution um 10) (network_out (net VBUS (wire (path F.Cu 1124 1105000 -1406000 1106000 -1406000)) (wire (path F.Cu 1500 0 0 10 0))) (net A (wire (path B.Cu 2000 0 0 1 1))))))";
        let necked = necked_wires(dsn, ses).unwrap();
        assert_eq!(necked, vec![NeckedWire { net: "VBUS".into(), layer: "F.Cu".into(), width_mm: 0.1124, class_width_mm: 0.15, at: (110.5, 140.6) }]);
    }

    /// The module's real job (board run): VBUS/+5V necked to 0.1124 mm.
    #[test]
    fn the_module_board_runs_session_shows_its_necks() {
        // The 2026-11-25 job (boards repo 0df8f84, boards/stm32_nrf_module/
        // route/all), kept as a fixture: the board's own route/ files are
        // rewritten by every rebuild (Pass 33: the 2026-11-27 rebuild has no
        // necks, so the old path-based test failed).
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let dsn = std::fs::read_to_string(dir.join("module_20261125_job.dsn")).unwrap();
        let ses = std::fs::read_to_string(dir.join("module_20261125_job.ses")).unwrap();
        let necked = necked_wires(&dsn, &ses).unwrap();
        // The f443ecc run: six wires at 0.15 mm in 0.2 mm classes (3/4).
        assert!(necked.iter().any(|w| w.net == "/NRF_SWDCLK" && (w.width_mm / w.class_width_mm - 0.75).abs() < 1e-3), "{necked:?}");
        assert!(necked.iter().all(|w| w.width_mm < w.class_width_mm - 1e-9), "every wire found is under its class width: {necked:?}");
        // The same job with every wire at its class width (what a run with
        // neck-downs off gives): nothing is necked.
        let unnecked = ses.replace("(path F.Cu 1500\n", "(path F.Cu 2000\n").replace("(path B.Cu 1500\n", "(path B.Cu 2000\n");
        // Pass 34 final check: the other direction too (same fixture as Pass 33's).
        let left: Vec<NeckedWire> = necked_wires(&dsn, &unnecked).unwrap().into_iter().filter(|w| (w.class_width_mm - 0.2).abs() < 1e-9).collect();
        assert!(left.is_empty(), "{left:?}");
    }
}

#[cfg(test)]
#[path = "review_d_fr.rs"]
mod review_d_fr;
