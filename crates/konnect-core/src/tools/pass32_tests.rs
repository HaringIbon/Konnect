//! Pass 32 (board-run fixes): the MCP tools through `tools/call` (schema
//! validation and dispatch), on the module's before-routing fixture, and the
//! chained test tie planner → fan-out → routability pre-check.

use crate::tools::ServerConfig;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};


/// The module fixture as a project in `dir`.
pub(crate) fn module(dir: &Path) -> PathBuf {
    let board = dir.join("stm32_nrf_module.kicad_pcb");
    std::fs::write(&board, include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_pcb")).unwrap();
    std::fs::write(board.with_extension("kicad_pro"), include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_pro")).unwrap();
    std::fs::write(board.with_extension("kicad_dru"), include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_dru")).unwrap();
    std::fs::write(dir.join("stm32_nrf_module.intent.json"), include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.intent.json")).unwrap();
    board
}

pub(crate) async fn handler() -> crate::mcp::handler::McpHandler {
    crate::mcp::handler::McpHandler::new(ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap()
}

pub(crate) async fn raw(h: &crate::mcp::handler::McpHandler, id: u64, name: &str, args: Value) -> Value {
    h.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}})).await.expect("a response").result.expect("a tool result")
}

pub(crate) async fn call(h: &crate::mcp::handler::McpHandler, id: u64, name: &str, args: Value) -> Value {
    let result = raw(h, id, name, args).await;
    assert_ne!(result["isError"], true, "{name}: {result}");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// #12 (last bullet): `verbosity: "full"` lists every pad in `pads`, the
/// pads that need action first; `summary` only those. Through the served
/// schema: an unknown verbosity is refused.
#[tokio::test]
async fn fanout_full_verbosity_lists_every_pad_through_the_served_tool() {
    let dir = tempfile::tempdir().unwrap();
    let board = module(dir.path());
    let h = handler().await;
    let base = json!({"board": board, "nets": ["GND", "+3V3"], "dry_run": true, "via_size": 0.6, "via_drill": 0.3});
    let mut full = base.clone();
    full["verbosity"] = json!("full");
    let f = call(&h, 1, "fanout_to_plane", full).await;
    let decisions: u64 = f["decisions"].as_object().unwrap().values().map(|v| v.as_u64().unwrap()).sum();
    let pads = f["pads"].as_array().unwrap();
    assert_eq!(pads.len() as u64, decisions, "every pad has a row: {}", f["decisions"]);
    assert_eq!(f["all_pads"].as_array().unwrap().len() as u64, decisions);
    let need: Vec<&Value> = pads.iter().filter(|p| p["needs_action"] == true).collect();
    assert_eq!(need.len() as u64, f["needs_action"].as_u64().unwrap());
    // Action rows first.
    let first_false = pads.iter().position(|p| p["needs_action"] == false).unwrap_or(pads.len());
    assert!(pads[first_false..].iter().all(|p| p["needs_action"] == false));
    assert!(pads.iter().all(|p| p["decision"].is_string() && p["pad"].is_string()), "{pads:?}");
    let s = call(&h, 2, "fanout_to_plane", base.clone()).await;
    assert_eq!(s["pads"].as_array().unwrap().len() as u64, s["needs_action"].as_u64().unwrap());
    let mut bad = base;
    bad["verbosity"] = json!("everything");
    assert_eq!(raw(&h, 3, "fanout_to_plane", bad).await["isError"], true);
}
