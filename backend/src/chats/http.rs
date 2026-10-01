use super::graph::validate_graph;
use crate::mcp::migration::migrate_scope;
use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    routing::get,
};
use serde_json::{Value, json};
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/chats", get(get_chats).put(put_chats))
        .route(
            "/api/chats/{id}",
            get(get_chat).put(put_chat).delete(delete_chat),
        )
}

async fn get_chats(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    state.auth.require_session(&headers)?;
    let servers = state.mcp.server_ids().await;
    tokio::task::spawn_blocking(move || {
        let mut root = state.chats.load_summaries()?;
        migrate_chat_selections(&mut root, &servers);
        Ok(Json(root))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

async fn put_chats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> ApiResult {
    state.auth.require_session(&headers)?;
    if !body.is_object() {
        return Err(ApiError::bad_request("Chat summaries must be an object"));
    }
    let servers = state.mcp.server_ids().await;
    migrate_chat_selections(&mut body, &servers);
    tokio::task::spawn_blocking(move || {
        state
            .chats
            .save_summaries_merged(&body)
            .map(Json)
            .map_err(ApiError::from)
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

async fn get_chat(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    state.auth.require_session(&headers)?;
    let servers = state.mcp.server_ids().await;
    tokio::task::spawn_blocking(move || {
        let mut chat = state
            .chats
            .load_chat(&id)?
            .ok_or_else(|| ApiError::not_found("Chat not found"))?;
        migrate_chat_selections(&mut chat, &servers);
        Ok(Json(chat))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

async fn put_chat(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mut body): Json<Value>,
) -> ApiResult {
    state.auth.require_session(&headers)?;
    if !body.is_object() {
        return Err(ApiError::bad_request("Chat payload must be an object"));
    }
    validate_graph(&body).map_err(|error| ApiError::bad_request(error.to_string()))?;
    body["id"] = json!(id);
    let servers = state.mcp.server_ids().await;
    migrate_chat_selections(&mut body, &servers);
    tokio::task::spawn_blocking(move || {
        state
            .chats
            .save_chat_merged(&body)
            .map(Json)
            .map_err(ApiError::from)
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

async fn delete_chat(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    state.auth.require_session(&headers)?;
    tokio::task::spawn_blocking(move || {
        if !state.chats.delete_chat(&id)? {
            return Err(ApiError::not_found("Chat not found"));
        }
        Ok(Json(json!({"success":true})))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

fn migrate_chat_selections(value: &mut Value, servers: &[String]) {
    if let Some(chats) = value.get_mut("chats").and_then(Value::as_array_mut) {
        for chat in chats {
            migrate_chat_selections(chat, servers);
        }
    }
    if let Some(scope) = value.get("toolScope") {
        let (scope, warnings) = migrate_scope(scope, servers);
        value["toolScope"] = scope;
        if !warnings.is_empty() {
            value["toolScopeMigrationWarnings"] = json!(warnings);
        }
    }
}
