use super::{
    chat::{chat, research_plan, str_field, title, token_count},
    tasks::{Task, start_task},
};
use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/tasks/generate", post(submit))
        .route("/api/tasks", get(list))
        .route("/api/tasks/by-chat", get(by_chat))
        .route("/api/tasks/by-chat/{chat_id}", get(by_chat_path))
        .route("/api/tasks/{id}", get(status))
        .route("/api/tasks/{id}/wait", get(wait))
        .route("/api/tasks/{id}/stream", get(stream))
        .route("/api/tasks/{id}/cancel", post(cancel))
        .route("/api/chat", post(chat))
        .route("/api/chat/stream", post(legacy_stream))
        .route("/api/chat/stop", post(legacy_stop))
        .route("/api/chat/token-count", post(token_count))
        .route("/api/chat/generate-title", post(title))
        .route("/api/chat/generate-research-plan", post(research_plan))
}

async fn submit(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let task = start_task(state, body, true)?;
    let status = if task.cancel.is_cancelled() {
        "cancelled"
    } else {
        "pending"
    };
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"task_id": task.id, "status": status})),
    )
        .into_response())
}

async fn status(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    let task = state
        .tasks
        .find(&id)
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    Ok(Json(task.snapshot()))
}

async fn list(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(json!({"tasks": state.tasks.snapshots()})))
}

fn find_chat_task(state: &AppState, chat_id: &str) -> Value {
    let task = state.tasks.find_chat(chat_id);
    let mut result = task
        .as_ref()
        .map_or_else(|| json!({"status": "none"}), |task| task.snapshot());
    result["found"] = json!(task.is_some());
    result["chat_id"] = json!(chat_id);
    result
}

async fn by_chat(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let chat_id = query
        .get("chat_id")
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ApiError::bad_request("Missing chat_id"))?;
    Ok(Json(find_chat_task(&state, chat_id)))
}

async fn by_chat_path(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
) -> ApiResult {
    Ok(Json(find_chat_task(&state, &chat_id)))
}

async fn cancel(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    state.tasks.cancel_task(&id);
    state.tools.cancel_task(&id);
    Ok(Json(json!({"status": "cancelled", "task_id": id})))
}

async fn wait(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    let task = state
        .tasks
        .find(&id)
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    let deadline = tokio::time::sleep(Duration::from_secs(600));
    tokio::pin!(deadline);
    loop {
        let notified = task.notify.notified();
        let snapshot = task.snapshot();
        // A terminal status alone does not mean the partial output is persisted.
        if snapshot["finalized"] == true {
            let mut result = json!({"status": snapshot["status"]});
            for key in ["result", "error"] {
                if let Some(value) = snapshot.get(key) {
                    result[key] = value.clone();
                }
            }
            return Ok(Json(result));
        }
        tokio::select! {
            _ = notified => {},
            _ = &mut deadline => return Err(ApiError::new(StatusCode::REQUEST_TIMEOUT, "Task timeout")),
            _ = state.shutdown.cancelled() => return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Application shutdown in progress")),
        }
    }
}

async fn stream(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let task = state
        .tasks
        .find(&id)
        .ok_or_else(|| ApiError::not_found("Task not found"))?;
    let offset = headers
        .get("X-Chunk-Offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Ok(task_stream(task, offset, false))
}

struct CancelOnDrop(Option<CancellationToken>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = &self.0 {
            cancel.cancel();
        }
    }
}

fn task_stream(task: Arc<Task>, mut offset: usize, cancel_on_disconnect: bool) -> Response {
    let stream = async_stream::stream! {
        let _cancel_on_drop = CancelOnDrop(cancel_on_disconnect.then(|| task.cancel.clone()));
        loop {
            let notified = task.notify.notified();
            let (chunks, finalized) = {
                let state = task.state.lock().unwrap();
                let chunks = state.chunks.get(offset..).unwrap_or_default().to_vec();
                offset = state.chunks.len();
                (chunks, state.finalized)
            };
            for chunk in chunks {
                yield Ok::<Bytes, Infallible>(Bytes::from(chunk));
            }
            if finalized { break; }
            tokio::select! {
                _ = notified => {},
                _ = tokio::time::sleep(Duration::from_secs(10)) => {
                    yield Ok::<Bytes, Infallible>(Bytes::from_static(b":\n\n"));
                },
            }
        }
    };
    (
        [
            ("content-type", "text/event-stream"),
            ("cache-control", "no-cache"),
            ("x-accel-buffering", "no"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn legacy_stream(
    State(state): State<Arc<AppState>>,
    Json(mut body): Json<Value>,
) -> Result<Response, ApiError> {
    if let Some(id) = body
        .get("stream_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    {
        body["task_id"] = json!(id);
    }
    // Keep chat identity for tool notes and working directories; legacy streams
    // leave message persistence to their caller.
    Ok(task_stream(start_task(state, body, false)?, 0, true))
}

async fn legacy_stop(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let id = str_field(&body, "stream_id");
    state.tasks.cancel_task(id);
    state.tools.cancel_task(id);
    Ok(Json(json!({"status": "stopped"})))
}
