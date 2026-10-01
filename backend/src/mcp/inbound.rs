use super::{
    builtin::BuiltinTools,
    protocol,
    transport::{BoundedIo, MAX_MESSAGE_BYTES},
};
use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use anyhow::Result;
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use rmcp::{
    RoleServer, ServiceExt,
    model::{CallToolRequestParams, InputResponses, JsonObject},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub fn routes(state: Arc<AppState>) -> Router<Arc<AppState>> {
    let builtin = state.mcp.builtin.clone();
    let host = state.config.get_string("host");
    let service = StreamableHttpService::new(
        move || Ok(builtin.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_stateless_protocol_metadata_required(true)
            .with_allowed_hosts(["localhost".into(), "127.0.0.1".into(), "[::1]".into(), host])
            .with_allowed_origins(state.frontend_origins.clone())
            .with_max_request_body_bytes(MAX_MESSAGE_BYTES)
            .with_cancellation_token(state.shutdown.child_token()),
    );
    Router::new()
        .nest_service("/mcp", service)
        .route("/api/mcp/servers", get(servers))
        .route("/api/mcp/reload", post(reload))
        .route("/api/mcp/config", get(config).put(update_config))
        .route("/api/mcp/call", post(call))
        .merge(super::session::routes())
}

async fn servers(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(state.mcp.server_info().await)
}

async fn reload(State(state): State<Arc<AppState>>) -> ApiResult {
    state.mcp.initialize().await?;
    Ok(Json(state.mcp.server_info().await))
}

async fn config(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(state.mcp.config().await?))
}

async fn update_config(State(state): State<Arc<AppState>>, Json(value): Json<Value>) -> ApiResult {
    protocol::validate_config(&value).map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(Json(state.mcp.update_config(value).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApplicationCall {
    server: String,
    name: String,
    arguments: Option<JsonObject>,
    input_responses: Option<InputResponses>,
    request_state: Option<String>,
}

async fn call(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ApplicationCall>,
) -> ApiResult {
    if request.server.is_empty() || request.name.is_empty() {
        return Err(ApiError::bad_request(
            "MCP server and tool name are required",
        ));
    }
    let mut params = CallToolRequestParams::new(request.name);
    params.arguments = request.arguments;
    params.input_responses = request.input_responses;
    params.request_state = request.request_state;
    let cancel = state.shutdown.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let result = state
        .mcp
        .call_once(&request.server, params, &cancel)
        .await?;
    Ok(Json(protocol::response_value(result)?))
}

pub async fn serve_stdio(builtin: Arc<BuiltinTools>, shutdown: CancellationToken) -> Result<()> {
    let transport = BoundedIo::<RoleServer, _, _>::new(tokio::io::stdin(), tokio::io::stdout());
    let service = builtin.serve_with_ct(transport, shutdown).await?;
    service.waiting().await?;
    Ok(())
}
