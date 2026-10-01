use super::{BACKENDS, protocol::raw_model_id};
use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use anyhow::Context;
use axum::{
    Json, Router,
    extract::{Path as RoutePath, State},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/models", get(list_models).delete(delete_model))
        .route("/api/lmstudio/models", get(list_lmstudio_models))
        .route(
            "/api/llamacpp/backend",
            get(backend_status).post(switch_backend),
        )
        .route(
            "/api/llamacpp/backend/{backend}",
            axum::routing::delete(delete_backend),
        )
        .route("/api/llamacpp/backend/dismiss", post(dismiss_backend))
        .route("/api/llamacpp/reload-model", post(reload_model))
        .route("/api/llamacpp/pool/status", get(pool_status))
        .route("/api/llamacpp/models/load", post(load_model))
        .route("/api/llamacpp/models/unload", post(unload_model))
}

async fn list_models(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(state.inference.models().await?))
}
async fn list_lmstudio_models(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(state.inference.lmstudio_models().await?))
}
async fn pool_status(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(state.inference.server_status().await))
}

async fn backend_status(State(state): State<Arc<AppState>>) -> ApiResult {
    let available = state.inference.available_backends();
    let configured = state.config.get_string("llamacppBackend");
    let status = state.inference.server_status().await;
    let hardware = hardware_backends();
    let dismissed = state.config.get_bool("backendSuggestionDismissed");
    let has_vendor = available
        .iter()
        .any(|backend| matches!(backend.as_str(), "cuda" | "rocm"));
    let suggest: Vec<_> = hardware
        .iter()
        .filter(|backend| {
            !dismissed
                && !available.contains(backend)
                && !(backend.as_str() == "vulkan" && has_vendor)
        })
        .cloned()
        .collect();
    let mut prereqs = serde_json::Map::new();
    for backend in ["cuda", "rocm", "vulkan"] {
        if let Some(error) = crate::backend_builder::prerequisite_error(backend).await {
            prereqs.insert(backend.to_owned(), json!(error));
        }
    }
    Ok(Json(
        json!({"active":status["backend"],"setting":configured,"dismissed":dismissed,
        "modelReady":status["ready"],"tag":state.config.get("llamacppTag"),"all":BACKENDS,
        "available":available,"settingValid":configured=="auto" || available.contains(&configured),
        "hardware":hardware,"suggest":suggest,"prereqs":prereqs}),
    ))
}

async fn switch_backend(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let backend = body["backend"].as_str().unwrap_or("auto");
    if backend != "auto" && !BACKENDS.contains(&backend) {
        return Err(ApiError::bad_request(
            "backend must be auto|cpu|cuda|rocm|vulkan",
        ));
    }
    if backend != "auto"
        && !state
            .inference
            .available_backends()
            .iter()
            .any(|available| available == backend)
    {
        return Err(ApiError::not_found("Requested backend is not installed"));
    }
    state.config.update(json!({"llamacppBackend":backend}))?;
    let result = state.inference.restart().await;
    Ok(Json(match result {
        Ok(()) => json!({"success":true,"active":state.inference.active_backend_preference()}),
        Err(error) => {
            json!({"success":false,"active":state.inference.active_backend_preference(),"error":error.to_string()})
        }
    }))
}

async fn delete_backend(
    State(state): State<Arc<AppState>>,
    RoutePath(backend): RoutePath<String>,
) -> ApiResult {
    if !BACKENDS.contains(&backend.as_str()) {
        return Err(ApiError::bad_request(
            "backend must be cpu|cuda|rocm|vulkan",
        ));
    }
    let build = state.builder.status().await;
    if build["running"].as_bool() == Some(true) && build["backend"].as_str() == Some(&backend) {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "Cannot remove a backend while it is building",
        ));
    }
    let directory = state.paths.libs_dir.join(&backend);
    if !directory.is_dir() {
        return Err(ApiError::not_found("Backend runtime not found"));
    }
    let _runtime_install = state.inference.prepare_backend_install(&backend).await?;
    tokio::fs::remove_dir_all(directory).await?;
    if state.config.get_string("llamacppBackend") == backend {
        state.config.update(json!({"llamacppBackend":"auto"}))?;
    }
    Ok(Json(
        json!({"success":true,"removed":[format!("{backend}/llama-server")],"active":state.inference.active_backend_preference()}),
    ))
}

async fn dismiss_backend(State(state): State<Arc<AppState>>) -> ApiResult {
    state
        .config
        .update(json!({"backendSuggestionDismissed":true}))?;
    Ok(Json(json!({"ok":true})))
}

async fn reload_model(State(state): State<Arc<AppState>>) -> ApiResult {
    state.config.reload()?;
    state.inference.restart().await?;
    let status = state.inference.server_status().await;
    Ok(Json(
        json!({"success":true,"modelId":status["loaded_model_ids"][0].as_str().unwrap_or(""),
        "backend":status["backend"],"ready":status["ready"],"deferred":!status["ready"].as_bool().unwrap_or(false)}),
    ))
}

async fn load_model(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let model = body["model"]
        .as_str()
        .filter(|model| !model.is_empty())
        .ok_or_else(|| ApiError::bad_request("Missing model"))?;
    state.inference.load_model(model).await?;
    Ok(Json(json!({"success":true})))
}

async fn unload_model(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let model = body["model"]
        .as_str()
        .filter(|model| !model.is_empty())
        .ok_or_else(|| ApiError::bad_request("Missing model"))?;
    state.inference.unload_model(model).await?;
    Ok(Json(json!({"success":true})))
}

async fn delete_model(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let model = body["model_id"]
        .as_str()
        .or_else(|| body["model"].as_str())
        .ok_or_else(|| ApiError::bad_request("Missing model_id"))?;
    if !model.starts_with("llamacpp::") {
        return Err(ApiError::bad_request(
            "Only local llama.cpp models can be deleted",
        ));
    }
    if state.models.is_busy(model) {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "Cannot delete a model while its files are downloading",
        ));
    }
    let local = state.inference.local_models().await?;
    let entry = local
        .iter()
        .find(|entry| entry.id == raw_model_id(model))
        .ok_or_else(|| ApiError::not_found("Model not found"))?;
    let root = fs::canonicalize(&state.paths.models_dir)?;
    let target = if entry.path.parent() == Some(root.as_path()) {
        entry.path.clone()
    } else {
        let parent = entry.path.parent().context("Model has no directory")?;
        let same_directory = local
            .iter()
            .filter(|candidate| candidate.path.starts_with(parent))
            .count();
        if same_directory == 1 {
            entry
                .path
                .parent()
                .context("Model has no directory")?
                .to_owned()
        } else {
            entry.path.clone()
        }
    };
    let target = fs::canonicalize(&target)?;
    if target == root || !target.starts_with(&root) {
        return Err(ApiError::bad_request(
            "Model path is outside the models directory",
        ));
    }
    let files = entry
        .files
        .iter()
        .map(fs::canonicalize)
        .collect::<std::io::Result<Vec<_>>>()?;
    if files.iter().any(|path| !path.starts_with(&root)) {
        return Err(ApiError::bad_request(
            "Model shard is outside the models directory",
        ));
    }
    let _model_change = state.inference.prepare_model_change().await?;
    if target.is_dir() {
        tokio::fs::remove_dir_all(&target).await?;
    } else {
        for path in files {
            tokio::fs::remove_file(path).await?;
        }
    }
    Ok(Json(json!({"status":"deleted","path":target})))
}

fn hardware_backends() -> Vec<String> {
    let mut backends = Vec::new();
    #[cfg(target_os = "linux")]
    {
        if Path::new("/dev/nvidiactl").exists() {
            backends.push("cuda".into());
        }
        if Path::new("/dev/kfd").exists() {
            backends.push("rocm".into());
        }
        if Path::new("/dev/dri").is_dir() {
            backends.push("vulkan".into());
        }
    }
    backends
}
