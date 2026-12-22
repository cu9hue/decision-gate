use crate::db::models::DgateError;
use crate::db::now_ms;
use crate::gate::{AskDecisionRequest, DecisionGate};
use crate::taste::resolve_effective_rules;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    pub fn ok(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<Value>, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

pub fn mcp_tools_schema() -> Value {
    json!({
        "tools": [
            {
                "name": "ask_decision",
                "description": "Route an agent decision through the fail-closed risk gate and grounded lookup (bloom settled decisions, Taste Store, second-brain) before interrupting the human operator.",
                "inputSchema": {
                    "type": "object",
                    "required": ["question", "reversible", "blast_radius", "external_visibility"],
                    "properties": {
                        "question": { "type": "string" },
                        "reversible": { "type": "boolean" },
                        "blast_radius": { "type": "string", "enum": ["local", "branch", "shared", "production"] },
                        "external_visibility": { "type": "boolean" },
                        "project_key": { "type": "string" },
                        "bloom_issue_key": { "type": "string" },
                        "apo_agent_id": { "type": "string" },
                        "apo_thread_id": { "type": "string" },
                        "session_id": { "type": "string" },
                        "requested_tier": { "type": "integer", "minimum": 0, "maximum": 2 },
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id", "label"],
                                "properties": {
                                    "id": { "type": "string" },
                                    "label": { "type": "string" },
                                    "description": { "type": "string" }
                                }
                            }
                        },
                        "recommended_option": { "type": "string" },
                        "context_summary": { "type": "string" },
                        "consecutive_failures": { "type": "integer", "minimum": 0 },
                        "client_req_id": { "type": "string" }
                    }
                }
            },
            {
                "name": "wait_decision",
                "description": "Long-poll until a pending Tier-2 decision is resolved or timeout_secs elapses (max 300s). Useful when running without APO async wakeups.",
                "inputSchema": {
                    "type": "object",
                    "required": ["decision_id"],
                    "properties": {
                        "decision_id": { "type": "string" },
                        "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 300, "default": 60 }
                    }
                }
            },
            {
                "name": "get_decision",
                "description": "Fetch the latest state and resolution of a decision card by decision_id.",
                "inputSchema": {
                    "type": "object",
                    "required": ["decision_id"],
                    "properties": {
                        "decision_id": { "type": "string" }
                    }
                }
            },
            {
                "name": "report_checkpoint",
                "description": "Log a reversible Tier-1 checkpoint that the agent proceeded with so the operator can optionally override or revert asynchronously.",
                "inputSchema": {
                    "type": "object",
                    "required": ["question", "chosen_action", "reversible"],
                    "properties": {
                        "question": { "type": "string" },
                        "chosen_action": { "type": "string" },
                        "reversible": { "type": "boolean" },
                        "project_key": { "type": "string" },
                        "bloom_issue_key": { "type": "string" },
                        "apo_agent_id": { "type": "string" },
                        "session_id": { "type": "string" },
                        "context_summary": { "type": "string" },
                        "client_req_id": { "type": "string" }
                    }
                }
            },
            {
                "name": "query_taste",
                "description": "List active quote-grounded operator preferences resolved in session > context > user precedence.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "project_key": { "type": "string" },
                        "session_id": { "type": "string" }
                    }
                }
            }
        ]
    })
}

pub async fn handle_mcp_rpc(gate: Arc<DecisionGate>, req: JsonRpcRequest) -> JsonRpcResponse {
    if req.jsonrpc != "2.0" {
        return JsonRpcResponse::err(req.id, -32600, "invalid jsonrpc version", None);
    }

    match req.method.as_str() {
        "initialize" => {
            let negotiated = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26"))
                .unwrap_or("2024-11-05");
            JsonRpcResponse::ok(
                req.id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "dgate",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
        }
        "notifications/initialized" | "notifications/cancelled" | "ping" => {
            JsonRpcResponse::ok(req.id, json!({}))
        }
        "tools/list" => JsonRpcResponse::ok(req.id, mcp_tools_schema()),
        "tools/call" => handle_tool_call(gate, req.id, req.params).await,
        other => JsonRpcResponse::err(req.id, -32601, format!("method not found: {}", other), None),
    }
}

async fn handle_tool_call(
    gate: Arc<DecisionGate>,
    id: Option<Value>,
    params: Value,
) -> JsonRpcResponse {
    let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
        return JsonRpcResponse::err(id, -32602, "missing tool name", None);
    };
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

    let res: Result<Value, DgateError> = match tool_name {
        "ask_decision" => match serde_json::from_value::<AskDecisionRequest>(args) {
            Ok(ask_req) => gate
                .ask_decision(ask_req)
                .await
                .and_then(|r| serde_json::to_value(r).map_err(DgateError::from)),
            Err(e) => Err(DgateError::BadRequest(format!("invalid ask_decision args: {}", e))),
        },
        "wait_decision" => {
            let Some(dec_id) = args.get("decision_id").and_then(|v| v.as_str()) else {
                return tool_error(id, "missing decision_id");
            };
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(60);
            gate.wait_decision(dec_id, timeout_secs)
                .await
                .and_then(|r| serde_json::to_value(r).map_err(DgateError::from))
        }
        "get_decision" => {
            let Some(dec_id) = args.get("decision_id").and_then(|v| v.as_str()) else {
                return tool_error(id, "missing decision_id");
            };
            match gate.db.get_decision(dec_id) {
                Ok(Some(dec)) => serde_json::to_value(dec).map_err(DgateError::from),
                Ok(None) => Err(DgateError::NotFound(format!("decision {} not found", dec_id))),
                Err(e) => Err(e),
            }
        }
        "report_checkpoint" => {
            let question = args
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let chosen = args
                .get("chosen_action")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let reversible = args
                .get("reversible")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let ask_req = AskDecisionRequest {
                question,
                reversible,
                blast_radius: "branch".to_string(),
                external_visibility: false,
                project_key: args.get("project_key").and_then(|v| v.as_str()).map(String::from),
                bloom_issue_key: args.get("bloom_issue_key").and_then(|v| v.as_str()).map(String::from),
                apo_agent_id: args.get("apo_agent_id").and_then(|v| v.as_str()).map(String::from),
                apo_thread_id: None,
                session_id: args.get("session_id").and_then(|v| v.as_str()).map(String::from),
                requested_tier: Some(1),
                options: vec![],
                recommended_option: chosen,
                context_summary: args.get("context_summary").and_then(|v| v.as_str()).map(String::from),
                consecutive_failures: 0,
                client_req_id: args.get("client_req_id").and_then(|v| v.as_str()).map(String::from),
            };
            gate.ask_decision(ask_req)
                .await
                .and_then(|r| serde_json::to_value(r).map_err(DgateError::from))
        }
        "query_taste" => {
            let project_key = args.get("project_key").and_then(|v| v.as_str());
            let session_id = args.get("session_id").and_then(|v| v.as_str());
            match (gate.db.list_taste_rules(false), gate.db.action_seq()) {
                (Ok(all), Ok(seq)) => {
                    let resolved = resolve_effective_rules(
                        &all,
                        project_key,
                        session_id,
                        seq,
                        now_ms(),
                        &gate.config.taste.decay,
                        true,
                    );
                    serde_json::to_value(json!({ "rules": resolved })).map_err(DgateError::from)
                }
                (Err(e), _) | (_, Err(e)) => Err(e),
            }
        }
        other => Err(DgateError::BadRequest(format!("unknown tool: {}", other))),
    };

    match res {
        Ok(val) => {
            let text = serde_json::to_string_pretty(&val).unwrap_or_default();
            JsonRpcResponse::ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": val
                }),
            )
        }
        Err(err) => tool_error(id, &err.to_string()),
    }
}

fn tool_error(id: Option<Value>, message: &str) -> JsonRpcResponse {
    JsonRpcResponse::ok(
        id,
        json!({
            "isError": true,
            "content": [{ "type": "text", "text": message }]
        }),
    )
}
