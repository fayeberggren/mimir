use super::protocol::{CLIENT_CAPABILITIES, PROTOCOL_VERSION, VERSION_META, decode_header};
use crate::AppState;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::Arc;

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.into()}})
}
fn complete(id: Value, mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":{"name":"Mimir MCP","version":env!("CARGO_PKG_VERSION")}});
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/mcp", post(inbound).get(unsupported).delete(unsupported))
        .route("/api/mcp/tools", get(tools))
        .route("/api/mcp/reload", post(reload))
}
async fn tools(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({"tools":state.mcp.list_tools().await}))
}
async fn reload(State(state): State<Arc<AppState>>) -> crate::http::ApiResult {
    state.mcp.initialize().await?;
    state.tools.initialize().await?;
    Ok(Json(
        json!({"liveClients":state.mcp.clients.read().await.len(),"tools":state.mcp.list_tools().await,"packs":state.tools.packs()["packs"]}),
    ))
}
async fn unsupported() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [("Allow", "POST")]).into_response()
}
async fn inbound(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(rpc_error(Value::Null, -32700, "Parse error")),
            )
                .into_response();
        }
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let error = |code, message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(rpc_error(id.clone(), code, message)),
        )
            .into_response()
    };
    if !request.is_object() || request["jsonrpc"] != "2.0" || request["method"].as_str().is_none() {
        return error(-32600, "Invalid JSON-RPC request");
    }
    let method = request["method"].as_str().unwrap();
    let params = &request["params"];
    if params["_meta"][VERSION_META] != PROTOCOL_VERSION {
        return error(-32022, "Unsupported protocol version");
    }
    if !params["_meta"][CLIENT_CAPABILITIES].is_object() {
        return error(-32602, "Client capabilities are required");
    }
    if headers
        .get("MCP-Protocol-Version")
        .and_then(|v| v.to_str().ok())
        != Some(PROTOCOL_VERSION)
        || headers.get("Mcp-Method").and_then(|v| v.to_str().ok()) != Some(method)
    {
        return error(-32020, "MCP routing headers do not match request");
    }
    if matches!(method, "tools/call" | "resources/read" | "prompts/get") {
        let key = if method == "resources/read" {
            "uri"
        } else {
            "name"
        };
        let name = headers
            .get("Mcp-Name")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| decode_header(v).ok());
        if name.as_deref() != params[key].as_str() || name.as_deref() == Some("") {
            return error(-32020, "Mcp-Name header does not match request");
        }
    }
    if request.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match method {
        "server/discover" => {
            json!({"supportedVersions":[PROTOCOL_VERSION],"capabilities":{"tools":{}},"instructions":"Use get_config to inspect settings and set_config to update them.","ttlMs":3600000,"cacheScope":"public"})
        }
        "tools/list" => json!({"tools":[
            {"name":"get_config","description":"Read Mimir settings.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
            {"name":"set_config","description":"Update provided Mimir settings.","inputSchema":{"type":"object","properties":{
                "defaultModel":{"type":"string"},"temperature":{"type":"number"},"systemPrompt":{"type":"string"},"fallbackMaxOutputTokens":{"type":"integer"},"chatResponseMode":{"type":"string","enum":["fast","live"]}},"additionalProperties":false}}
        ],"ttlMs":3600000,"cacheScope":"public"}),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let args = &params["arguments"];
            if !args.is_object() {
                return error(-32602, "Tool arguments must be an object");
            }
            let output = match name {
                "get_config" => Ok(state.config.snapshot()),
                "set_config" => {
                    if args.as_object().unwrap().keys().any(|k| {
                        ![
                            "defaultModel",
                            "temperature",
                            "systemPrompt",
                            "fallbackMaxOutputTokens",
                            "chatResponseMode",
                        ]
                        .contains(&k.as_str())
                    }) {
                        return error(-32602, "Unsupported configuration field");
                    }
                    state.config.update(args.clone())
                }
                _ => return Json(rpc_error(id, -32602, "Unknown tool")).into_response(),
            };
            match output {
                Ok(value) => {
                    json!({"content":[{"type":"text","text":serde_json::to_string_pretty(&value).unwrap()}],"isError":false})
                }
                Err(error) => {
                    json!({"content":[{"type":"text","text":error.to_string()}],"isError":true})
                }
            }
        }
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(rpc_error(id, -32601, "Method not found")),
            )
                .into_response();
        }
    };
    Json(complete(id, result)).into_response()
}
