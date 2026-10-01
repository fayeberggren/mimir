use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use axum::{
    Json, Router,
    extract::{Path as RoutePath, Query, State},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/tools/catalog", get(catalog_route))
        .route("/api/tools/packs", get(packs_route))
        .route("/api/tools/reload", post(reload_route))
        .route("/api/tools/approvals", get(approvals_route))
        .route("/api/tools/approvals/{id}/approve", post(approve_route))
        .route("/api/tools/approvals/{id}/deny", post(deny_route))
        .route("/api/tools/file-edits/rollback", post(rollback_route))
}
async fn catalog_route(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult {
    let scope = if let Some(packs) = query
        .get("pack_ids")
        .or_else(|| query.get("enabled_pack_ids"))
    {
        json!({"enabledPackIds":packs.split(',').filter(|s|!s.is_empty()).collect::<Vec<_>>()})
    } else {
        json!({})
    };
    Ok(Json(
        state.tools.catalog(
            query.get("query").map(String::as_str).unwrap_or(""),
            &scope,
            query
                .get("limit")
                .and_then(|s| s.parse().ok())
                .unwrap_or(10),
        ),
    ))
}
async fn packs_route(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(state.tools.packs()))
}
async fn reload_route(State(state): State<Arc<AppState>>) -> ApiResult {
    state.mcp.initialize().await?;
    state.tools.reload().await?;
    Ok(Json(state.tools.packs()))
}
async fn approvals_route(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult {
    Ok(Json(
        json!({"approvals":state.tools.list_approvals(query.get("task_id").map(String::as_str).unwrap_or(""))}),
    ))
}
async fn approve_route(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    body: Option<Json<Value>>,
) -> ApiResult {
    Ok(Json(
        state
            .tools
            .resolve_approval(
                &id,
                true,
                body.as_ref().and_then(|v| v["note"].as_str()).unwrap_or(""),
            )
            .map_err(|e| ApiError::not_found(e.to_string()))?,
    ))
}
async fn deny_route(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    body: Option<Json<Value>>,
) -> ApiResult {
    Ok(Json(
        state
            .tools
            .resolve_approval(
                &id,
                false,
                body.as_ref().and_then(|v| v["note"].as_str()).unwrap_or(""),
            )
            .map_err(|e| ApiError::not_found(e.to_string()))?,
    ))
}
async fn rollback_route(State(state): State<Arc<AppState>>, Json(args): Json<Value>) -> ApiResult {
    Ok(Json(
        state
            .tools
            .files
            .rollback(&args)
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
    ))
}
