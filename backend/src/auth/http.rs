use super::extract_session_token;
use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use anyhow::Result;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use zeroize::Zeroizing;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/auth", get(status))
        .route("/api/auth/setup", post(setup))
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/validate", get(validate))
        .route("/api/auth/reauth", post(reauth))
}

async fn status(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(
        json!({"setup":state.auth.is_setup(),"kdf":state.auth.kdf_metadata()}),
    ))
}

fn password(body: &Value) -> Result<Zeroizing<String>, ApiError> {
    let value = body
        .get("password")
        .and_then(Value::as_str)
        .filter(|password| !password.is_empty())
        .ok_or_else(|| ApiError::bad_request("Password is required"))?;
    Ok(Zeroizing::new(value.to_owned()))
}

async fn setup(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let password = password(&body)?;
    tokio::task::spawn_blocking(move || {
        if state.auth.is_setup() {
            return Err(ApiError::new(StatusCode::CONFLICT, "Password already set"));
        }
        state.auth.setup_password(&password)?;
        Ok(Json(json!({"success":true,"kdf":state.auth.kdf_metadata(),"sessionToken":state.auth.create_session()?})))
    }).await.map_err(|error| ApiError::internal(error.to_string()))?
}

async fn login(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let password = password(&body)?;
    tokio::task::spawn_blocking(move || {
        let limit = state.config.get_i64("panelLoginRateLimitPerMinute");
        let token = state.chats.login(&password, limit)?;
        Ok(Json(
            json!({"success":true,"kdf":state.auth.kdf_metadata(),"sessionToken":token}),
        ))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> ApiResult {
    let header_token = extract_session_token(&headers);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let token = if header_token.is_empty() {
        query
            .get("token")
            .map(String::as_str)
            .or_else(|| body.get("sessionToken").and_then(Value::as_str))
            .unwrap_or("")
    } else {
        &header_token
    };
    state.auth.logout(token);
    Ok(Json(json!({"success":true})))
}

async fn validate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let header_token = extract_session_token(&headers);
    let token = if header_token.is_empty() {
        query.get("token").map(String::as_str).unwrap_or("")
    } else {
        &header_token
    };
    if !state.auth.validate_session(token) {
        return Err(ApiError::unauthorized("Invalid session"));
    }
    Ok(Json(json!({"valid":true})))
}

async fn reauth(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult {
    let session = state.auth.require_session(&headers)?;
    let password = password(&body)?;
    tokio::task::spawn_blocking(move || {
        let limit = state.config.get_i64("panelLoginRateLimitPerMinute");
        let token = state.chats.reauth(&password, &session, limit)?;
        Ok(Json(json!({"success":true,"reauthToken":token})))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}
