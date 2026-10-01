use super::*;

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct DownloadRequest {
    pub(super) model_id: String,
    pub(super) directory_name: String,
    pub(super) gguf_path: String,
    pub(super) mmproj_path: String,
    pub(super) tokenizer_path: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct TokenizerRequest {
    pub(super) model_id: String,
    pub(super) directory_name: String,
    pub(super) base_model: String,
}

#[derive(Deserialize)]
pub(super) struct CancelRequest {
    pub(super) job_id: String,
}

pub fn routes() -> Router<Arc<crate::AppState>> {
    Router::new()
        .route("/api/huggingface/search", get(search))
        .route("/api/huggingface/model-info", get(model_info))
        .route("/api/huggingface/files", get(files))
        .route("/api/huggingface/download", post(download))
        .route("/api/huggingface/download-status", get(download_status))
        .route("/api/huggingface/cancel-download", post(cancel_download))
        .route(
            "/api/huggingface/install-tokenizer",
            post(install_tokenizer),
        )
}

pub(super) async fn search(
    State(state): State<Arc<crate::AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult {
    let manager = &state.models;
    let limit = query
        .get("limit")
        .map(|value| value.parse::<usize>())
        .transpose()
        .map_err(|_| ApiError::bad_request("Invalid limit"))?
        .unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::bad_request("limit must be between 1 and 100"));
    }
    let sort = query
        .get("sort")
        .filter(|value| !value.is_empty())
        .map(String::as_str)
        .unwrap_or("downloads");
    if !["downloads", "likes", "createdAt", "trending"].contains(&sort) {
        return Err(ApiError::bad_request("Invalid model sort"));
    }
    let mut params = vec![
        ("limit", limit.to_string()),
        ("sort", sort.to_owned()),
        ("direction", "-1".to_owned()),
        ("filter", "gguf".to_owned()),
        ("full", "true".to_owned()),
    ];
    for (input, output) in [
        ("search", "search"),
        ("author", "author"),
        ("pipeline", "pipeline_tag"),
    ] {
        if let Some(value) = query.get(input).filter(|value| !value.is_empty()) {
            params.push((output, value.clone()));
        }
    }
    let response = tokio::select! {
        biased;
        _ = manager.shutdown.cancelled() => return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down")),
        result = async { manager.client.get(format!("{HUB}/api/models")).query(&params).timeout(Duration::from_secs(30)).send().await?.error_for_status()?.json::<Value>().await } => result.map_err(upstream_error)?,
    };
    let models = response.as_array().ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "Invalid Hugging Face model listing",
        )
    })?;
    let image_filter = query
        .get("image_support")
        .is_some_and(|value| value != "0" && value != "false");
    let audio_filter = query
        .get("audio_support")
        .is_some_and(|value| value != "0" && value != "false");
    let mut data = Vec::new();
    for item in models {
        let tags = item["tags"].as_array().cloned().unwrap_or_default();
        let pipeline = item["pipeline_tag"].as_str().unwrap_or("");
        let image = [
            "image-text-to-text",
            "vision",
            "llava",
            "visual-question-answering",
        ]
        .iter()
        .any(|tag| pipeline == *tag || tags.iter().any(|value| value.as_str() == Some(tag)));
        let audio = [
            "audio",
            "speech-to-text",
            "text-to-speech",
            "automatic-speech-recognition",
            "audio-text-to-text",
        ]
        .iter()
        .any(|tag| pipeline == *tag || tags.iter().any(|value| value.as_str() == Some(tag)));
        if (image_filter && !image) || (audio_filter && !audio) {
            continue;
        }
        let id = item["id"].as_str().unwrap_or("");
        let siblings: Vec<_> = item["siblings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|file| file["rfilename"].as_str())
            .collect();
        data.push(json!({
            "id": id, "name": id,
            "author": item["author"].as_str().unwrap_or_else(|| id.split('/').next().unwrap_or("")),
            "downloads": item["downloads"].as_u64().unwrap_or(0), "likes": item["likes"].as_u64().unwrap_or(0),
            "pipeline_tag": pipeline, "tags": tags, "has_image_support": image, "has_audio_support": audio,
            "has_mmproj": siblings.iter().any(|file| is_mmproj(file)),
            "has_tokenizer": siblings.iter().any(|file| is_tokenizer(file.rsplit('/').next().unwrap_or(file))),
            "gguf_files": siblings.iter().filter(|file| is_gguf(file) && !is_mmproj(file)).collect::<Vec<_>>(),
        }));
    }
    Ok(Json(json!({ "total": data.len(), "data": data })))
}

pub(super) fn query_model(query: &BTreeMap<String, String>) -> Result<String, ApiError> {
    let model = query
        .get("model_id")
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ApiError::bad_request("Missing model_id parameter"))?;
    repo_id(model).map_err(|error| ApiError::bad_request(error.to_string()))
}

pub(super) fn upstream_error(error: impl Into<anyhow::Error>) -> ApiError {
    let error = error.into();
    let status = if error
        .downcast_ref::<reqwest::Error>()
        .and_then(reqwest::Error::status)
        == Some(StatusCode::NOT_FOUND)
    {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_GATEWAY
    };
    ApiError::new(status, format!("Hugging Face request failed: {error}"))
}

pub(super) async fn model_info(
    State(state): State<Arc<crate::AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult {
    let model = query_model(&query)?;
    Ok(Json(
        state
            .models
            .model_info(&model, &state.models.shutdown)
            .await
            .map_err(upstream_error)?,
    ))
}

pub(super) async fn files(
    State(state): State<Arc<crate::AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult {
    let model = query_model(&query)?;
    let info = state
        .models
        .model_info(&model, &state.models.shutdown)
        .await
        .map_err(upstream_error)?;
    let repository = Repository::parse(&info).map_err(upstream_error)?;
    let mut result = json!({ "gguf": [], "mmproj": [], "tokenizer": [] });
    for file in repository.files {
        let kind = if is_mmproj(file.path.name()) {
            "mmproj"
        } else if is_gguf(file.path.name()) {
            "gguf"
        } else if is_tokenizer(file.path.name()) {
            "tokenizer"
        } else {
            continue;
        };
        result[kind]
            .as_array_mut()
            .unwrap()
            .push(json!({ "path": file.path.0, "name": file.path.name(), "size": file.size }));
    }
    Ok(Json(result))
}

pub(super) async fn download(
    State(state): State<Arc<crate::AppState>>,
    request: Result<Json<DownloadRequest>, JsonRejection>,
) -> ApiResult {
    let Json(request) = request.map_err(|error| ApiError::bad_request(error.body_text()))?;
    Ok(Json(state.models.start(request)?))
}

pub(super) async fn download_status(
    State(state): State<Arc<crate::AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult {
    let mut jobs = lock(&state.models.jobs);
    jobs.retain(|_, job| !job.expired());
    if let Some(id) = query.get("job_id").filter(|id| !id.is_empty()) {
        let job = jobs
            .get(id)
            .ok_or_else(|| ApiError::not_found("Download job not found"))?;
        Ok(Json(job.json()))
    } else {
        Ok(Json(
            json!({ "jobs": jobs.values().map(|job| job.json()).collect::<Vec<_>>() }),
        ))
    }
}

pub(super) async fn cancel_download(
    State(state): State<Arc<crate::AppState>>,
    request: Result<Json<CancelRequest>, JsonRejection>,
) -> ApiResult {
    let Json(request) = request.map_err(|error| ApiError::bad_request(error.body_text()))?;
    let jobs = lock(&state.models.jobs);
    let job = jobs
        .get(&request.job_id)
        .ok_or_else(|| ApiError::not_found("Download job not found"))?;
    if matches!(lock(&job.progress).state, JobState::InProgress) {
        job.cancel.cancel();
    }
    Ok(Json(json!({ "status": "cancelled" })))
}

pub(super) async fn install_tokenizer(
    State(state): State<Arc<crate::AppState>>,
    request: Result<Json<TokenizerRequest>, JsonRejection>,
) -> ApiResult {
    let Json(mut request) = request.map_err(|error| ApiError::bad_request(error.body_text()))?;
    request.model_id =
        repo_id(&request.model_id).map_err(|error| ApiError::bad_request(error.to_string()))?;
    if request.directory_name.is_empty() {
        request.directory_name = request.model_id.clone();
    }
    let directory = RelativePath::parse(&request.directory_name)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let _lease = state.models.reserve(&directory)?;
    let output = model_directory(&state.models.models_dir, &directory, false)
        .await
        .map_err(|error| {
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                ApiError::not_found("Model directory not found")
            } else {
                ApiError::bad_request(error.to_string())
            }
        })?;
    let bases = if request.base_model.is_empty() {
        vec![]
    } else {
        vec![
            repo_id(&request.base_model)
                .map_err(|error| ApiError::bad_request(error.to_string()))?,
        ]
    };
    let count = state
        .models
        .install_tokenizers(&request.model_id, &output, &bases, &state.models.shutdown)
        .await
        .map_err(upstream_error)?;
    let mut response = json!({ "status": if count > 0 { "installed" } else { "failed" }, "files_downloaded": count, "directory": directory.0 });
    if count == 0 {
        response["error"] = json!("Could not find tokenizer files");
    }
    Ok(Json(response))
}
