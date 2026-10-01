use super::{LLAMA_VERSION, is_official_version, prerequisite_error, valid_backend};
use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use axum::{
    Json, Router,
    extract::{Query, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt},
};

#[derive(Deserialize)]
struct BuildRequest {
    backend: String,
    tag: Option<String>,
}

async fn start_build(
    State(state): State<Arc<AppState>>,
    request: std::result::Result<Json<BuildRequest>, JsonRejection>,
) -> ApiResult {
    let Json(request) = request.map_err(|error| ApiError::bad_request(error.body_text()))?;
    if !valid_backend(&request.backend) {
        return Err(ApiError::bad_request(
            "Backend must be cpu, cuda, rocm, or vulkan",
        ));
    }
    let tag = request
        .tag
        .filter(|tag| !tag.is_empty())
        .unwrap_or_else(|| state.config.get_string("llamacppTag"));
    let tag = if tag.is_empty() {
        LLAMA_VERSION.to_owned()
    } else {
        tag
    };
    if !is_official_version(&tag) {
        return Err(ApiError::bad_request(
            "llama.cpp tag must be an official release such as v0.5.0",
        ));
    }
    if let Some(error) = prerequisite_error(&request.backend).await {
        return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, error));
    }
    state
        .builder
        .start(Arc::clone(&state), request.backend, tag)
        .await
}

async fn build_status(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(state.builder.status().await))
}

async fn build_log(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let mut value = state.builder.status().await;
    value["lines"] = json!([]);
    value["chunk"] = json!("");
    value["nextOffset"] = json!(0);
    value["reset"] = json!(false);
    value["percent"] = value["stagePercent"].clone();
    let path = value["logPath"].as_str().unwrap_or("");
    if path.is_empty() {
        return Ok(Json(value));
    }
    let mut file = match fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Json(value)),
        Err(error) => return Err(error.into()),
    };
    let size = file.metadata().await?.len();
    let offset = query
        .get("offset")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let reset = offset > size;
    let start = if reset { 0 } else { offset };
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let mut chunk = Vec::new();
    file.take(1024 * 1024).read_to_end(&mut chunk).await?;
    let next_offset = start + chunk.len() as u64;
    let chunk = String::from_utf8_lossy(&chunk).into_owned();
    let line_count = query
        .get("lines")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(80)
        .clamp(1, 500);
    let tail_start = size.saturating_sub(256 * 1024);
    let mut tail_file = fs::File::open(path).await?;
    tail_file.seek(std::io::SeekFrom::Start(tail_start)).await?;
    let mut tail = Vec::new();
    tail_file.take(256 * 1024).read_to_end(&mut tail).await?;
    let tail = String::from_utf8_lossy(&tail);
    let lines = tail
        .lines()
        .rev()
        .take(line_count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>();
    value["lines"] = json!(lines);
    value["chunk"] = json!(chunk);
    value["nextOffset"] = json!(next_offset);
    value["reset"] = json!(reset);
    Ok(Json(value))
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/llamacpp/build", post(start_build))
        .route("/api/llamacpp/build/status", get(build_status))
        .route("/api/llamacpp/build/log", get(build_log))
}
