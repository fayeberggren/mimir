use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/mcp/approvals", get(list))
        .route("/api/mcp/approvals/{id}/approve", post(approve))
        .route("/api/mcp/approvals/{id}/deny", post(deny))
}

async fn list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult {
    Ok(Json(
        json!({"approvals":state.mcp.list_approvals(query.get("task_id").map(String::as_str).unwrap_or(""))}),
    ))
}

async fn approve(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult {
    resolve(&state, &id, true, body)
}

async fn deny(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult {
    resolve(&state, &id, false, body)
}

fn resolve(state: &AppState, id: &str, approved: bool, body: Option<Json<Value>>) -> ApiResult {
    let body = body.map(|body| body.0).unwrap_or_else(|| json!({}));
    state
        .mcp
        .resolve_approval(
            id,
            approved,
            body["note"].as_str().unwrap_or(""),
            body.get("content").cloned(),
        )
        .map(Json)
        .map_err(|error| {
            if error.to_string() == "MCP elicitation not found" {
                ApiError::not_found(error.to_string())
            } else {
                ApiError::bad_request(error.to_string())
            }
        })
}
