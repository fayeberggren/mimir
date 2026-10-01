use super::{assets::frontend, security::security};
use crate::{
    AppState,
    auth::extract_session_token,
    http::{ApiError, ApiResult},
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};

async fn settings(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(state.config.snapshot())
}
async fn update_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(patch): Json<Value>,
) -> ApiResult {
    if patch
        .get("panelLoginRateLimitPerMinute")
        .is_some_and(|v| v != &state.config.get("panelLoginRateLimitPerMinute"))
    {
        let session = extract_session_token(&headers);
        let token = headers
            .get("X-Panel-Reauth-Token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !state.auth.consume_reauth(&session, token) {
            return Err(ApiError::unauthorized(
                "Fresh panel password reauthentication required",
            ));
        }
    }
    state
        .config
        .update(patch)
        .map(Json)
        .map_err(|e| ApiError::bad_request(e.to_string()))
}
async fn app_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let router = state.inference.server_status().await;
    Json(
        json!({"running":true,"pid":std::process::id(),"shutdownRequested":state.shutdown.is_cancelled(),"restartPending":state.restart.load(Ordering::Relaxed),"restartSupported":true,"routerRunning":router["running"],"routerReady":router["ready"],"routerBackend":router["backend"],"routerLoadedModels":router["loaded_models"],"buildRunning":state.builder.is_running().await}),
    )
}
async fn stop(State(state): State<Arc<AppState>>) -> ApiResult {
    stop_or_restart(state, false).await
}
async fn restart(State(state): State<Arc<AppState>>) -> ApiResult {
    stop_or_restart(state, true).await
}
async fn stop_or_restart(state: Arc<AppState>, restart: bool) -> ApiResult {
    if state.builder.is_running().await {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "Cannot stop or restart while a backend build is running",
        ));
    }
    if restart {
        state.restart.store(true, Ordering::Relaxed);
    }
    // The owned server shutdown future supplies the response grace interval.
    state.shutdown.cancel();
    Ok(Json(
        json!({"success":true,"action":if restart {"restart"}else{"stop"},"shutdownRequested":true,"restartPending":restart,"pid":std::process::id()}),
    ))
}
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .merge(crate::auth::routes())
        .merge(crate::chats::routes())
        .merge(crate::inference::routes())
        .merge(crate::generation::routes())
        .merge(crate::tools::routes())
        .merge(crate::models::routes())
        .merge(crate::backend_builder::routes())
        .merge(crate::mcp::routes())
        .route("/health", get(|| async { Json(json!({"status":"ok"})) }))
        .route("/api/config/settings", get(settings).put(update_settings))
        .route("/api/app/backend/status", get(app_status))
        .route("/api/app/backend/stop", post(stop))
        .route("/api/app/backend/restart", post(restart))
        .fallback(frontend)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), security))
        .with_state(state)
}
