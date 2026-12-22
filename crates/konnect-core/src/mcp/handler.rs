//! McpHandler — receives raw JSON messages from any transport and dispatches
//! to the correct MCP method handler or tool executor.

use super::error::{extract_error_kind, ToolErrorKind};
use super::protocol::*;
use super::server::McpServerState;
use crate::observability::{
    default_calls_log_path, new_call_id, unix_ms, CallObserver, CallRecord, CallStatus,
};
use crate::outcome::OutcomeStatus;
use crate::router::{meta_tools, ToolRouter};
use axum::response::sse::Event;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, info, warn};

/// Clone-able handle to the MCP request handler.
/// Multiple transports (STDIO + HTTP) share the same handler.
#[derive(Clone)]
pub struct McpHandler {
    ctx: Arc<crate::tools::ToolContext>,
    reload: meta_tools::ReloadControl,
    sse_senders: Arc<RwLock<Vec<mpsc::Sender<Event>>>>,
    /// Raw-JSON-line notification sinks for non-SSE transports (stdio). A
    /// server-initiated notification (e.g. tools/list_changed) must reach the
    /// active transport; SSE senders only cover HTTP, so stdio registers here
    /// to receive the same notifications. Without this, notifications are
    /// silently dropped on stdio — the cause of issue #19.
    notif_sinks: Arc<RwLock<Vec<mpsc::Sender<String>>>>,
    observer: CallObserver,
    /// Meta-tools bypass the domain router, so their advertised schemas are
    /// compiled here once and enforced at the same dispatch boundary.
    meta_input_validators: Arc<HashMap<String, Arc<jsonschema::Validator>>>,
}

/// MCP clients known to cache the first `tools/list` and ignore
/// `notifications/tools/list_changed`. For these, any toolset loaded after the
/// handshake is permanently uncallable (#134, #169, #459), so the whole
/// catalogue is loaded before the first listing instead.
///
/// Names are matched case-insensitively as prefixes of `clientInfo.name`.
/// `claude-ai` is what Claude Desktop sends, read from its own MCP log
/// (`%APPDATA%/Claude/logs`) rather than assumed. Add a client here only with
/// the same kind of evidence.
const CLIENTS_THAT_CACHE_TOOL_LIST: &[&str] = &["claude-ai"];

pub(crate) fn client_caches_tool_list(client_name: &str) -> bool {
    let name = client_name.trim().to_ascii_lowercase();
    CLIENTS_THAT_CACHE_TOOL_LIST
        .iter()
        .any(|known| name.starts_with(known))
}

impl McpHandler {
    pub async fn new(config: crate::tools::ServerConfig) -> anyhow::Result<Self> {
        Self::new_with_config_resolution(
            config,
            crate::config_resolution::ConfigResolution::unavailable(),
        )
        .await
    }

    /// As `new`, but recording which configuration file configured this process
    /// so `get_installation_info` can report it (#419). The real server entry
    /// point uses this; `new` keeps its signature for the many callers that do
    /// not resolve a config file and would otherwise have to invent one.
    pub async fn new_with_config_resolution(
        config: crate::tools::ServerConfig,
        config_resolution: crate::config_resolution::ConfigResolution,
    ) -> anyhow::Result<Self> {
        let router = Arc::new(ToolRouter::new());

        // Load only the starter kit at startup so baseline `tools/list` stays small
        // (~2K tokens, not ~23K). The LLM expands on demand via `load_toolset`.
        //
        // `eager_toolsets` opts out of that for clients that cache the initial
        // tool list and ignore `notifications/tools/list_changed` — for those,
        // a tool missing from the first listing is permanently uncallable
        // (#134, #169). Costs ~25K tokens per listing, hence off by default.
        if config.eager_toolsets {
            router.load_all().await;
        } else {
            router.load_starter_kit().await;
        }

        let observer = CallObserver::new(Some(default_calls_log_path()));
        let meta_input_validators = meta_tools::meta_tool_descriptions_for(cfg!(unix))
            .into_iter()
            .map(|tool| {
                let validator =
                    crate::tools::compile_input_validator(&tool.name, &tool.input_schema);
                (tool.name, validator)
            })
            .collect();
        let ctx = Arc::new(
            crate::tools::ToolContext::new_with_observer(config, router, observer.clone())
                .with_config_resolution(config_resolution),
        );

        Ok(McpHandler {
            ctx,
            reload: meta_tools::ReloadControl::default(),
            sse_senders: Arc::new(RwLock::new(Vec::new())),
            notif_sinks: Arc::new(RwLock::new(Vec::new())),
            observer,
            meta_input_validators: Arc::new(meta_input_validators),
        })
    }

    /// Accessor for the `CallObserver` — used by meta-tools `get_recent_calls`
    /// and `server_stats` that live on `ToolContext`.
    pub fn observer(&self) -> &CallObserver {
        &self.observer
    }

    /// Enable the Unix-only in-place reload tool for the standalone executable
    /// when its sole transport is stdio. Embedded, HTTP, and mixed transports
    /// intentionally never call this, so they neither advertise nor dispatch
    /// the operation.
    pub fn enable_stdio_reload(&self) {
        #[cfg(unix)]
        self.reload.enable();
    }

    /// Let `initialize` and `get_installation_info` report installed guidance
    /// drift. Only the standalone binary, which embeds the bundle, calls this;
    /// a second call is ignored.
    pub fn set_guidance_probe(&self, probe: Arc<dyn crate::guidance::GuidanceProbe>) {
        let _ = self.ctx.guidance.set(probe);
    }

    pub fn take_reload_request(&self) -> Option<meta_tools::ReloadPlan> {
        self.reload.take()
    }

    pub async fn register_sse_sender(&self, tx: mpsc::Sender<Event>) {
        self.sse_senders.write().await.push(tx);
    }

    /// Register a raw-JSON-line notification sink (used by the stdio transport).
    /// Each server-initiated notification is delivered here as a serialized
    /// JSON-RPC string, which the transport writes to its output stream.
    pub async fn register_notification_sink(&self, tx: mpsc::Sender<String>) {
        self.notif_sinks.write().await.push(tx);
    }

    /// Process one JSON-RPC message and return an optional response.
    /// Returns `None` for notifications (no response required).
    pub async fn handle_message(&self, msg: Value) -> Option<JsonRpcResponse> {
        // Distinguish request (has "method") from response (has "result"/"error")
        msg.get("method")?;

        let req: JsonRpcRequest = match serde_json::from_value(msg) {
            Ok(r) => r,
            Err(e) => {
                return Some(JsonRpcResponse::error(
                    Value::Null,
                    JsonRpcError {
                        code: INVALID_REQUEST,
                        message: format!("Invalid request: {}", e),
                        data: None,
                    },
                ));
            }
        };

        let id = req.id.clone().unwrap_or(Value::Null);
        debug!("Handling method: {}", req.method);

        let result = self.dispatch(&req).await;

        match result {
            Ok(None) => None, // notification — no response
            Ok(Some(val)) => Some(JsonRpcResponse::success(id, val)),
            Err(e) => Some(JsonRpcResponse::error(
                id,
                JsonRpcError {
                    code: INTERNAL_ERROR,
                    message: e.to_string(),
                    data: None,
                },
            )),
        }
    }

    /// At `initialize`, look at who is on the other end. A client that caches
    /// its first tool list gets the full catalogue loaded now, before the
    /// `tools/list` that follows the handshake, because for it there is no
    /// later. Every other client keeps the starter kit and the on-demand
    /// loader.
    ///
    /// `eager_toolsets = true` still loads everything at startup for any
    /// client; this only adds the automatic case. Loading is idempotent, so a
    /// client that is both configured eager and detected here loads once.
    async fn adapt_to_client(&self, params: Option<&Value>) {
        let name = params
            .and_then(|p| p.get("clientInfo"))
            .and_then(|c| c.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("");
        tracing::info!(
            "MCP client: {}",
            if name.is_empty() { "(unnamed)" } else { name }
        );
        if client_caches_tool_list(name) {
            tracing::info!(
                "client caches its tool list; loading every toolset before the first tools/list"
            );
            self.ctx.router.load_all().await;
        }
    }

    async fn dispatch(&self, req: &JsonRpcRequest) -> anyhow::Result<Option<Value>> {
        match req.method.as_str() {
            // ── Lifecycle ──────────────────────────────────────────────────
            "initialize" => {
                self.adapt_to_client(req.params.as_ref()).await;
                let notice = self
                    .ctx
                    .guidance
                    .get()
                    .and_then(|probe| probe.take_notice());
                let result = McpServerState::build_initialize_result(notice);
                Ok(Some(serde_json::to_value(result)?))
            }
            "notifications/initialized" => Ok(None),
            "ping" => Ok(Some(json!({}))),

            // ── Tool listing ───────────────────────────────────────────────
            "tools/list" => {
                // Meta-tools (always visible) + all domain tools (pre-loaded at startup)
                let mut tools = meta_tools::meta_tool_descriptions_for(self.reload.is_enabled());
                for def in self.ctx.router.active_tools().await {
                    tools.push(def.to_mcp_description());
                }
                let result = ListToolsResult {
                    tools,
                    next_cursor: None,
                };
                Ok(Some(serde_json::to_value(result)?))
            }

            // ── Tool execution ─────────────────────────────────────────────
            "tools/call" => {
                let params: CallToolParams =
                    serde_json::from_value(req.params.clone().unwrap_or(Value::Null))?;

                let call_result = self.execute_tool(&params).await;
                Ok(Some(serde_json::to_value(call_result)?))
            }

            // ── Unimplemented MCP methods ──────────────────────────────────
            "resources/list" | "resources/read" => Ok(Some(json!({ "resources": [] }))),
            "prompts/list" => Ok(Some(json!({ "prompts": [] }))),

            method => {
                warn!("Unknown method: {}", method);
                Err(anyhow::anyhow!("Method not found: {}", method))
            }
        }
    }

    async fn execute_tool(&self, params: &CallToolParams) -> CallToolResult {
        let args = params.arguments.clone().unwrap_or(json!({}));
        let call_id = new_call_id();
        let started = Instant::now();
        let ts = unix_ms();

        // Pre-compute the owning toolset (if any) once for the call record.
        let toolset = self
            .ctx
            .router
            .find_toolset_for_tool(&params.name)
            .map(str::to_string);

        let args_bytes = serde_json::to_string(&args).map(|s| s.len()).unwrap_or(0);

        info!(
            call_id = %call_id,
            tool = %params.name,
            toolset = toolset.as_deref().unwrap_or("-"),
            "tool_call_start"
        );

        let (result, status, error_kind) = self.dispatch_tool(&params.name, &args).await;
        // One shape for a transient "KiCad not ready yet", whichever tool hit it.
        let result = crate::mcp::error::normalize_editor_not_ready(result);
        let error_kind = if result.is_error {
            crate::mcp::error::extract_error_kind(&result).or(error_kind)
        } else {
            error_kind
        };

        // A call that may have changed a board with a route log is logged,
        // so check_routability does not read the change as a stale log.
        if !result.is_error {
            let body = serde_json::to_value(&result)
                .ok()
                .and_then(|v| v["content"][0]["text"].as_str().and_then(|t| serde_json::from_str::<Value>(t).ok()))
                .unwrap_or(Value::Null);
            crate::tools::route_log::note_tool_call(&self.ctx, &params.name, &args, &body).await;
        }
        let dur_ms = started.elapsed().as_millis() as u64;
        let result_bytes = result_content_bytes(&result);

        info!(
            call_id = %call_id,
            tool = %params.name,
            status = %status.as_str(),
            dur_ms = dur_ms,
            "tool_call_end"
        );

        self.observer
            .record(CallRecord {
                call_id,
                ts,
                tool: params.name.clone(),
                toolset,
                dur_ms,
                status,
                error_kind,
                args_bytes,
                result_bytes,
            })
            .await;

        result
    }

    /// Core dispatch: meta-tool → loaded domain tool → actionable error.
    /// Returns the outcome triple so `execute_tool` can record it.
    async fn dispatch_tool(
        &self,
        name: &str,
        args: &Value,
    ) -> (CallToolResult, CallStatus, Option<String>) {
        // Meta-tools always win.
        if let Some(validator) = self.meta_input_validators.get(name) {
            if let Err(error) = validator.validate(args) {
                return schema_argument_error(&error);
            }
        }
        // Round-1 review Low 5: meta-tools ran outside the F-PANIC1 guard,
        // so a panic in one ended the stdio server. They get the same guard.
        let meta = match crate::mcp::panic_guard::CatchUnwind::new(Box::pin(meta_tools::handle_meta_tool_with_reload(name, args, &self.ctx, &self.reload))).await {
            Ok(meta) => meta,
            Err(payload) => return handler_panicked(name, payload.as_ref()),
        };
        if let Some(result) = meta {
            if name == "load_toolset" || name == "unload_toolset" {
                self.notify_tools_list_changed().await;
            }
            let status = call_status(&result);
            return (result, status, None);
        }

        // Loaded domain tool? If not and auto-load is enabled (opt-in, off by
        // default -- see `ServerConfig::auto_load_toolsets`), load its toolset
        // and retry in the same call instead of erroring.
        let mut tool_def = self.ctx.router.get_tool(name).await;
        if tool_def.is_none() && self.ctx.config.auto_load_toolsets {
            if let Some(toolset) = self.ctx.router.find_toolset_for_tool(name) {
                self.ctx.router.load(toolset).await;
                self.notify_tools_list_changed().await;
                tool_def = self.ctx.router.get_tool(name).await;
            }
        }

        if let Some(tool_def) = tool_def {
            // Nothing validated `required` before this: the schema is
            // advertised to the client and was never enforced server-side, so
            // a handler reading an absent argument with `unwrap_or` ran with a
            // substituted value and reported success. 25 sites across 18 tools
            // did exactly that (#218); each is now fixed in its own handler,
            // and this stops the next one being written.
            //
            // Presence only. A wrong *type* still reaches the handler, which
            // is where the `require_*` helpers name the field — this is a net
            // beneath them, not a replacement for them.
            if let Some(missing) = first_missing_required(&tool_def.input_schema, args) {
                let reason = "missing".to_string();
                return (
                    CallToolResult::error_kind(
                        ToolErrorKind::InvalidArgument {
                            field: missing.clone(),
                            reason: reason.clone(),
                        },
                        format!("Argument '{missing}' is invalid: {reason}"),
                    ),
                    CallStatus::Error,
                    Some("invalid_argument".to_string()),
                );
            }
            if let Err(error) = tool_def.input_validator.validate(args) {
                return schema_argument_error(&error);
            }
            // Review F-PANIC1: a panic in the handler stops here, as an
            // error naming the tool, instead of ending the server.
            let outcome = match crate::mcp::panic_guard::CatchUnwind::new((tool_def.handler)(args, self.ctx.clone())).await {
                Ok(outcome) => outcome,
                Err(payload) => return handler_panicked(name, payload.as_ref()),
            };
            return match outcome {
                Ok(result) => {
                    let status = call_status(&result);
                    // Structured errors carry their own kind in the body; plain-text
                    // errors fall back to "handler_error" via extract_error_kind.
                    let error_kind = extract_error_kind(&result);
                    (result, status, error_kind)
                }
                // A missing argument is the caller's mistake, not the tool
                // failing, and the two call for different reactions: retry with
                // the argument, versus conclude the operation is broken. The
                // `require_*` helpers already draw that line; `get_path` could
                // not, because returning a structured result would change 171
                // call sites — so it carries the distinction in the error chain
                // instead, and this is where it is read back out (#194).
                Err(e) if crate::tools::MissingArgument::field_in(&e).is_some() => {
                    let field = crate::tools::MissingArgument::field_in(&e)
                        .expect("guard matched")
                        .to_string();
                    let reason = "missing or not a string".to_string();
                    (
                        CallToolResult::error_kind(
                            ToolErrorKind::InvalidArgument {
                                field: field.clone(),
                                reason: reason.clone(),
                            },
                            format!("Argument '{field}' is invalid: {reason}"),
                        ),
                        CallStatus::Error,
                        Some("invalid_argument".to_string()),
                    )
                }
                Err(e) if kicad_editor_locked_path(&e).is_some() => {
                    let locked = kicad_editor_locked_path(&e).expect("guard matched");
                    let path = locked.display().to_string();
                    if locked
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("kicad_pcb"))
                    {
                        let reason = kicad_board_lock_reason(&e).to_string();
                        (
                            CallToolResult::error_kind(
                                ToolErrorKind::UnsafeFileFallback {
                                    path: path.clone(),
                                    reason: reason.clone(),
                                },
                                format!(
                                    "Board '{path}' cannot be replaced safely ({reason}): a KiCad editor lock appeared before the committed write, so saved-file authority cannot be proven. Konnect did not modify it. Close or recover Pcbnew, reconcile any unsaved work, and save the authoritative state. Retry only after confirming that no KiCad process owns the board and the lock is gone."
                                ),
                            ),
                            CallStatus::Error,
                            Some("unsafe_file_fallback".to_string()),
                        )
                    } else {
                        (
                            CallToolResult::error_kind(
                                ToolErrorKind::Conflict {
                                    paths: vec![path.clone()],
                                },
                                format!(
                                    "Schematic '{path}' has a KiCad editor lock. Close Eeschema, or resolve a stale lock only after confirming no editor owns the file, then retry."
                                ),
                            ),
                            CallStatus::Error,
                            Some("conflict".to_string()),
                        )
                    }
                }
                Err(e) => {
                    warn!(tool = %name, error = %e, "tool handler returned anyhow::Error");
                    let kind = ToolErrorKind::HandlerError {
                        reason: e.to_string(),
                    };
                    (
                        CallToolResult::error_kind(kind, format!("Tool error: {}", e)),
                        CallStatus::Error,
                        Some("handler_error".to_string()),
                    )
                }
            };
        }

        // Not loaded — try to give an actionable hint.
        match self.ctx.router.find_toolset_for_tool(name) {
            Some(toolset) => {
                let kind = ToolErrorKind::ToolsetNotLoaded {
                    toolset: toolset.to_string(),
                    tool: name.to_string(),
                };
                let msg = format!(
                    "Tool '{}' is in toolset '{}' which is not currently loaded. \
                     Call load_toolset('{}') first, then retry.",
                    name, toolset, toolset
                );
                (
                    CallToolResult::error_kind(kind, msg),
                    CallStatus::NotFound,
                    Some("toolset_not_loaded".to_string()),
                )
            }
            None => {
                let kind = ToolErrorKind::UnknownTool {
                    tool: name.to_string(),
                };
                let msg = format!(
                    "Tool '{}' not found. Use list_toolboxes() to see available toolsets.",
                    name
                );
                (
                    CallToolResult::error_kind(kind, msg),
                    CallStatus::NotFound,
                    Some("unknown_tool".to_string()),
                )
            }
        }
    }

    async fn notify_tools_list_changed(&self) {
        let notification = JsonRpcNotification::new(TOOLS_LIST_CHANGED, None);
        let Ok(json) = serde_json::to_string(&notification) else {
            return;
        };

        // HTTP/SSE clients: wrap the JSON in an SSE event. (Unchanged path.)
        {
            let event = Event::default().data(json.clone());
            let mut senders = self.sse_senders.write().await;
            senders.retain(|tx| tx.try_send(event.clone()).is_ok());
        }

        // stdio (and any other raw-line transport): deliver the JSON directly.
        // try_send is non-blocking, so emitting a notification from inside
        // request handling can never block on a full channel and deadlock the
        // request that triggered it; a dropped sink is pruned like the SSE case.
        {
            let mut sinks = self.notif_sinks.write().await;
            sinks.retain(|tx| tx.try_send(json.clone()).is_ok());
        }
    }
}

fn kicad_editor_locked_path(error: &anyhow::Error) -> Option<&std::path::Path> {
    for cause in error.chain() {
        if let Some(konnect_sexp::SexpError::KiCadEditorLocked { path, .. }) =
            cause.downcast_ref::<konnect_sexp::SexpError>()
        {
            return Some(path);
        }
        if let Some(konnect_schematic_editor::Error::KiCadEditorLocked { path, .. }) =
            cause.downcast_ref::<konnect_schematic_editor::Error>()
        {
            return Some(path);
        }
    }
    None
}

fn kicad_board_lock_reason(error: &anyhow::Error) -> &'static str {
    for cause in error.chain() {
        if let Some(konnect_sexp::SexpError::KiCadEditorLocked {
            inspection_error, ..
        }) = cause.downcast_ref::<konnect_sexp::SexpError>()
        {
            return if inspection_error.is_some() {
                "kicad_lock_unreadable"
            } else {
                "kicad_lock_present"
            };
        }
    }
    "kicad_lock_present"
}

/// Sum of content bytes in a `CallToolResult` — used for observability size
/// accounting. Images are counted by their (already-base64-encoded) data len,
/// which matches what the client sees over the wire.
/// The first name in a schema's `"required"` list that `args` does not carry,
/// in the order the schema lists them.
///
/// A JSON `null` counts as absent: `{"query": null}` is a caller who has not
/// supplied a query, and every `as_str()`/`as_array()` read would treat it the
/// same way.
fn first_missing_required(schema: &Value, args: &Value) -> Option<String> {
    schema
        .get("required")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str())
        .find(|key| args.get(*key).map(Value::is_null).unwrap_or(true))
        .map(str::to_string)
}

fn result_content_bytes(result: &CallToolResult) -> usize {
    result
        .content
        .iter()
        .map(|c| match c {
            ToolContent::Text { text } => text.len(),
            ToolContent::Image { data, .. } => data.len(),
        })
        .sum()
}

/// A missing *path* argument must reach the caller as `invalid_argument`
/// naming the field, exactly as a missing string argument does.
///
/// These assertions live here rather than beside the tools because the
/// distinction is made here: `get_path` returns an `anyhow::Error` (171 call
/// sites depend on that shape), carrying `MissingArgument` for the dispatch to
/// read back out. A test that calls a handler directly cannot see this — it
/// only sees the `Err` — which is why `library.rs`'s argument tests could not
/// cover path arguments and had to supply them to reach the assertion they
/// wanted (#194).
#[cfg(test)]
mod path_argument_taxonomy_tests {
    use super::*;
    use crate::tools::ServerConfig;

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds")
    }

    fn error_json(result: &CallToolResult) -> Value {
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        };
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
    }

    #[tokio::test]
    async fn a_missing_path_argument_is_invalid_argument_naming_the_field() {
        let handler = handler().await;
        // One per family, and each argument name differs, so this cannot pass
        // by a single handler happening to be well behaved. 150 registered
        // tools read a path through `get_path` before anything else, so this
        // is the common shape of a mistyped call, not an edge case.
        for (tool, field) in [
            ("list_symbols_in_library", "library_path"),
            ("get_board_info", "board"),
            ("list_schematic_components", "schematic"),
            ("get_project_info", "path"),
        ] {
            let (result, status, kind) = handler.dispatch_tool(tool, &json!({})).await;
            assert!(result.is_error, "{tool}: a missing path must fail");
            assert!(matches!(status, CallStatus::Error), "{tool}");
            assert_eq!(
                kind.as_deref(),
                Some("invalid_argument"),
                "{tool}: observability must record the argument error, not \
                 handler_error — that is the field a caller filters on"
            );
            let parsed = error_json(&result);
            assert_eq!(parsed["error"]["kind"], "invalid_argument", "{tool}");
            assert_eq!(
                parsed["error"]["field"], field,
                "{tool} must name the path argument it wanted"
            );
        }
    }

    /// The other half of the contract: a path that is *present* but unusable is
    /// the handler trying and failing, and must not be relabelled as the
    /// caller's mistake. Collapsing these two would make "you forgot an
    /// argument" indistinguishable from "that file is not there".
    #[tokio::test]
    async fn a_present_but_unusable_path_is_not_an_argument_error() {
        let handler = handler().await;
        // A private directory: a fixed name in the shared temp dir collides
        // with concurrent test runs (other worktrees).
        let dir = tempfile::tempdir().expect("temp dir");
        let missing_file = dir.path().join("konnect-194-does-not-exist.kicad_pcb");
        let (result, _, kind) = handler
            .dispatch_tool(
                "get_board_info",
                &json!({ "board": missing_file.display().to_string() }),
            )
            .await;
        assert!(result.is_error, "a missing file must still fail");
        assert_ne!(
            kind.as_deref(),
            Some("invalid_argument"),
            "the argument was supplied and well formed; the file is what is wrong"
        );
    }
}

/// Every tool that declares an argument required must refuse the call when it
/// is absent — not substitute a value, do the work, and report success.
///
/// Driven through the dispatch so one table can cover tools from eight
/// different modules. The read-only half of #218: none of these damaged a
/// file, but each returned a confident answer to a question nobody asked.
/// `search_symbols` with no query returned the first 50 symbols across every
/// installed library; `suggest_jlcpcb_alternatives` with neither `value` nor
/// `footprint` returned the five cheapest in-stock parts in the whole JLCPCB
/// database as "alternatives" for a component that was never named.
#[cfg(test)]
mod required_argument_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds")
    }

    #[tokio::test]
    async fn a_missing_required_argument_is_refused_by_name() {
        let handler = handler().await;
        // (tool, args supplying everything except the one under test, field).
        // A path argument is supplied where the handler reads one first, so
        // the assertion is about the field named rather than whichever
        // argument happens to be checked earliest.
        let dir = tempfile::tempdir().expect("temp dir");
        let sch = dir.path().join("konnect-218.kicad_sch");
        let s = sch.display().to_string();
        let cases: Vec<(&str, Value, &str)> = vec![
            ("search_symbols", json!({}), "query"),
            ("search_footprints", json!({}), "query"),
            ("search_jlcpcb_parts", json!({}), "query"),
            ("search_templates", json!({}), "query"),
            (
                "suggest_jlcpcb_alternatives",
                json!({ "footprint": "0402" }),
                "value",
            ),
            (
                "suggest_jlcpcb_alternatives",
                json!({ "value": "10k" }),
                "footprint",
            ),
            (
                "batch_delete_schematic_wire",
                json!({ "schematic": s }),
                "uuids",
            ),
            ("batch_add_wire", json!({ "schematic": s }), "wires"),
            ("batch_add_junction", json!({ "schematic": s }), "positions"),
            (
                "batch_delete_no_connect",
                json!({ "schematic": s }),
                "positions",
            ),
            ("batch_rotate_labels", json!({ "schematic": s }), "labels"),
            (
                "bulk_move_schematic_components",
                json!({ "schematic": s, "dx": 1.0, "dy": 1.0 }),
                "references",
            ),
            (
                "batch_get_schematic_pin_locations",
                json!({ "schematic": s }),
                "references",
            ),
        ];

        for (tool, args, field) in cases {
            let (result, _, kind) = handler.dispatch_tool(tool, &args).await;
            assert!(result.is_error, "{tool}: a missing {field} must be refused");
            assert_eq!(
                kind.as_deref(),
                Some("invalid_argument"),
                "{tool}: must record an argument error, not handler_error"
            );
            let text = match result.content.first() {
                Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
                other => panic!("{tool}: expected text, got {other:?}"),
            };
            let parsed: Value =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool}: {e}: {text}"));
            assert_eq!(parsed["error"]["kind"], "invalid_argument", "{tool}");
            assert_eq!(
                parsed["error"]["field"], field,
                "{tool} must name the argument it wanted: {text}"
            );
        }
    }

    /// The advertised `side` enum is enforced at dispatch, so widening it to
    /// four edges is what makes `top` and `bottom` reachable at all. Every
    /// other test of this feature calls the handlers directly and never passes
    /// through this validator, so a schema narrowed back to two edges would
    /// leave the whole feature unreachable with the entire suite still green.
    /// The `middle` case is this test's own positive control: if it stops
    /// being refused, the validator is not running and the rest proves nothing.
    #[tokio::test]
    async fn the_dispatch_accepts_all_four_sheet_pin_edges_and_refuses_a_fifth() {
        let handler = handler().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let schematic_path = dir.path().join("konnect-sides.kicad_sch");
        let schematic_path_string = schematic_path.display().to_string();

        // Each tool gets only its own arguments: the records are closed, so a
        // stray key is refused before `side` is ever looked at.
        let args_for = |tool: &str, side: &str| match tool {
            "add_sheet_pin" => {
                json!({ "schematic": schematic_path_string, "sheet_name": "A", "pin_name": "P",
                                       "pin_type": "input", "x": 50.0, "y": 60.0, "side": side })
            }
            "edit_sheet_pin" => {
                json!({ "schematic": schematic_path_string, "sheet_name": "A", "pin_name": "P",
                                        "side": side })
            }
            _ => json!({ "schematic": schematic_path_string, "sheet_name": "A", "side": side }),
        };

        for tool in ["add_sheet_pin", "edit_sheet_pin", "import_sheet_pins"] {
            for side in ["right", "left", "top", "bottom"] {
                let args = args_for(tool, side);
                let (result, _, _) = handler.dispatch_tool(tool, &args).await;
                if result.is_error {
                    let text = match result.content.first() {
                        Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
                        other => panic!("{tool}/{side}: expected text, got {other:?}"),
                    };
                    let parsed: Value = serde_json::from_str(&text)
                        .unwrap_or_else(|e| panic!("{tool}/{side}: {e}: {text}"));
                    assert_ne!(
                        parsed["error"]["field"], "side",
                        "{tool}: the schema refused the advertised edge {side}: {text}"
                    );
                }
            }

            let args = args_for(tool, "middle");
            let (result, _, _) = handler.dispatch_tool(tool, &args).await;
            assert!(
                result.is_error,
                "{tool}: control — an edge that does not exist must be refused"
            );
            let text = match result.content.first() {
                Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
                other => panic!("{tool}: expected text, got {other:?}"),
            };
            let parsed: Value =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool}: {e}: {text}"));
            assert_eq!(
                parsed["error"]["field"], "side",
                "{tool}: control — the refusal must name `side`, or this test is inert: {text}"
            );
        }
    }

    /// An explicitly empty list is a coherent request — "operate on nothing" —
    /// and must stay distinguishable from forgetting to say what to operate
    /// on. Refusing both would trade one conflated pair for another.
    #[tokio::test]
    async fn an_explicitly_empty_list_is_not_an_argument_error() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let sch = dir.path().join("empty.kicad_sch");
        std::fs::write(
            &sch,
            "(kicad_sch\n\t(version 20250114)\n\t(generator \"eeschema\")\n\t\
             (uuid \"r\")\n\t(paper \"A4\")\n\t(lib_symbols)\n)\n",
        )
        .unwrap();

        let (_, _, kind) = handler
            .dispatch_tool(
                "batch_delete_schematic_wire",
                &json!({ "schematic": sch.display().to_string(), "uuids": [] }),
            )
            .await;
        assert_ne!(
            kind.as_deref(),
            Some("invalid_argument"),
            "an empty uuids list is a request to delete nothing, not a mistake"
        );
    }

    #[tokio::test]
    async fn a_kicad_schematic_lock_is_a_typed_conflict() {
        let handler = handler().await;
        let directory = tempfile::tempdir().unwrap();
        let schematic = directory.path().join("locked.kicad_sch");
        let lock = directory.path().join("~locked.kicad_sch.lck");
        let source = "(kicad_sch\n\t(version 20250114)\n\t(generator \"eeschema\")\n\t\
                      (uuid \"r\")\n\t(paper \"A4\")\n\t(lib_symbols)\n)\n";
        std::fs::write(&schematic, source).unwrap();
        std::fs::write(
            &lock,
            r#"{"username":"konnect-test","hostname":"test-host"}"#,
        )
        .unwrap();

        let (result, status, kind) = handler
            .dispatch_tool(
                "add_wire",
                &json!({
                    "schematic": schematic.display().to_string(),
                    "x1": 10.0,
                    "y1": 10.0,
                    "x2": 20.0,
                    "y2": 10.0
                }),
            )
            .await;

        assert!(result.is_error);
        assert_eq!(status, CallStatus::Error);
        assert_eq!(kind.as_deref(), Some("conflict"));
        let text = match result.content.first() {
            Some(ToolContent::Text { text }) => text,
            other => panic!("expected text, got {other:?}"),
        };
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["error"]["kind"], "conflict");
        assert_eq!(
            body["error"]["paths"],
            json!([schematic.display().to_string()])
        );
        assert_eq!(std::fs::read_to_string(schematic).unwrap(), source);
        assert!(lock.exists());
    }

    #[tokio::test]
    async fn a_kicad_board_lock_is_a_typed_unsafe_file_fallback() {
        let handler = handler().await;
        let directory = tempfile::tempdir().unwrap();
        let board = directory.path().join("locked.kicad_pcb");
        let lock = directory.path().join("~locked.kicad_pcb.lck");
        let source = "(kicad_pcb (version 20240108) (generator pcbnew))\n";
        std::fs::write(&board, source).unwrap();
        std::fs::write(&lock, "lock ownership cannot be inferred").unwrap();

        let (result, status, kind) = handler
            .dispatch_tool(
                "add_mounting_hole",
                &json!({
                    "board": board.display().to_string(),
                    "x": 10.0,
                    "y": 10.0,
                    "reference": "H1"
                }),
            )
            .await;

        assert!(result.is_error);
        assert_eq!(status, CallStatus::Error);
        assert_eq!(kind.as_deref(), Some("unsafe_file_fallback"));
        let text = match result.content.first() {
            Some(ToolContent::Text { text }) => text,
            other => panic!("expected text, got {other:?}"),
        };
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["error"]["kind"], "unsafe_file_fallback");
        assert_eq!(body["error"]["reason"], "kicad_lock_present");
        assert_eq!(std::fs::read_to_string(&board).unwrap(), source);
        assert!(lock.exists());
    }
}

/// Every registered tool refuses a call that omits its required arguments.
///
/// Exhaustive rather than a sample, and safe to be exhaustive *because of* the
/// check it tests: with every required argument absent the dispatch refuses
/// before the handler runs, so no tool touches a file, a board, or the
/// network. Removing the check would make this both fail and unsafe, which is
/// the right relationship between a guard and its test.
///
/// The per-handler `require_*` calls remain the primary defence — they name
/// the field for a wrong *type*, which presence-checking cannot see. This
/// asserts the floor beneath them: a tool added tomorrow that reads a required
/// argument with `unwrap_or` still cannot run with a substituted value (#218).
#[cfg(test)]
mod every_tool_enforces_its_required_arguments {
    use super::*;
    use crate::router::registry;
    use crate::tools::ServerConfig;

    #[tokio::test]
    async fn calling_any_tool_with_no_arguments_names_its_first_required_one() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");

        let mut checked = 0usize;
        let mut wrong = Vec::new();

        for toolset in registry::ALL_TOOLSETS {
            for def in registry::tools_for(toolset.name).unwrap_or_default() {
                let Some(first) = def.input_schema["required"]
                    .as_array()
                    .and_then(|r| r.first())
                    .and_then(|v| v.as_str())
                else {
                    continue; // no required arguments to omit
                };

                let (result, _, kind) = handler.dispatch_tool(def.name, &json!({})).await;
                checked += 1;

                if !result.is_error || kind.as_deref() != Some("invalid_argument") {
                    wrong.push(format!(
                        "{}: expected invalid_argument naming '{first}', got kind={:?} \
                         is_error={}",
                        def.name, kind, result.is_error
                    ));
                    continue;
                }
                let text = match result.content.first() {
                    Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
                    other => {
                        wrong.push(format!("{}: expected text, got {other:?}", def.name));
                        continue;
                    }
                };
                match serde_json::from_str::<Value>(&text) {
                    Ok(parsed) if parsed["error"]["field"] == json!(first) => {}
                    Ok(parsed) => wrong.push(format!(
                        "{}: named '{}', schema lists '{first}' first",
                        def.name, parsed["error"]["field"]
                    )),
                    Err(e) => wrong.push(format!("{}: {e}: {text}", def.name)),
                }
            }
        }

        assert!(
            checked > 150,
            "expected to cover most of the catalogue, only checked {checked}"
        );
        assert!(
            wrong.is_empty(),
            "{} of {checked} tools do not refuse a call with no arguments:\n  {}",
            wrong.len(),
            wrong.join("\n  ")
        );
    }
}

#[cfg(test)]
mod reliability_contract_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    #[tokio::test]
    async fn reliability_contract_outcome_survives_the_served_dispatch() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let dir = tempfile::tempdir().unwrap();
        let schematic = dir.path().join("review.kicad_sch");
        std::fs::write(
            &schematic,
            "(kicad_sch\n\t(version 20250114)\n\t(generator \"eeschema\")\n\t\
             (uuid \"00000000-0000-0000-0000-000000000001\")\n\t(paper \"A4\")\n\t\
             (lib_symbols)\n)\n",
        )
        .unwrap();

        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "run_design_review",
                    "arguments": {"schematic": schematic.display().to_string()}
                }
            }))
            .await
            .expect("request returns a response");
        let result = response.result.expect("successful JSON-RPC response");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns JSON text");
        let body: Value = serde_json::from_str(text).expect("tool body is JSON");
        assert!(
            ["complete", "partial", "failed", "uncertain"]
                .contains(&body["outcome"]["status"].as_str().unwrap_or("")),
            "served tools/call lost the shared outcome: {body}"
        );
        assert_eq!(body["outcome"]["target"], schematic.display().to_string());
    }
}

#[cfg(test)]
mod no_connect_carry_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    const CARRY: &str = include_str!("../../tests/fixtures/no_connect_carry_kicad10.kicad_sch");
    const R2_MARKER: &str = "1a251b9a-30be-43fa-bf5f-04706ed82788";

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds")
    }

    async fn call(handler: &McpHandler, name: &str, arguments: Value) -> Value {
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }))
            .await
            .expect("request returns a response");
        response.result.expect("successful JSON-RPC response")
    }

    fn text_body(result: &Value) -> Value {
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns JSON text");
        serde_json::from_str(text).expect("tool body is JSON")
    }

    /// `no_connects_moved` and `no_connects_moved_count` are public response
    /// fields (#626); prove they survive the served `tools/call` boundary with
    /// the marker actually written to the file.
    #[tokio::test]
    async fn a_move_reports_the_marker_it_carried_across_the_served_dispatch() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let schematic = dir.path().join("carry.kicad_sch");
        std::fs::write(&schematic, CARRY).unwrap();

        let result = call(
            &handler,
            "move_schematic_component",
            json!({
                "schematic": schematic.display().to_string(),
                "reference": "R2",
                "x": 154.94,
                "y": 163.83
            }),
        )
        .await;
        assert_ne!(result["isError"], json!(true), "{result}");
        let body = text_body(&result);
        assert_eq!(body["no_connects_moved_count"], 1, "{body}");
        assert_eq!(body["no_connects_moved"][0]["uuid"], R2_MARKER, "{body}");
        assert_eq!(body["junctions_added_count"], 0, "{body}");
        assert!(std::fs::read_to_string(&schematic)
            .unwrap()
            .contains("(at 154.94 160.02)"));
    }

    /// The refusal has to survive the same boundary, structured and with the
    /// file untouched — a caller that only sees `isError` still must not be
    /// told a placement change happened.
    #[tokio::test]
    async fn an_unfollowable_marker_refuses_across_the_served_dispatch() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let schematic = dir.path().join("carry.kicad_sch");
        std::fs::write(&schematic, CARRY).unwrap();

        let result = call(
            &handler,
            "move_schematic_component",
            json!({
                "schematic": schematic.display().to_string(),
                "reference": "R3",
                "x": 101.6,
                "y": 101.6
            }),
        )
        .await;
        assert_eq!(result["isError"], json!(true), "{result}");
        let body = text_body(&result);
        assert_eq!(body["error"]["kind"], "ambiguous_target", "{body}");
        assert_eq!(std::fs::read_to_string(&schematic).unwrap(), CARRY);
    }
}

#[cfg(test)]
mod active_layer_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    #[tokio::test]
    async fn set_active_layer_refusal_survives_served_dispatch_without_writing() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("safe.kicad_pcb");
        let original = b"(kicad_pcb\n\t(version 20260206)\n\t(generator \"pcbnew\")\n\t(setup\n\t\t(pad_to_mask_clearance 0)\n\t)\n)\n";
        std::fs::write(&board, original).unwrap();

        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 610,
                "method": "tools/call",
                "params": {
                    "name": "set_active_layer",
                    "arguments": {
                        "board": board.display().to_string(),
                        "layer": "B.Cu"
                    }
                }
            }))
            .await
            .expect("request returns a response");
        let result = response.result.expect("JSON-RPC tool result");
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns JSON text");
        let body: Value = serde_json::from_str(text).expect("tool body is JSON");

        assert_eq!(body["error"]["kind"], "unsupported_capability");
        assert_eq!(body["error"]["capability"], "set_active_layer");
        assert_eq!(std::fs::read(&board).unwrap(), original);
    }
}

#[cfg(test)]
mod current_board_template_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    #[tokio::test]
    async fn create_project_board_is_refused_by_add_net_without_writing() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let dir = tempfile::tempdir().unwrap();

        let create = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 631,
                "method": "tools/call",
                "params": {
                    "name": "create_project",
                    "arguments": {
                        "path": dir.path().display().to_string(),
                        "name": "current"
                    }
                }
            }))
            .await
            .expect("create_project returns a response");
        let create_result = create.result.expect("JSON-RPC tool result");
        assert_ne!(create_result["isError"], true, "{create_result}");

        let board = dir.path().join("current.kicad_pcb");
        let original = std::fs::read(&board).expect("created board");
        let original_text = std::str::from_utf8(&original).unwrap();
        assert!(original_text.contains("(version 20260206)"));
        assert!(!original_text.contains("\n\t(net "));

        let add_net = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 632,
                "method": "tools/call",
                "params": {
                    "name": "add_net",
                    "arguments": {
                        "board": board.display().to_string(),
                        "net_name": "PROBE_NET"
                    }
                }
            }))
            .await
            .expect("add_net returns a response");
        let add_net_result = add_net.result.expect("JSON-RPC tool result");
        assert_eq!(add_net_result["isError"], true, "{add_net_result}");
        let error_body: Value = serde_json::from_str(
            add_net_result["content"][0]["text"]
                .as_str()
                .expect("tool returns JSON text"),
        )
        .expect("tool body is JSON");
        assert_eq!(error_body["error"]["kind"], "unsupported_capability");
        assert!(
            error_body["message"]
                .as_str()
                .is_some_and(|text| text.contains("KiCad 10")),
            "{error_body}"
        );
        assert_eq!(
            std::fs::read(&board).unwrap(),
            original,
            "the refused operation must not change the generated board"
        );
    }
}

#[cfg(test)]
mod legacy_add_net_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;
    use std::path::Path;

    fn body(response: JsonRpcResponse) -> Value {
        let result = response.result.expect("JSON-RPC tool result");
        assert_ne!(result["isError"], true, "{result}");
        serde_json::from_str(
            result["content"][0]["text"]
                .as_str()
                .expect("tool returns JSON text"),
        )
        .expect("tool body is JSON")
    }

    async fn call_add_net(handler: &McpHandler, board: &Path, name: &str) -> Value {
        body(
            handler
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": 631,
                    "method": "tools/call",
                    "params": {
                        "name": "add_net",
                        "arguments": {
                            "board": board.display().to_string(),
                            "net_name": name
                        }
                    }
                }))
                .await
                .expect("add_net returns a response"),
        )
    }

    #[tokio::test]
    async fn served_add_net_is_idempotent_and_reaches_the_board_logic() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("legacy.kicad_pcb");
        let original = b"(kicad_pcb\n\t(version 20241229)\n\t(net 0 \"\")\n\t(net 7 \"GND\")\n)\n";
        std::fs::write(&board, original).unwrap();

        let existing = call_add_net(&handler, &board, "GND").await;
        assert_eq!(existing["net_id"], 7);
        assert_eq!(existing["created"], false);
        assert_eq!(std::fs::read(&board).unwrap(), original);

        let created = call_add_net(&handler, &board, "PROBE_NET").await;
        assert_eq!(created["net_id"], 8);
        assert_eq!(created["created"], true);
        let after_create = std::fs::read(&board).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&after_create)
                .matches("\"PROBE_NET\"")
                .count(),
            1
        );

        let repeated = call_add_net(&handler, &board, "PROBE_NET").await;
        assert_eq!(repeated["net_id"], 8);
        assert_eq!(repeated["created"], false);
        assert_eq!(std::fs::read(&board).unwrap(), after_create);
    }
}

#[cfg(test)]
mod annotate_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    /// `annotate_schematic`'s `outcome`, `assigned` and `unresolved` are
    /// public response fields (#454); prove they survive the served
    /// `tools/call` boundary on the KiCad-authored duplicate fixture.
    #[tokio::test]
    async fn annotate_outcome_and_unresolved_survive_the_served_dispatch() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let dir = tempfile::tempdir().unwrap();
        let schematic = dir.path().join("annotate.kicad_sch");
        std::fs::write(
            &schematic,
            include_str!("../../tests/fixtures/annotate_duplicates.kicad_sch"),
        )
        .unwrap();

        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "annotate_schematic",
                    "arguments": {"schematic": schematic.display().to_string()}
                }
            }))
            .await
            .expect("request returns a response");
        let result = response.result.expect("successful JSON-RPC response");
        assert_ne!(result["isError"], json!(true), "{result}");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns JSON text");
        let body: Value = serde_json::from_str(text).expect("tool body is JSON");
        assert_eq!(body["outcome"]["status"], "partial", "{body}");
        assert_eq!(body["assigned"].as_array().map(Vec::len), Some(2), "{body}");
        assert_eq!(body["unresolved"][0]["reference"], "R1", "{body}");
        assert_eq!(body["written"], true, "{body}");
        // The fixture names one project and no .kicad_pro sits beside it, so
        // that project is selected and reported.
        assert_eq!(body["project"], "adj", "{body}");
        assert_eq!(body["assigned"][0]["project"], "adj", "{body}");
        assert_eq!(body["unresolved"][0]["project"], "adj", "{body}");
    }
}

#[cfg(test)]
mod hierarchy_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    /// The canonical hierarchy footer is a file-format compatibility guard,
    /// so prove it is present after the deployed `tools/call` path rather than
    /// testing only the private handler (#643).
    #[tokio::test]
    async fn add_hierarchical_sheet_writes_kicad10_root_footer_through_dispatch() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let dir = tempfile::tempdir().unwrap();
        let schematic = dir.path().join("root.kicad_sch");
        std::fs::write(&schematic, crate::tools::blank_schematic_template()).unwrap();

        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 643,
                "method": "tools/call",
                "params": {
                    "name": "add_hierarchical_sheet",
                    "arguments": {
                        "schematic": schematic.display().to_string(),
                        "sheet_file": "power.kicad_sch",
                        "sheet_name": "Power"
                    }
                }
            }))
            .await
            .expect("request returns a response");
        let result = response.result.expect("successful JSON-RPC response");
        assert_ne!(result["isError"], json!(true), "{result}");

        let source = std::fs::read_to_string(&schematic).unwrap();
        let tree = konnect_sexp::parse_sexp(&source).unwrap();
        let root_path = tree
            .find("sheet_instances")
            .and_then(|instances| instances.find("path"))
            .expect("served add writes the root sheet instance");
        assert_eq!(root_path.get(1).and_then(|value| value.as_str()), Some("/"));
        assert_eq!(tree.find_str("embedded_fonts"), Some("no"));
        assert!(source.contains("(exclude_from_sim no)"));
        assert!(source.contains("(do_not_autoplace no)"));
    }
}

#[cfg(test)]
mod rotate_junction_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    /// `rotate_schematic_component`'s `junctions_added_count` and
    /// `junctions_pruned_count` are public response fields (#615); prove they
    /// survive the served `tools/call` boundary on the KiCad-authored fixture,
    /// with the dot actually written to the file.
    #[tokio::test]
    async fn rotate_reports_the_junction_it_added_across_the_served_dispatch() {
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let dir = tempfile::tempdir().unwrap();
        let schematic = dir.path().join("rotate.kicad_sch");
        std::fs::write(
            &schematic,
            include_str!("../../tests/fixtures/rotate_junctions_kicad10.kicad_sch"),
        )
        .unwrap();

        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "rotate_schematic_component",
                    "arguments": {
                        "schematic": schematic.display().to_string(),
                        "reference": "R2",
                        "rotation": 90
                    }
                }
            }))
            .await
            .expect("request returns a response");
        let result = response.result.expect("successful JSON-RPC response");
        assert_ne!(result["isError"], json!(true), "{result}");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns JSON text");
        let body: Value = serde_json::from_str(text).expect("tool body is JSON");
        assert_eq!(body["junctions_added_count"], 1, "{body}");
        assert_eq!(body["junctions_pruned_count"], 0, "{body}");
        // R2 pin 1 turns onto the NETB wire mid-span; without the dot KiCad
        // leaves it on unconnected-(R2-Pad1).
        assert!(std::fs::read_to_string(&schematic)
            .unwrap()
            .contains("(at 154.94 160.02)"));
    }
}

#[cfg(test)]
mod ipc_failure_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    /// `ipc_failure` is a public response field (#532), so it has to survive
    /// the served `tools/call` boundary, not only the handler functions the
    /// tool tests call directly. The endpoint is a socket nothing listens on.
    #[tokio::test]
    async fn ipc_failure_kind_and_message_survive_the_served_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: format!("ipc://{}", dir.path().join("no-kicad-here.sock").display()),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");

        for (tool, arguments) in [
            ("check_kicad_ui", json!({"timeout_seconds": 60})),
            ("open_project", json!({})),
        ] {
            let response = handler
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments}
                }))
                .await
                .expect("request returns a response");
            let result = response.result.expect("successful JSON-RPC response");
            assert_ne!(result["isError"], json!(true), "{tool}: {result}");
            let text = result["content"][0]["text"]
                .as_str()
                .expect("tool returns JSON text");
            let body: Value = serde_json::from_str(text).expect("tool body is JSON");
            assert_eq!(body["ipc_failure"]["kind"], "no_listener", "{tool}: {body}");
            assert!(
                body["ipc_failure"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("Nothing is listening there")),
                "{tool}: {body}"
            );
        }
    }
}

/// Turn a JSON Schema failure into Konnect's stable structured argument shape.
/// Prefer a concrete nested leaf over an applicator (`oneOf`/`anyOf`) wrapper,
/// and include an unexpected property's own name rather than only its parent.
fn schema_validation_error(error: &jsonschema::ValidationError<'_>) -> (String, String) {
    use jsonschema::error::ValidationErrorKind;

    fn specific<'a>(
        error: &'a jsonschema::ValidationError<'a>,
    ) -> &'a jsonschema::ValidationError<'a> {
        let alternatives = match error.kind() {
            ValidationErrorKind::OneOfNotValid { context }
            | ValidationErrorKind::AnyOf { context } => Some(context),
            _ => None,
        };
        let Some(alternatives) = alternatives else {
            return error;
        };

        alternatives
            .iter()
            .min_by_key(|errors| errors.len())
            .and_then(|errors| {
                errors
                    .iter()
                    .find(|candidate| {
                        matches!(
                            candidate.kind(),
                            ValidationErrorKind::AdditionalProperties { .. }
                                | ValidationErrorKind::Required { .. }
                                | ValidationErrorKind::Type { .. }
                        )
                    })
                    .or_else(|| errors.first())
            })
            .map(specific)
            .unwrap_or(error)
    }

    fn field_path(pointer: &str) -> String {
        let mut field = String::new();
        for raw in pointer.split('/').skip(1) {
            let segment = raw.replace("~1", "/").replace("~0", "~");
            if segment.chars().all(|ch| ch.is_ascii_digit()) {
                field.push('[');
                field.push_str(&segment);
                field.push(']');
            } else {
                if !field.is_empty() {
                    field.push('.');
                }
                field.push_str(&segment);
            }
        }
        field
    }

    let error = specific(error);
    let mut field = field_path(&error.instance_path().to_string());
    match error.kind() {
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            if let Some(property) = unexpected.first() {
                if !field.is_empty() {
                    field.push('.');
                }
                field.push_str(property);
            }
        }
        ValidationErrorKind::Required { property } => {
            if let Some(property) = property.as_str() {
                if !field.is_empty() {
                    field.push('.');
                }
                field.push_str(property);
            }
        }
        _ => {}
    }
    if field.is_empty() {
        field = "arguments".to_string();
    }
    (field, error.to_string())
}

fn schema_argument_error(
    error: &jsonschema::ValidationError<'_>,
) -> (CallToolResult, CallStatus, Option<String>) {
    let (field, reason) = schema_validation_error(error);
    (
        CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: field.clone(),
                reason: reason.clone(),
            },
            format!("Argument '{field}' is invalid: {reason}"),
        ),
        CallStatus::Error,
        Some("invalid_argument".to_string()),
    )
}

fn call_status(result: &CallToolResult) -> CallStatus {
    match crate::outcome::status(result) {
        Some(OutcomeStatus::Complete) => CallStatus::Ok,
        Some(OutcomeStatus::Partial) => CallStatus::Partial,
        Some(OutcomeStatus::Failed) => CallStatus::Error,
        Some(OutcomeStatus::Uncertain) => CallStatus::Uncertain,
        None if result.is_error => CallStatus::Error,
        None => CallStatus::Ok,
    }
}

/// Schema-declared input rules are a server contract, not client guidance.
/// These cases exercise the served dispatch so a malformed present value is
/// refused before a handler can substitute a default or touch a design file.
#[cfg(test)]
mod schema_validation_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds")
    }

    fn error_json(result: &CallToolResult) -> Value {
        let text = match result.content.first() {
            Some(ToolContent::Text { text }) => text,
            other => panic!("expected structured text error, got {other:?}"),
        };
        serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
    }

    #[test]
    fn observer_status_distinguishes_shared_partial_and_uncertain_outcomes() {
        let partial = crate::outcome::attach(
            CallToolResult::json(&json!({"placed_count": 1})),
            crate::outcome::summary(
                OutcomeStatus::Partial,
                "test.kicad_sch",
                "saved_file_readback",
                2,
                1,
                1,
                None,
            ),
        );
        assert_eq!(call_status(&partial), CallStatus::Partial);

        let uncertain = crate::outcome::attach(
            CallToolResult::error("{}"),
            crate::outcome::summary(
                OutcomeStatus::Uncertain,
                "test.kicad_sch",
                "saved_file_readback",
                1,
                0,
                1,
                None,
            ),
        );
        assert_eq!(call_status(&uncertain), CallStatus::Uncertain);
    }

    async fn assert_invalid_field(handler: &McpHandler, tool: &str, args: Value, field: &str) {
        let (result, status, kind) = handler.dispatch_tool(tool, &args).await;
        assert!(result.is_error, "{tool}: malformed input must be refused");
        assert_eq!(status, CallStatus::Error, "{tool}");
        assert_eq!(kind.as_deref(), Some("invalid_argument"), "{tool}");
        let body = error_json(&result);
        assert_eq!(body["error"]["field"], field, "{tool}: {body}");
    }

    #[tokio::test]
    async fn json_rpc_tools_call_returns_the_structured_schema_error() {
        let handler = handler().await;
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 17,
                "method": "tools/call",
                "params": {
                    "name": "add_schematic_component",
                    "arguments": {
                        "schematic": "does-not-exist.kicad_sch",
                        "lib_id": "Amplifier_Operational:LM2904",
                        "x": 10.0,
                        "y": 10.0,
                        "unit": 2.7
                    }
                }
            }))
            .await
            .expect("requests receive a JSON-RPC response");

        assert!(response.error.is_none(), "tool errors are MCP results");
        let result: CallToolResult =
            serde_json::from_value(response.result.expect("tools/call returns a result"))
                .expect("result uses the advertised MCP shape");
        assert!(result.is_error);
        let body = error_json(&result);
        assert_eq!(body["error"]["kind"], "invalid_argument");
        assert_eq!(body["error"]["field"], "unit");
    }

    #[tokio::test]
    async fn wrong_typed_and_fractional_integer_options_are_refused_by_field() {
        let handler = handler().await;
        let schematic = "does-not-exist.kicad_sch";

        for unit in [json!("two"), json!(2.7)] {
            for (tool, args, field) in [
                (
                    "add_schematic_component",
                    json!({
                        "schematic": schematic,
                        "lib_id": "Amplifier_Operational:LM2904",
                        "x": 10.0,
                        "y": 10.0,
                        "unit": unit
                    }),
                    "unit",
                ),
                (
                    "replace_component",
                    json!({
                        "schematic": schematic,
                        "reference": "U1",
                        "new_lib_id": "Amplifier_Operational:LM2904",
                        "unit": unit
                    }),
                    "unit",
                ),
                (
                    "batch_place_components",
                    json!({
                        "schematic": schematic,
                        "components": [{
                            "lib_id": "Amplifier_Operational:LM2904",
                            "x": 10.0,
                            "y": 10.0,
                            "unit": unit
                        }]
                    }),
                    "components[0].unit",
                ),
            ] {
                assert_invalid_field(&handler, tool, args, field).await;
            }
        }
    }

    #[tokio::test]
    async fn integral_json_number_satisfies_an_integer_schema() {
        let handler = handler().await;
        let (result, _, kind) = handler
            .dispatch_tool(
                "add_schematic_component",
                &json!({
                    "schematic": "does-not-exist.kicad_sch",
                    "lib_id": "Amplifier_Operational:LM2904",
                    "x": 10.0,
                    "y": 10.0,
                    "unit": 2.0
                }),
            )
            .await;

        if kind.as_deref() == Some("invalid_argument") {
            let body = error_json(&result);
            assert_ne!(body["error"]["field"], "unit", "integral 2.0 is unit 2");
        }
    }

    #[tokio::test]
    async fn declared_bounds_are_refused_before_a_handler_runs() {
        let handler = handler().await;
        assert_invalid_field(
            &handler,
            "add_zone",
            json!({
                "board": "does-not-exist.kicad_pcb",
                "net_name": "GND",
                "layer": "F.Cu",
                "points": [
                    {"x": 0.0, "y": 0.0},
                    {"x": 10.0, "y": 0.0},
                    {"x": 10.0, "y": 10.0}
                ],
                "priority": -5
            }),
            "priority",
        )
        .await;
    }

    #[tokio::test]
    async fn meta_tools_enforce_the_schema_they_advertise() {
        let handler = handler().await;
        assert_invalid_field(
            &handler,
            "get_recent_calls",
            json!({"limit": "many"}),
            "limit",
        )
        .await;
    }

    #[tokio::test]
    async fn a_nested_unknown_key_is_refused_without_changing_the_file() {
        let handler = handler().await;
        let directory = tempfile::tempdir().unwrap();
        let footprint = directory.path().join("socket.kicad_mod");
        let source = include_str!("../../tests/fixtures/socket_kicad10.kicad_mod");
        std::fs::write(&footprint, source).unwrap();

        assert_invalid_field(
            &handler,
            "set_footprint_graphics",
            json!({
                "footprint_path": footprint.display().to_string(),
                "selector": {"layer": "F.SilkS"},
                "mode": "append",
                "graphics": [{
                    "type": "line",
                    "start": {"x": 0.0, "y": 0.0},
                    "end": {"x": 1.0, "y": 0.0},
                    "stroke_width_mm": 0.2,
                    "colour": "red"
                }]
            }),
            "graphics[0].colour",
        )
        .await;

        assert_eq!(
            std::fs::read_to_string(&footprint).unwrap(),
            source,
            "dispatch refusal must happen before the footprint writer runs"
        );
    }

    #[tokio::test]
    async fn a_pad_zone_connect_outside_the_enum_is_refused_without_changing_the_file() {
        let handler = handler().await;
        let directory = tempfile::tempdir().unwrap();
        let footprint = directory.path().join("MountingHole.kicad_mod");
        let source = include_str!("../../tests/fixtures/pad_zone_connect_kicad10.kicad_mod");
        std::fs::write(&footprint, source).unwrap();

        assert_invalid_field(
            &handler,
            "edit_footprint_pad",
            json!({
                "footprint_path": footprint.display().to_string(),
                "pad_number": "1",
                "zone_connect": "thermal_pth"
            }),
            "zone_connect",
        )
        .await;
        assert_eq!(std::fs::read_to_string(&footprint).unwrap(), source);

        let (result, _, _) = handler
            .dispatch_tool(
                "edit_footprint_pad",
                &json!({
                    "footprint_path": footprint.display().to_string(),
                    "pad_number": "1",
                    "match_all": true,
                    "zone_connect": "thermal"
                }),
            )
            .await;
        assert!(!result.is_error, "{result:?}");
        let written = std::fs::read_to_string(&footprint).unwrap();
        assert_eq!(written.matches("(zone_connect 1)").count(), 3);
        assert!(!written.contains("(zone_connect 2)"));
    }

    #[tokio::test]
    async fn an_omitted_pad_zone_connect_is_left_alone_and_null_is_refused() {
        let handler = handler().await;
        let directory = tempfile::tempdir().unwrap();
        let footprint = directory.path().join("MountingHole.kicad_mod");
        let source = include_str!("../../tests/fixtures/pad_zone_connect_kicad10.kicad_mod");
        std::fs::write(&footprint, source).unwrap();

        assert_invalid_field(
            &handler,
            "edit_footprint_pad",
            json!({
                "footprint_path": footprint.display().to_string(),
                "pad_number": "1",
                "match_all": true,
                "zone_connect": null
            }),
            "zone_connect",
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(&footprint).unwrap(),
            source,
            "a null zone_connect must be refused before the footprint writer runs"
        );

        let (result, _, _) = handler
            .dispatch_tool(
                "edit_footprint_pad",
                &json!({
                    "footprint_path": footprint.display().to_string(),
                    "pad_number": "1",
                    "match_all": true,
                    "width": 6.6,
                    "height": 6.6
                }),
            )
            .await;
        assert!(!result.is_error, "{result:?}");
        let written = std::fs::read_to_string(&footprint).unwrap();
        assert_eq!(
            written.matches("(size 6.6 6.6)").count(),
            3,
            "the other edit applies"
        );
        assert_eq!(
            written.matches("(zone_connect 2)").count(),
            3,
            "omitting zone_connect keeps every pad's own override"
        );
    }

    #[tokio::test]
    async fn a_pad_typo_is_refused_without_creating_a_footprint() {
        let handler = handler().await;
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("open-schema.kicad_mod");
        let (result, _, kind) = handler
            .dispatch_tool(
                "create_footprint",
                &json!({
                    "output": output.display().to_string(),
                    "name": "OpenSchema",
                    "pads": [{
                        "number": "1",
                        "type": "smd",
                        "shape": "rect",
                        "x": 0.0,
                        "y": 0.0,
                        "width": 1.0,
                        "height": 1.0,
                        "rotaton": 90.0
                    }]
                }),
            )
            .await;

        assert_eq!(kind.as_deref(), Some("invalid_argument"));
        assert!(result.is_error);
        assert_eq!(error_json(&result)["error"]["field"], "pads[0].rotaton");
        assert!(!output.exists(), "refusal must precede creation");
        let (result, _, _) = handler
            .dispatch_tool(
                "create_footprint",
                &json!({
                    "output": output.display().to_string(), "name": "Corrected",
                    "pads": [{"number": "1", "type": "smd", "shape": "rect", "x": 0, "y": 0,
                        "width": 1, "height": 1, "rotation": 90}]
                }),
            )
            .await;
        assert!(!result.is_error, "{result:?}");
        assert!(std::fs::read_to_string(&output)
            .unwrap()
            .contains("(at 0 0 90)"));
    }

    #[tokio::test]
    async fn a_search_argument_typo_is_refused_over_json_rpc() {
        let handler = handler().await;
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 546, "method": "tools/call",
                "params": {"name": "search_symbols", "arguments": {"query": "R", "part_name": "R"}}
            }))
            .await
            .unwrap();
        let result: CallToolResult = serde_json::from_value(response.result.unwrap()).unwrap();
        assert!(result.is_error);
        let body = error_json(&result);
        assert_eq!(body["error"]["kind"], "invalid_argument");
        assert_eq!(body["error"]["field"], "part_name");
    }

    #[tokio::test]
    async fn meta_tool_typos_are_refused() {
        let handler = handler().await;
        assert_invalid_field(&handler, "get_recent_calls", json!({"limti": 5}), "limti").await;
    }

    #[tokio::test]
    async fn custom_fields_and_fixed_field_placements_have_distinct_contracts() {
        let handler = handler().await;
        let directory = tempfile::tempdir().unwrap();
        let schematic = directory.path().join("ecc83.kicad_sch");
        let source = include_str!("../../tests/fixtures/ecc83_multiunit.kicad_sch");
        std::fs::write(&schematic, source).unwrap();
        let args = json!({
            "schematic": schematic.display().to_string(), "reference": "U1",
            "fields": {"My private supplier": "Example Electronics"}
        });
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 547, "method": "tools/call",
                "params": {"name": "edit_schematic_component", "arguments": args}
            }))
            .await
            .unwrap();
        let result: CallToolResult = serde_json::from_value(response.result.unwrap()).unwrap();
        assert!(!result.is_error, "{result:?}");
        let after = std::fs::read_to_string(&schematic).unwrap();
        assert!(after.contains("(property \"My private supplier\" \"Example Electronics\""));
        assert_invalid_field(
            &handler,
            "edit_schematic_component",
            json!({
                "schematic": schematic.display().to_string(), "reference": "U1",
                "field_placements": {"My private supplier": {"rotaton": 90}}
            }),
            "field_placements.My private supplier.rotaton",
        )
        .await;
        assert_eq!(std::fs::read_to_string(&schematic).unwrap(), after);
    }

    #[tokio::test]
    async fn net_maps_and_arbitrary_configuration_values_remain_accepted() {
        let handler = handler().await;
        for (tool, args) in [
            (
                "apply_template",
                json!({"schematic": "missing.kicad_sch", "template_id": "ldo_3v3", "net_mappings": {"My net": "Other net"}}),
            ),
            (
                "copy_routing_pattern",
                json!({"board": "missing.kicad_pcb", "src_x1": 0, "src_y1": 0, "src_x2": 1, "src_y2": 1, "dest_x": 2, "dest_y": 2, "net_map": {"My net": "Other net"}}),
            ),
        ] {
            let (_, _, kind) = handler.dispatch_tool(tool, &args).await;
            assert_ne!(kind.as_deref(), Some("invalid_argument"), "{tool}");
        }
        // No write to real preferences: test the advertised validator directly.
        let tool = handler
            .ctx
            .router
            .get_tool("save_user_config")
            .await
            .unwrap();
        assert!(tool.input_validator.is_valid(&json!({"key_path": "private", "value": {"properties": {"type": "object", "free": [1, 2]}}})));
    }
}

#[cfg(test)]
mod first_missing_required_tests {
    use super::*;

    fn schema(required: Value) -> Value {
        json!({ "type": "object", "required": required })
    }

    #[test]
    fn names_them_in_schema_order_not_argument_order() {
        let s = schema(json!(["board", "net_name", "layer"]));
        assert_eq!(
            first_missing_required(&s, &json!({ "layer": "F.Cu" })).as_deref(),
            Some("board")
        );
        assert_eq!(
            first_missing_required(&s, &json!({ "board": "b.kicad_pcb" })).as_deref(),
            Some("net_name")
        );
    }

    /// An explicit `null` is a caller who has not supplied the argument —
    /// every `as_str()`/`as_array()` read would treat it that way, so the
    /// check must too, or the two paths disagree.
    #[test]
    fn an_explicit_null_counts_as_absent() {
        assert_eq!(
            first_missing_required(&schema(json!(["board"])), &json!({ "board": null })).as_deref(),
            Some("board")
        );
    }

    #[test]
    fn nothing_missing_when_all_are_present() {
        assert_eq!(
            first_missing_required(
                &schema(json!(["board", "net_name"])),
                &json!({ "board": "b", "net_name": "GND" })
            ),
            None
        );
    }

    /// A value of the wrong type is still *present*. This check is about
    /// presence; naming the field for a bad type is the handler's job.
    #[test]
    fn a_wrong_type_is_present_and_passes_through_to_the_handler() {
        assert_eq!(
            first_missing_required(&schema(json!(["query"])), &json!({ "query": 123 })),
            None
        );
    }

    #[test]
    fn a_schema_with_no_required_list_never_reports_one() {
        assert_eq!(
            first_missing_required(&json!({ "type": "object" }), &json!({})),
            None
        );
        assert_eq!(first_missing_required(&schema(json!([])), &json!({})), None);
    }
}

/// Claude Desktop caches the first `tools/list` and never re-fetches it, so
/// out of the box it could call 20 of 217 tools (#459). The handshake now
/// tells us who is asking, and a known caching client gets the whole
/// catalogue before its first listing.
#[cfg(test)]
mod client_adaptation_tests {
    use super::*;
    use crate::tools::ServerConfig;

    async fn lazy_handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: false,
        })
        .await
        .expect("handler builds")
    }

    fn request(method: &str, params: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: method.to_string(),
            params: Some(params),
        }
    }

    async fn listed_tool_count(handler: &McpHandler) -> usize {
        let out = handler
            .dispatch(&request("tools/list", json!({})))
            .await
            .expect("tools/list dispatches")
            .expect("tools/list returns a result");
        out["tools"].as_array().expect("tools array").len()
    }

    fn initialize_from(client: &str) -> Value {
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": client, "version": "0.1.0"}
        })
    }

    fn full_catalogue() -> usize {
        crate::router::registry::ALL_TOOLSETS
            .iter()
            .map(|t| t.tool_count)
            .sum::<usize>()
            + meta_tools::meta_tool_descriptions().len()
    }

    /// The exact string Claude Desktop sends, read from its own log.
    #[tokio::test]
    async fn claude_desktop_gets_the_full_catalogue_before_its_first_listing() {
        let handler = lazy_handler().await;
        let starter = listed_tool_count(&handler).await;
        handler
            .dispatch(&request("initialize", initialize_from("claude-ai")))
            .await
            .expect("initialize dispatches");
        let after = listed_tool_count(&handler).await;
        assert!(
            after > starter,
            "initialize must have loaded more than the starter kit: {starter} -> {after}"
        );
        assert_eq!(
            after,
            full_catalogue(),
            "a caching client must see the whole catalogue in its first listing"
        );
    }

    /// A client that honours list_changed keeps the cheap starter kit; the
    /// context economy is the point of the router and must survive this.
    #[tokio::test]
    async fn other_clients_keep_the_starter_kit() {
        let handler = lazy_handler().await;
        let starter = listed_tool_count(&handler).await;
        handler
            .dispatch(&request("initialize", initialize_from("some-other-client")))
            .await
            .expect("initialize dispatches");
        assert_eq!(listed_tool_count(&handler).await, starter);
    }

    /// No clientInfo at all is neither an error nor a reason to load.
    #[tokio::test]
    async fn a_missing_client_name_is_tolerated() {
        let handler = lazy_handler().await;
        let starter = listed_tool_count(&handler).await;
        handler
            .dispatch(&request("initialize", json!({})))
            .await
            .expect("initialize dispatches");
        assert_eq!(listed_tool_count(&handler).await, starter);
    }

    struct FixedProbe(Option<&'static str>);

    impl crate::guidance::GuidanceProbe for FixedProbe {
        fn detail(&self) -> Value {
            json!({"probe_status": "ok"})
        }

        fn take_notice(&self) -> Option<String> {
            self.0.map(str::to_string)
        }
    }

    async fn initialize_result(handler: &McpHandler) -> Value {
        handler
            .dispatch(&request("initialize", initialize_from("claude-code")))
            .await
            .expect("initialize dispatches")
            .expect("initialize returns a result")
    }

    /// Drift reaches the model through `instructions` (#728); with nothing
    /// to report, or no probe at all, the field is absent rather than empty.
    #[tokio::test]
    async fn initialize_carries_a_guidance_notice_only_when_there_is_one() {
        let bare = lazy_handler().await;
        assert!(initialize_result(&bare).await.get("instructions").is_none());

        let quiet = lazy_handler().await;
        quiet.set_guidance_probe(Arc::new(FixedProbe(None)));
        assert!(initialize_result(&quiet)
            .await
            .get("instructions")
            .is_none());

        let drifted = lazy_handler().await;
        drifted.set_guidance_probe(Arc::new(FixedProbe(Some("run konnect init"))));
        let result = initialize_result(&drifted).await;
        assert_eq!(result["instructions"], "run konnect init");
        assert_eq!(result["serverInfo"]["name"], "konnect");
    }

    /// Claude Code honours list_changed and must not be swept up by a loose
    /// "claude" match: the cost is ~23K tokens on every listing.
    #[test]
    fn matching_is_case_insensitive_prefix_and_does_not_catch_claude_code() {
        assert!(client_caches_tool_list("claude-ai"));
        assert!(client_caches_tool_list("Claude-AI"));
        assert!(client_caches_tool_list("claude-ai-desktop"));
        assert!(!client_caches_tool_list("claude-code"));
        assert!(!client_caches_tool_list("Claude Code"));
        assert!(!client_caches_tool_list(""));
    }
}

#[cfg(test)]
mod config_state_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds")
    }

    async fn call(handler: &McpHandler, tool: &str, arguments: Value) -> (bool, Value) {
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }))
            .await
            .expect("tools/call receives a response");
        let result = response.result.expect("successful JSON-RPC response");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns JSON text");
        (
            result["isError"] == json!(true),
            serde_json::from_str(text).expect("tool body is JSON"),
        )
    }

    /// #580 through the served boundary: a project configuration that exists
    /// and cannot be parsed is a structured refusal from every tool that reads
    /// it, and no tool that writes it replaces it with the defaults.
    #[tokio::test]
    async fn a_malformed_project_configuration_is_refused_and_never_overwritten() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".konnect").join("project.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original = r#"{"design_rules": ["keep me"],"#;
        std::fs::write(&config, original).unwrap();
        let project_dir = dir.path().display().to_string();

        for (tool, arguments) in [
            ("load_project_config", json!({ "project_dir": project_dir })),
            (
                "save_project_config",
                json!({ "project_dir": project_dir, "key_path": "fab.house", "value": "JLCPCB" }),
            ),
            (
                "add_design_rule",
                json!({ "project_dir": project_dir, "rule": "second", "scope": "project" }),
            ),
        ] {
            let (is_error, body) = call(&handler, tool, arguments).await;
            assert!(is_error, "{tool}: {body}");
            assert_eq!(
                body["error"]["kind"], "invalid_configuration",
                "{tool}: {body}"
            );
            assert!(
                body["error"]["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with("malformed_json:")),
                "{tool}: {body}"
            );
            assert_eq!(
                std::fs::read_to_string(&config).unwrap(),
                original,
                "{tool} left the user's file exactly as it was"
            );
        }
    }

    #[tokio::test]
    async fn an_absent_project_configuration_says_defaults_and_a_save_creates_it() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().display().to_string();

        let (is_error, loaded) = call(
            &handler,
            "load_project_config",
            json!({ "project_dir": project_dir }),
        )
        .await;
        assert!(!is_error, "{loaded}");
        assert_eq!(loaded["source"], "defaults", "{loaded}");
        assert!(
            !dir.path().join(".konnect").exists(),
            "a load of an absent project file writes nothing"
        );

        let (is_error, saved) = call(
            &handler,
            "save_project_config",
            json!({ "project_dir": project_dir, "key_path": "fab.house", "value": "JLCPCB" }),
        )
        .await;
        assert!(!is_error, "{saved}");
        assert_eq!(saved["created"], true, "{saved}");

        let (_, reloaded) = call(
            &handler,
            "load_project_config",
            json!({ "project_dir": project_dir }),
        )
        .await;
        assert_eq!(reloaded["source"], "file", "{reloaded}");
        assert_eq!(reloaded["config"]["fab"]["house"], "JLCPCB", "{reloaded}");
    }
}

#[cfg(test)]
mod erc_report_shape_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    /// KiCad-authored fixture copied from the official `complex_hierarchy` demo.
    const KICAD_AUTHORED_SCHEMATIC: &str =
        include_str!("../../tests/fixtures/project_ownership/complex_hierarchy.kicad_sch");

    /// A stand-in kicad-cli that exits 0 and writes `report` to the `--output`
    /// path (`sch erc --output <path> …`, so the fourth argument).
    fn erc_cli_writing(dir: &std::path::Path, stem: &str, report: &str) -> std::path::PathBuf {
        crate::tools::cli::test_support::write_script(
            dir,
            stem,
            &format!("#!/bin/sh\nprintf '%s' '{report}' > \"$4\"\nexit 0\n"),
            &format!("@echo off\r\n> \"%~4\" echo {report}\r\nexit /b 0\r\n"),
        )
    }

    async fn run_erc_through_dispatch(stem: &str, report: &str) -> (bool, String) {
        let control = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let schematic = project.path().join("clock.kicad_sch");
        std::fs::write(&schematic, KICAD_AUTHORED_SCHEMATIC).unwrap();
        let cli = erc_cli_writing(control.path(), stem, report);

        let handler = McpHandler::new(ServerConfig {
            kicad_cli: cli.display().to_string(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds");
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "run_erc",
                    "arguments": { "schematic": schematic.display().to_string() }
                }
            }))
            .await
            .expect("tools/call receives a response");
        let result = response.result.expect("successful JSON-RPC response");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns text")
            .to_string();
        (result["isError"] == json!(true), text)
    }

    /// #581 through the served boundary: a kicad-cli that exits 0 and writes
    /// something that is not an ERC report must not come back as a clean ERC.
    #[tokio::test]
    async fn an_unrecognised_erc_report_is_an_error_not_zero_violations() {
        for (stem, report) in [
            ("erc-empty-object", "{}"),
            ("erc-drc-shaped", r#"{"violations":[]}"#),
            ("erc-no-sheets", r#"{"sheets":[]}"#),
            (
                "erc-sheet-without-violations",
                r#"{"sheets":[{"path":"/"}]}"#,
            ),
        ] {
            let (is_error, text) = run_erc_through_dispatch(stem, report).await;
            assert!(is_error, "{report} was served as a result: {text}");
            assert!(text.contains("ERC report"), "{report}: {text}");
            assert!(
                !text.contains("\"total\""),
                "{report}: no violation count may be reported: {text}"
            );
        }
    }

    /// The control: a report kicad-cli could write for a clean schematic is a
    /// clean result, so the refusal above is about shape and not about zero.
    #[tokio::test]
    async fn a_conforming_clean_report_is_still_a_clean_result() {
        let (is_error, text) =
            run_erc_through_dispatch("erc-clean", r#"{"sheets":[{"path":"/","violations":[]}]}"#)
                .await;
        assert!(!is_error, "{text}");
        let body: Value = serde_json::from_str(&text).expect("tool body is JSON");
        assert_eq!(body["total"], 0, "{body}");
        assert_eq!(body["errors"], 0, "{body}");
    }
}

#[cfg(test)]
mod sheet_pin_geometry_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    const ROOT: &str =
        include_str!("../../tests/fixtures/sheet_pin_edges/sheet_pin_edges.kicad_sch");
    const CHILD: &str = include_str!("../../tests/fixtures/sheet_pin_edges/child.kicad_sch");
    const LEFT_PIN: &str = "(at 101.6 106.68 180)";

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .unwrap()
    }

    async fn validate(handler: &McpHandler, placement: &str, child_present: bool) -> Value {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sheet_pin_edges.kicad_sch");
        let child = dir.path().join("child.kicad_sch");
        assert_eq!(ROOT.matches(LEFT_PIN).count(), 1);
        let source = ROOT.replace(LEFT_PIN, placement);
        std::fs::write(&root, &source).unwrap();
        if child_present {
            std::fs::write(&child, CHILD).unwrap();
        }
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 687, "method": "tools/call",
                "params": { "name": "validate_sheet_pins", "arguments": { "schematic": root } }
            }))
            .await
            .expect("served tools/call response");
        let result = response.result.expect("JSON-RPC result");
        assert_ne!(result["isError"], true, "{result}");
        assert_eq!(
            std::fs::read_to_string(&root).unwrap(),
            source,
            "validator must not repair the parent"
        );
        if child_present {
            assert_eq!(
                std::fs::read_to_string(&child).unwrap(),
                CHILD,
                "validator must not change the child"
            );
        } else {
            assert!(
                !child.exists(),
                "validator must not create the missing child"
            );
        }
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn sheet_pin_geometry_reports_the_silent_net_merge_repro_through_dispatch() {
        let report = validate(&handler().await, "(at 101.6 106.68 0)", true).await;
        assert_eq!(report["issue_count"], 1, "{report}");
        let issue = &report["issues"][0];
        assert_eq!(issue["kind"], "pin_position_mismatch");
        assert_eq!(issue["sheet"], "child");
        assert_eq!(issue["pin"], "A");
        assert_eq!(issue["file"], "child.kicad_sch");
        assert!(issue["schematic"]
            .as_str()
            .unwrap()
            .ends_with("sheet_pin_edges.kicad_sch"));
        assert_eq!(
            issue["stored_position"],
            json!({"x":101.6,"y":106.68,"rotation":0.0})
        );
        let edge = &issue["expected_edge"];
        assert_eq!(edge["side"], "right");
        assert_eq!(edge["axis"], "x");
        assert_eq!(edge["span_axis"], "y");
        for (field, expected) in [
            ("coordinate", 152.4),
            ("span_start", 101.6),
            ("span_end", 132.08),
        ] {
            assert!((edge[field].as_f64().unwrap() - expected).abs() < 1e-6);
        }
        assert!(issue["recovery"]
            .as_str()
            .unwrap()
            .contains("edit_sheet_pin"));
    }

    #[tokio::test]
    async fn sheet_pin_geometry_checks_all_edges_and_their_spans_through_dispatch() {
        let handler = handler().await;
        for (placement, side) in [
            ("(at 101.6 106.68 0)", "right"),
            ("(at 152.4 106.68 180)", "left"),
            ("(at 110 132.08 90)", "top"),
            ("(at 110 101.6 270)", "bottom"),
            ("(at 101.6 99 180)", "left"),
            ("(at 152.4 134 0)", "right"),
            ("(at 99 101.6 90)", "top"),
            ("(at 154 132.08 270)", "bottom"),
        ] {
            let report = validate(&handler, placement, true).await;
            assert_eq!(report["issue_count"], 1, "{placement}: {report}");
            assert_eq!(report["issues"][0]["expected_edge"]["side"], side);
        }
        for placement in [
            LEFT_PIN,
            "(at 152.4 110 0)",
            "(at 110 101.6 90)",
            "(at 110 132.08 270)",
            "(at 101.6 101.6 180)",
            "(at 152.4 132.08 0)",
            "(at 101.6000005 106.68 180)",
        ] {
            let report = validate(&handler, placement, true).await;
            assert_eq!(report["issue_count"], 0, "{placement}: {report}");
        }
    }

    #[tokio::test]
    async fn sheet_pin_geometry_checks_parent_even_when_child_is_missing() {
        let report = validate(&handler().await, "(at 101.6 106.68 0)", false).await;
        assert_eq!(report["issue_count"], 2, "{report}");
        assert_eq!(report["issues"][0]["kind"], "pin_position_mismatch");
        assert_eq!(report["issues"][1]["error"], "child file not found on disk");
    }

    #[tokio::test]
    async fn sheet_pin_geometry_reports_a_rotation_that_names_no_edge() {
        let report = validate(&handler().await, "(at 101.6 106.68 45)", true).await;
        assert_eq!(report["issue_count"], 1, "{report}");
        assert_eq!(report["issues"][0]["kind"], "invalid_pin_rotation");
        assert_eq!(report["issues"][0]["stored_position"]["rotation"], 45.0);
        assert!(report["issues"][0]["expected_edge"].is_null());
    }
}

#[cfg(test)]
mod ipc_uncertainty_dispatch_tests {
    use super::*;
    use crate::test_support::MockIpcServer;
    use crate::tools::{pcb_board::board_mock::board_document, ServerConfig};
    use konnect_ipc::{builders::pack_any, gen::kiapi};

    #[tokio::test]
    async fn served_write_preserves_unknown_outcome_and_saved_file() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        let before = include_str!("../../../konnect-sexp/tests/fixtures/gr_poly_outline.kicad_pcb");
        std::fs::write(&board, before).unwrap();
        let document = board_document(&board.to_string_lossy());
        let mock = MockIpcServer::spawn("unknown-write", move |request| {
            let command = request.message.unwrap();
            if command.type_url.ends_with("GetOpenDocuments") {
                kiapi::common::ApiResponse {
                    status: Some(kiapi::common::ApiResponseStatus {
                        status: kiapi::common::ApiStatusCode::AsOk as i32,
                        error_message: String::new(),
                    }),
                    header: None,
                    message: Some(pack_any(
                        &kiapi::common::commands::GetOpenDocumentsResponse {
                            documents: vec![document.clone()],
                        },
                        "kiapi.common.commands.GetOpenDocumentsResponse",
                    )),
                }
            } else {
                kiapi::common::ApiResponse {
                    status: None,
                    header: None,
                    message: None,
                }
            }
        });
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: mock.address().to_string(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .unwrap();
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 658, "method": "tools/call",
                "params": { "name": "add_mounting_hole", "arguments": {
                    "board": board.to_string_lossy(), "x": 5.0, "y": 6.0, "reference": "H1"
                }}
            }))
            .await
            .unwrap();
        let result = response.result.unwrap();
        assert_eq!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let value: Value = serde_json::from_str(text).unwrap();
        assert_eq!(value["error"]["kind"], "ipc_outcome_unknown", "{value}");
        assert_eq!(value["error"]["retry_safe"], false);
        assert_eq!(value["error"]["board_state"], "unknown");
        assert!(!text.contains("was not modified"));
        assert_eq!(std::fs::read_to_string(board).unwrap(), before);
    }
}

#[cfg(test)]
mod component_properties_dispatch_tests {
    use super::*;
    use crate::tools::ServerConfig;

    const SHEET: &str = include_str!("../../tests/fixtures/component_fields_kicad10.kicad_sch");
    const R1_UUID: &str = "8b9b7750-3421-4b18-92a3-4bddb63e9056";
    const U1_UNIT_1: &str = "db4e5e3c-9adc-40eb-a748-d1a1a0578a45";

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds")
    }

    async fn call(handler: &McpHandler, tool: &str, arguments: Value) -> Value {
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 679,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }))
            .await
            .expect("tools/call receives a response");
        let result = response.result.expect("successful JSON-RPC response");
        assert_ne!(result["isError"], json!(true), "{result}");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool returns JSON text");
        serde_json::from_str(text).expect("tool body is JSON")
    }

    fn schematic(dir: &tempfile::TempDir) -> String {
        let path = dir.path().join("properties.kicad_sch");
        std::fs::write(&path, SHEET).unwrap();
        path.display().to_string()
    }

    /// R1 as the fixture stores it: every existing field of its list row, and
    /// its properties with the standard and empty ones included.
    fn r1_row() -> Value {
        json!({
            "reference": "R1",
            "value": "10k",
            "footprint": "",
            "lib_id": "Device:R",
            "x": 101.6,
            "y": 76.2,
            "rotation": 0.0,
            "mirror_x": false,
            "mirror_y": false,
            "properties": {
                "Reference": "R1",
                "Value": "10k",
                "Footprint": "",
                "Datasheet": "",
                "Description": "Resistor",
                "LCSC": "C679001",
                "MPN": "MPN-679-R1"
            }
        })
    }

    /// `properties` is a public response field (#679); prove KiCad-saved
    /// `LCSC` and `MPN` survive the served `tools/call` boundary and leave
    /// every existing field as it was.
    #[tokio::test]
    async fn get_reports_custom_properties_across_the_served_dispatch() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let schematic = schematic(&dir);

        let r1 = call(
            &handler,
            "get_schematic_component",
            json!({ "schematic": schematic, "reference": "R1" }),
        )
        .await;
        let mut expected = r1_row();
        expected["uuid"] = json!(R1_UUID);
        expected["unit_count"] = json!(1);
        expected["units"] = json!([{
            "unit": 1,
            "x": 101.6,
            "y": 76.2,
            "rotation": 0.0,
            "mirror_x": false,
            "mirror_y": false,
            "uuid": R1_UUID
        }]);
        assert_eq!(r1, expected);

        // KiCad saved U1's unit 2 first; the component is still unit 1.
        let u1 = call(
            &handler,
            "get_schematic_component",
            json!({ "schematic": schematic, "reference": "U1" }),
        )
        .await;
        assert_eq!(u1["uuid"], U1_UNIT_1, "{u1}");
        assert_eq!(u1["properties"]["LCSC"], "C679002", "{u1}");
        assert_eq!(u1["properties"]["MPN"], "MPN-679-U1", "{u1}");
    }

    /// The same through `list_schematic_components`, one object on each placed
    /// unit's row.
    #[tokio::test]
    async fn list_reports_custom_properties_across_the_served_dispatch() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let listed = call(
            &handler,
            "list_schematic_components",
            json!({ "schematic": schematic(&dir) }),
        )
        .await;
        assert_eq!(listed["count"], 4, "{listed}");
        for row in listed["components"].as_array().unwrap() {
            match row["reference"].as_str() {
                Some("R1") => assert_eq!(*row, r1_row()),
                Some("U1") => {
                    assert_eq!(row["properties"]["LCSC"], "C679002", "{listed}");
                    assert_eq!(row["properties"]["MPN"], "MPN-679-U1", "{listed}");
                }
                other => panic!("unexpected reference {other:?}: {listed}"),
            }
        }
    }
}

#[cfg(test)]
mod label_children_dispatch_tests {
    //! An unrelated schematic edit must keep every child KiCad wrote on a label,
    //! `(fields_autoplaced …)` in particular, in the form the file used (#695).
    use super::*;
    use crate::tools::ServerConfig;

    const KICAD7: &str =
        include_str!("../../../konnect-schematic-editor/tests/fixtures/labels_kicad7.kicad_sch");
    const KICAD9: &str =
        include_str!("../../../konnect-schematic-editor/tests/fixtures/labels_kicad9.kicad_sch");

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: true,
        })
        .await
        .unwrap()
    }

    /// Serve one `add_wire` far from every label and return the file it wrote.
    async fn add_unrelated_wire(source: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let sheet = dir.path().join("labels.kicad_sch");
        std::fs::write(&sheet, source).unwrap();
        let response = handler()
            .await
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 695, "method": "tools/call",
                "params": { "name": "add_wire", "arguments": {
                    "schematic": sheet, "x1": 12.7, "y1": 12.7, "x2": 25.4, "y2": 12.7
                } }
            }))
            .await
            .expect("served tools/call response");
        let result = response.result.expect("JSON-RPC result");
        assert_ne!(result["isError"], true, "{result}");
        let written = std::fs::read_to_string(&sheet).unwrap();
        assert!(written.contains("(wire"), "the edit was not written");
        written
    }

    /// The text that follows `anchor` in `text`, from its next child on.
    fn after<'a>(text: &'a str, anchor: &str) -> &'a str {
        let at = text
            .find(anchor)
            .unwrap_or_else(|| panic!("{anchor} missing"));
        text[at + anchor.len()..].trim_start()
    }

    #[tokio::test]
    async fn a_kicad8_or_later_token_keeps_its_value_and_position() {
        let written = add_unrelated_wire(KICAD9).await;
        assert_eq!(written.matches("(fields_autoplaced yes)").count(), 1);
        assert!(after(&written, "(at 226.695 151.13 180)").starts_with("(fields_autoplaced yes)"));
        // The label that never had the token still does not.
        let cc2 = &written[written.find("(label \"CC2\"").unwrap()..];
        assert!(!cc2[..cc2.find("(uuid").unwrap()].contains("fields_autoplaced"));
    }

    #[tokio::test]
    async fn a_kicad7_bare_token_stays_bare_on_both_label_types() {
        let written = add_unrelated_wire(KICAD7).await;
        assert_eq!(
            written.matches("(fields_autoplaced)").count(),
            2,
            "{written}"
        );
        assert!(!written.contains("fields_autoplaced yes"), "{written}");
        assert!(after(&written, "(at 187.96 275.59 0)").starts_with("(fields_autoplaced)"));
        assert!(after(&written, "(at 394.97 69.85 0)").starts_with("(fields_autoplaced)"));
    }
}

#[cfg(test)]
mod rip_up_state_dispatch_tests {
    //! Pass 27 review P1/P2, through the MCP handler (schema validation
    //! included): the `rip_up_state` one `check_routability` call returns is
    //! accepted back as `previous_state`, and without it the pre-check reads
    //! the board's route log of what rip_up_nets and apply_specctra_ses did.
    use super::*;
    use crate::tools::ServerConfig;

    const LAYERS: &str = "(layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))";
    const BLOCKERS: &str = "(segment (start 10 2) (end 10 18) (width 0.2) (layer \"F.Cu\") (net \"X\") (uuid \"x1\")) \
                            (segment (start 11 2) (end 11 18) (width 0.2) (layer \"B.Cu\") (net \"Y\") (uuid \"y1\"))";

    fn part(reference: &str, x: f64, n1: &str, n2: &str) -> String {
        format!(
            "(footprint \"R\" (layer \"F.Cu\") (at {x} 10) (property \"Reference\" \"{reference}\") \
             (pad \"1\" smd rect (at -0.8 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"{n1}\")) \
             (pad \"2\" smd rect (at 0.8 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"{n2}\")))"
        )
    }

    fn board(extra: &str) -> String {
        format!(
            "(kicad_pcb (version 20260206) {LAYERS} (gr_rect (start 0 0) (end 20 20) (layer \"Edge.Cuts\")) {}{}{extra})",
            part("R1", 3.0, "A", "N"),
            part("R2", 17.0, "N", "B")
        )
    }

    async fn handler() -> McpHandler {
        McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .expect("handler builds")
    }

    async fn call(handler: &McpHandler, id: u64, args: Value) -> Value {
        let response = handler
            .handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "check_routability", "arguments": args}}))
            .await
            .expect("a response");
        let result = response.result.expect("a tool result");
        assert_ne!(result["isError"], true, "{result}");
        serde_json::from_str(result["content"][0]["text"].as_str().expect("text")).expect("JSON")
    }

    fn actions(out: &Value) -> Vec<String> {
        out["needs_action"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap().to_string()).collect()
    }

    fn log_event(path: &std::path::Path, kind: &str, nets: &[&str], open: &[&str], undo: usize) {
        // As rip_up_nets and apply_specctra_ses log it: the nets, the board's
        // hash after the commit, and the undo entries the call added.
        let text = std::fs::read_to_string(path).unwrap();
        crate::tools::route_log::append(
            path,
            crate::tools::route_log::Event {
                kind: kind.into(),
                nets: nets.iter().map(|s| s.to_string()).collect(),
                open_nets: open.iter().map(|s| s.to_string()).collect(),
                board_sha256: Some(crate::tools::route_log::sha256_hex(&text)),
                undo_entries: Some(undo),
                undo_last_entry: Some(if kind == "rip_up" { "Rip up nets".into() } else { "Import Freerouting SES".into() }),
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn rip_up_state_round_trips_through_the_schema_and_the_route_log_drives_the_next_round() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.kicad_pcb");
        std::fs::write(&path, board(BLOCKERS)).unwrap();
        let args = |extra: Value| {
            let mut a = json!({"board": path.display().to_string(), "airwires": "mst"});
            if let (Value::Object(m), Value::Object(e)) = (&mut a, extra) {
                m.extend(e);
            }
            a
        };
        // Round 1: no memory yet.
        let first = call(&handler, 1, args(json!({}))).await;
        assert_eq!(first["rip_up_state"]["source"], "none");
        assert_eq!(first["rip_up_state"]["round"], 1);
        assert!(actions(&first).contains(&"rip_up_and_reroute".to_string()));
        // R1: the log lives in .konnect/route-log/, git-ignored by its own
        // .gitignore; nothing is written beside the board.
        let root = dir.path().canonicalize().unwrap();
        assert!(root.join(".konnect/route-log/b.json").is_file());
        assert_eq!(std::fs::read_to_string(root.join(".konnect/route-log/.gitignore")).unwrap().lines().filter(|l| *l == "*").count(), 1);
        assert_eq!(std::fs::read_dir(&root).unwrap().filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().to_string()).collect::<std::collections::BTreeSet<_>>(), ["b.kicad_pcb".to_string(), ".konnect".to_string()].into_iter().collect());
        assert_eq!(first["rip_up_state"]["log"], json!(root.join(".konnect/route-log/b.json")));
        // P1: the returned state is accepted back through the schema.
        // Review D5: a plain echo says nothing ran (rerouted: false), so the
        // round stays; the caller's rerouted: true advances it.
        let echoed = call(&handler, 2, args(json!({"previous_state": first["rip_up_state"].clone()}))).await;
        assert_eq!(echoed["rip_up_state"]["source"], "previous_state");
        assert_eq!(echoed["rip_up_state"]["round"], 1, "nothing ran: the round stays");
        let mut ran = first["rip_up_state"].clone();
        ran["rerouted"] = json!(true);
        let followed = call(&handler, 2, args(json!({"previous_state": ran}))).await;
        assert_eq!(followed["rip_up_state"]["round"], 2, "the round advances");
        // P2: two pre-checks with nothing done in between never say stop.
        let again = call(&handler, 3, args(json!({}))).await;
        assert_eq!(again["rip_up_state"]["source"], "route_log");
        assert!(!actions(&again).contains(&"stop_rip_up".to_string()), "{:?}", actions(&again));
        let round_before = again["rip_up_state"]["round"].as_u64().unwrap();
        // The advice followed, as the tools log it: X and Y ripped, then
        // routed again the same way; N still open.
        std::fs::write(&path, board("")).unwrap();
        log_event(&path, "rip_up", &["X", "Y"], &[], 1);
        std::fs::write(&path, board(BLOCKERS)).unwrap();
        log_event(&path, "import", &["X", "Y"], &["N"], 3);
        let after = call(&handler, 4, args(json!({}))).await;
        assert_eq!(after["rip_up_state"]["source"], "route_log");
        assert_eq!(after["rip_up_state"]["round"].as_u64().unwrap(), round_before + 1, "once per reroute");
        assert_eq!(after["rip_up_state"]["ripped"], json!(["X", "Y"]), "what was ripped, not what was proposed");
        let names = actions(&after);
        assert!(names.contains(&"stop_rip_up".to_string()) && !names.contains(&"rip_up_and_reroute".to_string()), "{names:?}");
        assert!(after["recommendation"].as_str().unwrap().starts_with("Stop ripping up"), "{}", after["recommendation"]);
        assert!(!after["recommendation"].as_str().unwrap().contains("previous_state"));
        // R2: the board replaced behind the log's back (a checkout, a hand
        // edit): no logged call explains it, so the memory starts fresh.
        std::fs::write(&path, board(BLOCKERS).replace("(start 10 2)", "(start 10 1)")).unwrap();
        let stale = call(&handler, 5, args(json!({}))).await;
        assert_eq!(stale["rip_up_state"]["source"], "route_log_stale");
        assert!(stale["rip_up_state"]["stale_note"].as_str().unwrap().contains("starts fresh"));
        assert_eq!(stale["rip_up_state"]["round"], 1);
        assert!(!actions(&stale).contains(&"stop_rip_up".to_string()), "{:?}", actions(&stale));
        // A Konnect call between pre-checks explains a change: not stale.
        std::fs::write(&path, board(BLOCKERS).replace("(start 10 2)", "(start 10 3)")).unwrap();
        crate::tools::route_log::note_tool_call(&handler.ctx, "route_path", &json!({"board": path.display().to_string()}), &json!({"undo": "one KiCad undo step ('Route path')"})).await;
        let logged = crate::tools::route_log::read(&path);
        let last = logged.last().unwrap();
        assert_eq!((last.kind.as_str(), last.undo_entries), ("tool", Some(1)));
        assert_eq!(last.board_sha256.as_deref(), Some(crate::tools::route_log::sha256_hex(&std::fs::read_to_string(&path).unwrap()).as_str()), "Low 1: the hash after the call");
        // A read-only tool, or a call that changed nothing, adds no event.
        crate::tools::route_log::note_tool_call(&handler.ctx, "render_board_png", &json!({"board": path.display().to_string()}), &json!({})).await;
        crate::tools::route_log::note_tool_call(&handler.ctx, "route_path", &json!({"board": path.display().to_string()}), &json!({})).await;
        assert_eq!(crate::tools::route_log::read(&path).len(), logged.len());
        let explained = call(&handler, 6, args(json!({}))).await;
        assert_eq!(explained["rip_up_state"]["source"], "route_log");
        // Group and whole-board pre-checks keep separate rounds.
        let grouped = call(&handler, 7, args(json!({"nets": ["N"]}))).await;
        assert_eq!(grouped["rip_up_state"]["scope"], "group:nets=N;classes=");
        assert_eq!(grouped["rip_up_state"]["source"], "none", "no earlier pre-check of this group");
    }

    #[tokio::test]
    async fn a_round_that_made_it_worse_is_undone_before_hand_routing() {
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.kicad_pcb");
        std::fs::write(&path, board(BLOCKERS)).unwrap();
        let args = json!({"board": path.display().to_string(), "airwires": "mst"});
        let first = call(&handler, 1, args.clone()).await;
        assert_eq!(first["rip_up_state"]["open_nets"], json!(["N"]));
        // The round: X and Y ripped (rip_up_nets checkpoints the board first),
        // rerouted so that they now block a second net M as well (two more
        // parts on M across the blockers), then a zone refill.
        let before = crate::tools::board_history::write_checkpoint(&path, &board(BLOCKERS), "before-rip-up", "live").unwrap();
        std::fs::write(&path, board("")).unwrap();
        log_event(&path, "rip_up", &["X", "Y"], &[], 1);
        {
            let mut events = crate::tools::route_log::read(&path);
            events.last_mut().unwrap().checkpoint = Some(before.clone());
            std::fs::write(crate::tools::route_log::log_path(&path), serde_json::to_string(&events).unwrap()).unwrap();
        }
        let worse = board(&format!("{BLOCKERS} {} {}", part("R3", 3.0, "C", "M").replace("(at 3 10)", "(at 3 14)"), part("R4", 17.0, "M", "D").replace("(at 17 10)", "(at 17 14)")));
        std::fs::write(&path, &worse).unwrap();
        log_event(&path, "import", &["X", "Y"], &["M", "N"], 2);
        std::fs::write(&path, format!("{worse} ")).unwrap();
        crate::tools::route_log::append(&path, crate::tools::route_log::Event { kind: "tool".into(), tool: Some("refill_zones".into()), undo_entries: Some(1), board_sha256: Some(crate::tools::route_log::sha256_hex(&worse.replace("(uuid \"y1\")", "(uuid \"y1\") (filled)"))), ..Default::default() }).unwrap();
        std::fs::write(&path, worse.replace("(uuid \"y1\")", "(uuid \"y1\") (filled)")).unwrap();
        let out = call(&handler, 2, args).await;
        assert_eq!(out["rip_up_state"]["open_nets"], json!(["M", "N"]));
        let names = actions(&out);
        let undo = names.iter().position(|a| a == "undo_last_round").unwrap_or_else(|| panic!("{names:?}"));
        assert!(names.iter().position(|a| a == "stop_rip_up").is_none_or(|stop| undo < stop), "{names:?}");
        let action = out["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "undo_last_round").unwrap();
        // F2: the count includes the refill (4, not 3), and the path is one
        // the AI can take: restore_checkpoint with the checkpoint the rip-up
        // took; the user's Ctrl-Z is the named alternative.
        assert_eq!((action["open_nets_before"].as_u64(), action["open_nets_now"].as_u64(), action["undo_entries"].as_u64()), (Some(1), Some(2), Some(4)));
        assert_eq!(action["newly_open"], json!(["M"]));
        assert_eq!((action["tool"].as_str(), action["checkpoint"].as_str()), (Some("restore_checkpoint"), Some(before.as_str())), "{action}");
        assert!(action["user_alternative"].as_str().unwrap().contains("Ctrl-Z 4 times"), "{action}");
        let rec = out["recommendation"].as_str().unwrap();
        assert!(rec.starts_with("Undo the last round first") && rec.contains(&format!("restore_checkpoint with checkpoint '{before}'")), "{rec}");
        let undo_at = rec.find("Undo the last round").unwrap();
        assert!(rec.find("by hand").is_none_or(|hand| hand > undo_at), "{rec}");
        // Follow it (Pass 28, F1/F2): restore_checkpoint, as named, through
        // the MCP handler (the board is closed here, so the file path). The
        // board is back in the state of the first pre-check: the log rewinds
        // there, not to "stale", and remembers that ripping X and Y from
        // this state was tried: no repeat proposal; the advice is stop.
        let restore = handler
            .handle_message(json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "restore_checkpoint", "arguments": {"board": path.display().to_string(), "checkpoint": before}}}))
            .await
            .unwrap()
            .result
            .unwrap();
        assert_ne!(restore["isError"], true, "{restore}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), board(BLOCKERS));
        for id in [3, 4] {
            let back = call(&handler, id, json!({"board": path.display().to_string(), "airwires": "mst"})).await;
            // Pass 32 (#9): the second check, with nothing done since the
            // first, sees what the first saw (the rewound state), so the
            // two give the same advice.
            assert_eq!(back["rip_up_state"]["source"], "route_log_rewound", "{}", back["rip_up_state"]);
            assert_eq!(back["rip_up_state"]["open_nets"], json!(["N"]));
            assert_eq!(back["rip_up_state"]["tried"], json!(["X", "Y"]), "kept while the board stays in this state");
            let names = actions(&back);
            assert!(!names.contains(&"rip_up_and_reroute".to_string()) && !names.contains(&"undo_last_round".to_string()), "{names:?}");
            let stop = back["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "stop_rip_up").unwrap_or_else(|| panic!("{names:?}"));
            assert!(stop["why"].as_str().unwrap().contains("tried and undone") && !stop["route_by_hand"].as_array().unwrap().is_empty(), "{stop}");
            let rec = back["recommendation"].as_str().unwrap();
            assert!(rec.starts_with("Stop ripping up") && !rec.contains("rip up X") && !rec.contains("rip up Y"), "{rec}");
        }
    }

    #[tokio::test]
    async fn a_grouped_pass_that_ripped_nothing_keeps_the_fallback_it_was_offered() {
        // Pass 28, F4: the first check offers a grouped pass with a rip-up
        // fallback; the pass routes nothing (an import, no rip-up). The next
        // check does not say "stop ripping up": the fallback applies now.
        let handler = handler().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.kicad_pcb");
        std::fs::write(&path, board(BLOCKERS)).unwrap();
        let args = json!({"board": path.display().to_string(), "airwires": "mst"});
        let first = call(&handler, 1, args.clone()).await;
        let offered: Vec<String> = first["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "rip_up_and_reroute").unwrap()["rip_up_nets"].as_array().unwrap().iter().map(|n| n["net"].as_str().unwrap().to_string()).collect();
        assert!(!offered.is_empty());
        // Pass 28 Low 2 removed `rerouted`; review D5 puts it back as false
        // (nothing ran), so an echo of this state is no reroute round.
        assert_eq!(first["rip_up_state"]["rerouted"], json!(false), "D5: a first call says nothing ran");
        log_event(&path, "import", &[], &["N"], 0);
        let after = call(&handler, 2, args).await;
        let names = actions(&after);
        assert!(!names.contains(&"stop_rip_up".to_string()), "{names:?}");
        let fallback = after["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "rip_up_and_reroute").unwrap_or_else(|| panic!("{names:?}"));
        let now: Vec<String> = fallback["rip_up_nets"].as_array().unwrap().iter().map(|n| n["net"].as_str().unwrap().to_string()).collect();
        assert_eq!(now, offered, "the same fallback");
        assert!(fallback["fallback_for"].as_str().unwrap().contains("applies now"));
        let rec = after["recommendation"].as_str().unwrap();
        assert!(rec.starts_with("The grouped pass left") && rec.contains("nothing was ripped up"), "{rec}");
    }

    /// The tracks of a board text as KiCad's GetItems lists them.
    fn tracks_of(text: &str) -> Vec<prost_types::Any> {
        let tree = konnect_sexp::parse_sexp(text).unwrap();
        tree.find_all("segment")
            .iter()
            .map(|seg| {
                let xy = |k: &str| {
                    let n = seg.find(k).unwrap();
                    (n.get_f64(1).unwrap(), n.get_f64(2).unwrap())
                };
                let word = |k: &str| seg.find(k).and_then(|n| n.get(1)).and_then(konnect_sexp::SexpNode::as_str).unwrap().to_string();
                let ((x1, y1), (x2, y2)) = (xy("start"), xy("end"));
                let width = seg.find("width").and_then(|n| n.get_f64(1)).unwrap();
                let mut track = konnect_ipc::builders::build_track(&word("net"), 1, &word("layer"), width, x1, y1, x2, y2);
                track.id = Some(konnect_ipc::gen::kiapi::common::types::Kiid { value: word("uuid") });
                konnect_ipc::builders::pack_any(&track, "kiapi.board.types.Track")
            })
            .collect()
    }

    /// A KiCad holding `path` whose board is `live`: SaveDocumentToString,
    /// GetItems (tracks), a commit with DeleteItems (rip_up_nets), and
    /// RevertDocument reading the file, as KiCad 10.0.8 does.
    fn kicad(path: &std::path::Path, live: std::sync::Arc<std::sync::Mutex<String>>) -> crate::test_support::MockIpcServer {
        use konnect_ipc::gen::kiapi;
        use prost::Message;
        let file = path.to_path_buf();
        crate::tools::pcb_board::board_mock::spawn_kicad_holding_board(path, move |command| {
            use konnect_ipc::builders::pack_any as pack;
            let name = command.type_url.rsplit('.').next().unwrap();
            match name {
                "SaveDocumentToString" => Some(pack(&kiapi::common::commands::SavedDocumentResponse { contents: live.lock().unwrap().clone(), document: None }, "kiapi.common.commands.SavedDocumentResponse")),
                "GetItems" => Some(pack(&kiapi::common::commands::GetItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, items: tracks_of(&live.lock().unwrap()) }, "kiapi.common.commands.GetItemsResponse")),
                "BeginCommit" => Some(pack(&kiapi::common::commands::BeginCommitResponse { id: Some(kiapi::common::types::Kiid { value: "commit-1".into() }) }, "kiapi.common.commands.BeginCommitResponse")),
                "EndCommit" => Some(pack(&kiapi::common::commands::EndCommitResponse {}, "kiapi.common.commands.EndCommitResponse")),
                "DeleteItems" => {
                    let request = kiapi::common::commands::DeleteItems::decode(command.value.as_slice()).unwrap();
                    let mut text = live.lock().unwrap();
                    for id in request.item_ids {
                        let tag = format!("(uuid \"{}\"))", id.value);
                        let at = text.find(&tag).unwrap();
                        let start = text[..at].rfind("(segment").unwrap();
                        text.replace_range(start..at + tag.len(), "");
                    }
                    Some(pack(&kiapi::common::commands::DeleteItemsResponse { header: None, status: kiapi::common::types::ItemRequestStatus::IrsOk as i32, deleted_items: vec![] }, "kiapi.common.commands.DeleteItemsResponse"))
                }
                "RevertDocument" => {
                    *live.lock().unwrap() = std::fs::read_to_string(&file).unwrap();
                    None
                }
                other => panic!("unexpected IPC command {other}"),
            }
        })
    }

    async fn tool(handler: &McpHandler, id: u64, name: &str, args: Value) -> Value {
        let result = handler
            .handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}}))
            .await
            .expect("a response")
            .result
            .expect("a tool result");
        assert_ne!(result["isError"], true, "{name}: {result}");
        serde_json::from_str(result["content"][0]["text"].as_str().expect("text")).expect("JSON")
    }

    /// Pass 31 (board run #12): a region alone selects every net's copper
    /// touching it, through dispatch against the mock KiCad.
    #[tokio::test]
    async fn rip_up_nets_takes_a_region_alone() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.kicad_pcb");
        let start = board(BLOCKERS);
        std::fs::write(&path, &start).unwrap();
        std::fs::write(dir.path().join("~b.kicad_pcb.lck"), "{\"hostname\":\"mock\",\"username\":\"kicad\"}").unwrap();
        let live = Arc::new(Mutex::new(start.clone()));
        let server = kicad(&path, live.clone());
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: server.address().into(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .unwrap();
        let board_arg = path.display().to_string();
        let plan = tool(&handler, 1, "rip_up_nets", json!({"board": board_arg, "region": {"x0": 9.5, "y0": 0, "x1": 10.5, "y1": 20}})).await;
        assert_eq!(plan["nets"], json!(["X"]), "{plan}");
        assert_eq!(plan["count"], 1);
        let wide = tool(&handler, 2, "rip_up_nets", json!({"board": board_arg, "region": {"x0": 0, "y0": 0, "x1": 20, "y1": 20}})).await;
        assert_eq!(wide["nets"].as_array().unwrap().len(), 2, "{wide}");
        assert_eq!(*live.lock().unwrap(), start, "a dry run changes nothing");
    }

    #[tokio::test]
    async fn the_undo_path_works_on_a_board_kicad_holds_and_its_memory_stays_true() {
        // Pass 28 review, chained through the MCP handler against a mock
        // KiCad that holds the board (its lock file present):
        // check_routability -> rip_up_nets -> import -> check_routability
        // (undo_last_round) -> restore_checkpoint (H1) -> check_routability
        // (rewound, stop) -> the same rip-up again (M4) -> restore -> an
        // unrelated edit, then one that matters (M3).
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.kicad_pcb");
        let r9 = part("R9", 10.0, "P", "Q").replace("(at 10 10)", "(at 10 17)");
        let start = board(&format!("{BLOCKERS} {r9}"));
        std::fs::write(&path, &start).unwrap();
        let lock = dir.path().join("~b.kicad_pcb.lck");
        std::fs::write(&lock, "{\"hostname\":\"mock\",\"username\":\"kicad\"}").unwrap();
        let live = Arc::new(Mutex::new(start.clone()));
        let server = kicad(&path, live.clone());
        let handler = McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: server.address().into(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: true,
        })
        .await
        .unwrap();
        let board_arg = path.display().to_string();
        let check = |id: u64| {
            let h = &handler;
            let args = json!({"board": board_arg, "airwires": "mst"});
            async move { tool(h, id, "check_routability", args).await }
        };
        let first = check(1).await;
        assert_eq!(first["board_source"], "ipc");
        assert!(actions(&first).contains(&"rip_up_and_reroute".to_string()), "{:?}", actions(&first));
        // The rip-up, through rip_up_nets: it checkpoints KiCad's board.
        let rip = tool(&handler, 2, "rip_up_nets", json!({"board": board_arg, "nets": ["X", "Y"], "dry_run": false})).await;
        assert_eq!(rip["deleted"], true, "{rip}");
        let before = rip["checkpoint_before"].as_str().unwrap().to_string();
        // The import, as apply_specctra_ses logs it: X and Y back, and a
        // second net M left open (the round made it worse).
        let worse = board(&format!("{BLOCKERS} {r9} {} {}", part("R3", 3.0, "C", "M").replace("(at 3 10)", "(at 3 14)"), part("R4", 17.0, "M", "D").replace("(at 17 10)", "(at 17 14)")));
        *live.lock().unwrap() = worse.clone();
        crate::tools::route_log::append(&path, crate::tools::route_log::Event { kind: "import".into(), nets: vec!["X".into(), "Y".into()], open_nets: vec!["M".into(), "N".into()], board_sha256: Some(crate::tools::route_log::sha256_hex(&worse)), undo_entries: Some(1), undo_last_entry: Some("Import Freerouting SES".into()), ..Default::default() }).unwrap();
        let after = check(3).await;
        let undo = after["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "undo_last_round").unwrap_or_else(|| panic!("{:?}", actions(&after)));
        assert_eq!((undo["tool"].as_str(), undo["checkpoint"].as_str()), (Some("restore_checkpoint"), Some(before.as_str())));
        // H1: restore as named, with KiCad holding the board and its lock.
        let restored = tool(&handler, 4, "restore_checkpoint", json!({"board": board_arg, "checkpoint": before})).await;
        assert!(restored["method"].as_str().unwrap().contains("RevertDocument"), "{restored}");
        assert_eq!(*live.lock().unwrap(), start, "KiCad reloaded the checkpoint");
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "{\"hostname\":\"mock\",\"username\":\"kicad\"}", "the lock is left alone");
        let back = check(5).await;
        assert_eq!(back["rip_up_state"]["source"], "route_log_rewound", "{}", back["rip_up_state"]);
        assert_eq!(back["rip_up_state"]["tried"], json!(["X", "Y"]));
        let note = back["rip_up_state"]["rewind_note"].as_str().unwrap();
        assert!(note.contains("the 2 later call(s) that changed it (rip_up_nets, apply_specctra_ses) were undone"), "{note}");
        assert!(actions(&back).contains(&"stop_rip_up".to_string()) && !actions(&back).contains(&"rip_up_and_reroute".to_string()), "{:?}", actions(&back));
        // M4: the same rip-up again from here reproduces the old rip-up's
        // board exactly. It is that rip-up, not an undo.
        let again = tool(&handler, 6, "rip_up_nets", json!({"board": board_arg, "nets": ["X", "Y"], "dry_run": false})).await;
        assert_eq!(again["deleted"], true);
        let forward = check(7).await;
        let state = &forward["rip_up_state"];
        assert_eq!(state["source"], "route_log", "{state}");
        assert!(state.get("rewind_note").is_none(), "{state}");
        assert_eq!(state["tried"], json!([]));
        assert!(state["tried_note"].as_str().unwrap().contains("rip_up_nets changed the board since"), "{state}");
        // Back to the start again.
        let id = again["checkpoint_before"].as_str().unwrap().to_string();
        tool(&handler, 8, "restore_checkpoint", json!({"board": board_arg, "checkpoint": id})).await;
        let rewound = check(9).await;
        assert_eq!(rewound["rip_up_state"]["tried"], json!(["X", "Y"]), "{}", rewound["rip_up_state"]);
        // M3: an unrelated part (no pad on N, X or Y) moved by 0.1 mm, through
        // a logged call: the memory holds, and says why.
        let moved = start.replace("(at 10 17)", "(at 10.1 17)");
        *live.lock().unwrap() = moved.clone();
        crate::tools::route_log::note_tool_call(&handler.ctx, "move_component", &json!({"board": board_arg}), &json!({"moved": "R9"})).await;
        let kept = check(10).await;
        let state = kept["rip_up_state"].clone();
        assert_eq!(state["tried"], json!(["X", "Y"]), "{state}");
        assert!(state["tried_note"].as_str().unwrap().contains("still not proposed again") && state["tried_note"].as_str().unwrap().contains("move_component"), "{state}");
        assert!(actions(&kept).contains(&"stop_rip_up".to_string()), "{:?}", actions(&kept));
        let stop = kept["needs_action"].as_array().unwrap().iter().find(|a| a["action"] == "stop_rip_up").unwrap();
        assert!(stop["why"].as_str().unwrap().contains("differs from this one only in what cannot change that round"), "{stop}");
        assert!(!kept.to_string().contains("tried_basis") && !kept.to_string().contains("tried_changed_by"), "internal keys stay internal");
        // The output state, tried_note included, is accepted back.
        let echoed = tool(&handler, 11, "check_routability", json!({"board": board_arg, "airwires": "mst", "previous_state": state})).await;
        assert_eq!(echoed["rip_up_state"]["source"], "previous_state");
        // Moved again by hand in KiCad, no call logged (stale): still holds.
        *live.lock().unwrap() = start.replace("(at 10 17)", "(at 10.2 17)");
        let by_hand = check(12).await;
        assert_eq!(by_hand["rip_up_state"]["source"], "route_log_stale");
        assert_eq!(by_hand["rip_up_state"]["tried"], json!(["X", "Y"]), "{}", by_hand["rip_up_state"]);
        // R2 has a pad on the blocked net N: that can change the outcome, so
        // the round may be proposed again, and the response says so.
        *live.lock().unwrap() = start.replace("(at 10 17)", "(at 10.2 17)").replace("(at 17 10)", "(at 17.1 10)");
        crate::tools::route_log::note_tool_call(&handler.ctx, "move_component", &json!({"board": board_arg}), &json!({"moved": "R2"})).await;
        let released = check(13).await;
        let state = &released["rip_up_state"];
        assert_eq!(state["tried"], json!([]), "{state}");
        let note = state["tried_note"].as_str().unwrap();
        assert!(note.contains("may be proposed again") && note.contains("R2 moved"), "{note}");
        assert!(actions(&released).contains(&"rip_up_and_reroute".to_string()), "{:?}", actions(&released));
    }
}

/// The answer to a tool call whose handler panicked (review F-PANIC1),
/// for domain tools and meta-tools alike.
fn handler_panicked(name: &str, payload: &(dyn std::any::Any + Send)) -> (CallToolResult, CallStatus, Option<String>) {
    let reason = crate::mcp::panic_guard::describe(payload);
    warn!(tool = %name, panic = %reason, "tool handler panicked; caught at the tool-call boundary");
    (
        CallToolResult::error_kind(
            ToolErrorKind::HandlerPanicked { tool: name.to_string(), reason: reason.clone() },
            format!(
                "Tool '{name}' panicked: {reason}. This is a Konnect bug; the server caught the panic and is still running. Whether '{name}' changed anything before it stopped is unknown: inspect the board, schematic or files it works on (or restore a checkpoint) before retrying."
            ),
        ),
        CallStatus::Error,
        Some("handler_panicked".to_string()),
    )
}

#[cfg(test)]
mod panic_boundary_tests {
    //! Review F-PANIC1: a panicking tool handler answers with an error
    //! naming the tool, and the server keeps answering.
    use super::*;
    use serde_json::json;

    async fn handler() -> McpHandler {
        McpHandler::new(crate::tools::ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap()
    }

    async fn tool_call(h: &McpHandler, id: u64, name: &str, args: Value) -> Value {
        let r = h.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}})).await.expect("a response");
        serde_json::to_value(r).unwrap()
    }

    #[tokio::test]
    async fn a_panicking_tool_is_an_error_naming_it_and_the_server_keeps_answering() {
        let h = handler().await;
        let boom: crate::tools::ToolHandlerFn = Arc::new(|args, _ctx| {
            let deep = args["deep"].as_bool().unwrap_or(false);
            Box::pin(async move {
                tokio::task::yield_now().await;
                if deep {
                    let n: u64 = u64::MAX;
                    let _ = std::hint::black_box(n).checked_add(1).expect("round overflow");
                }
                panic!("boom from the test tool");
            })
        });
        h.ctx.router.insert_for_tests(crate::tools::ToolDef::new("panics_for_tests", "test", json!({"type": "object", "properties": {"deep": {"type": "boolean"}}}), boom)).await;
        for (id, args, needle) in [(1, json!({}), "boom from the test tool"), (2, json!({"deep": true}), "round overflow")] {
            let r = tool_call(&h, id, "panics_for_tests", args).await;
            assert_eq!(r["id"], id);
            assert_eq!(r["result"]["isError"], true, "{r}");
            let body: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(body["error"]["kind"], "handler_panicked", "{body}");
            assert_eq!(body["error"]["tool"], "panics_for_tests");
            let reason = body["error"]["reason"].as_str().unwrap();
            assert!(reason.contains(needle) && reason.contains("handler.rs:"), "{reason}");
            assert!(body["message"].as_str().unwrap().contains("Tool 'panics_for_tests' panicked") && body["message"].as_str().unwrap().contains("still running"), "{body}");
        }
        // The same handler keeps serving other calls.
        let r = tool_call(&h, 3, "engineering_calc", json!({"calculation": "standard_value", "value": 4700.0})).await;
        assert_ne!(r["result"]["isError"], true, "{r}");
        let list = serde_json::to_value(h.handle_message(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"})).await.unwrap()).unwrap();
        assert!(list["result"]["tools"].as_array().is_some_and(|t| !t.is_empty()), "{list}");
    }

    /// Round-1 review Low 5: a panicking meta-tool is caught the same way.
    #[tokio::test]
    async fn a_panicking_meta_tool_is_an_error_and_the_server_keeps_answering() {
        let h = handler().await;
        let r = tool_call(&h, 1, "panics_as_meta_tool_for_tests", json!({})).await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        let body: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["error"]["kind"], "handler_panicked", "{body}");
        assert_eq!(body["error"]["tool"], "panics_as_meta_tool_for_tests");
        assert!(body["error"]["reason"].as_str().unwrap().contains("boom from the meta-tool"), "{body}");
        let r = tool_call(&h, 2, "get_active_toolsets", json!({})).await;
        assert_ne!(r["result"]["isError"], true, "{r}");
    }
}
