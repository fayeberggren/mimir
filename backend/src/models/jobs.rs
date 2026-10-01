use super::*;

pub(super) const JOB_RETENTION: Duration = Duration::from_secs(300);

pub(super) enum JobState {
    InProgress,
    Completed(Instant),
    Failed { at: Instant, error: String },
}

pub(super) struct Progress {
    pub(super) state: JobState,
    pub(super) current_file: String,
    pub(super) files_downloaded: usize,
    pub(super) total_files: usize,
    pub(super) downloaded_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) sizes_known: bool,
}

pub(super) struct DownloadJob {
    pub(super) id: String,
    pub(super) model_id: String,
    pub(super) directory_name: String,
    pub(super) cancel: CancellationToken,
    pub(super) progress: Mutex<Progress>,
}

impl DownloadJob {
    pub(super) fn json(&self) -> Value {
        let progress = lock(&self.progress);
        let (status, error, percent) = match &progress.state {
            JobState::Completed(_) => ("completed", None, 100.0),
            state => {
                let percent = if progress.sizes_known && progress.total_bytes > 0 {
                    (100.0 * progress.downloaded_bytes as f64 / progress.total_bytes as f64)
                        .min(99.9)
                } else if progress.total_files > 0 {
                    (100.0 * progress.files_downloaded as f64 / progress.total_files as f64)
                        .min(99.9)
                } else {
                    0.0
                };
                match state {
                    JobState::Failed { error, .. } => ("failed", Some(error), percent),
                    JobState::InProgress => ("in_progress", None, percent),
                    JobState::Completed(_) => unreachable!(),
                }
            }
        };
        let mut value = json!({
            "id": self.id, "model_id": self.model_id, "directory_name": self.directory_name,
            "status": status, "current_file": progress.current_file,
            "files_downloaded": progress.files_downloaded, "total_files": progress.total_files,
            "downloaded_bytes": progress.downloaded_bytes, "total_bytes": progress.total_bytes,
            "percent": percent,
        });
        if let Some(error) = error {
            value["error"] = json!(error);
        }
        value
    }

    pub(super) fn expired(&self) -> bool {
        match &lock(&self.progress).state {
            JobState::InProgress => false,
            JobState::Completed(at) | JobState::Failed { at, .. } => at.elapsed() >= JOB_RETENTION,
        }
    }
}

pub(super) struct DirectoryLease {
    pub(super) directory: String,
    pub(super) busy: Arc<Mutex<HashSet<String>>>,
}

impl Drop for DirectoryLease {
    fn drop(&mut self) {
        lock(&self.busy).remove(&self.directory);
    }
}

impl ModelManager {
    pub(super) fn reserve(&self, directory: &RelativePath) -> Result<DirectoryLease, ApiError> {
        if self.shutdown.is_cancelled() {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Server is shutting down",
            ));
        }
        if !lock(&self.busy).insert(directory.0.clone()) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "A model operation is already running in this directory",
            ));
        }
        Ok(DirectoryLease {
            directory: directory.0.clone(),
            busy: self.busy.clone(),
        })
    }

    pub(super) fn start(self: &Arc<Self>, mut request: DownloadRequest) -> Result<Value, ApiError> {
        request.model_id =
            repo_id(&request.model_id).map_err(|error| ApiError::bad_request(error.to_string()))?;
        for file in [
            &request.gguf_path,
            &request.mmproj_path,
            &request.tokenizer_path,
        ] {
            if !file.is_empty() {
                RelativePath::parse(file)
                    .map_err(|error| ApiError::bad_request(error.to_string()))?;
            }
        }
        if request.directory_name.is_empty() {
            request.directory_name = default_directory(&request.model_id, &request.gguf_path);
        }
        let directory = RelativePath::parse(&request.directory_name)
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        let mut workers = lock(&self.workers);
        let lease = self.reserve(&directory)?;
        workers.retain(|worker| !worker.is_finished());
        let job = Arc::new(DownloadJob {
            id: format!("dl_{}", uuid::Uuid::new_v4()),
            model_id: request.model_id.clone(),
            directory_name: directory.0,
            cancel: self.shutdown.child_token(),
            progress: Mutex::new(Progress {
                state: JobState::InProgress,
                current_file: String::new(),
                files_downloaded: 0,
                total_files: 0,
                downloaded_bytes: 0,
                total_bytes: 0,
                sizes_known: false,
            }),
        });
        let result = json!({ "status": "started", "job_id": job.id, "model_id": job.model_id, "directory_name": job.directory_name });
        {
            let mut jobs = lock(&self.jobs);
            jobs.retain(|_, job| !job.expired());
            jobs.insert(job.id.clone(), job.clone());
        }
        let manager = self.clone();
        workers.push(tokio::spawn(async move {
            let outcome = manager.download_worker(&job, request).await;
            // Release the directory before reporting completion to clients.
            drop(lease);
            let mut progress = lock(&job.progress);
            progress.state = match outcome {
                Ok(()) if !job.cancel.is_cancelled() => JobState::Completed(Instant::now()),
                Ok(()) => JobState::Failed {
                    at: Instant::now(),
                    error: "Download cancelled".into(),
                },
                Err(error) => JobState::Failed {
                    at: Instant::now(),
                    error: error.to_string(),
                },
            };
        }));
        Ok(result)
    }
}
