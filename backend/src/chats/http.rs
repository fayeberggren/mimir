use super::graph::validate_graph;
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
    tokio::task::spawn_blocking(move || {
        state
            .chats
            .load_summaries()
            .map(Json)
            .map_err(ApiError::from)
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

async fn put_chats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult {
    state.auth.require_session(&headers)?;
    if !body.is_object() {
        return Err(ApiError::bad_request("Chat summaries must be an object"));
    }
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
    tokio::task::spawn_blocking(move || {
        state
            .chats
            .load_chat(&id)?
            .map(Json)
            .ok_or_else(|| ApiError::not_found("Chat not found"))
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
