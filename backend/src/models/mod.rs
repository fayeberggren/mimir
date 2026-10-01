use crate::http::{ApiError, ApiResult};
use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::{
    Json, Router,
    extract::{Query, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post},
};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{fs, io::AsyncWriteExt, task::JoinHandle};
use tokio_util::sync::CancellationToken;

mod api;
mod download;
mod hub;
mod jobs;
mod paths;
#[cfg(test)]
mod tests;
mod tokenizer;
use api::DownloadRequest;
pub use api::routes;
use download::{QUANTS, default_directory, download_file, is_gguf, is_mmproj};
use hub::{HUB, ModelFile, Repository, hub_url, repo_id};
use jobs::{DownloadJob, JobState};
use paths::{RelativePath, model_directory};
use tokenizer::is_tokenizer;
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub struct ModelManager {
    models_dir: PathBuf,
    client: Client,
    shutdown: CancellationToken,
    jobs: Mutex<BTreeMap<String, Arc<DownloadJob>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    busy: Arc<Mutex<HashSet<String>>>,
}

impl ModelManager {
    pub fn new(paths: &crate::Paths, shutdown: CancellationToken) -> Result<Self> {
        Ok(Self {
            models_dir: paths.models_dir.clone(),
            client: Client::builder()
                .user_agent(concat!("Mimir/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(30))
                .read_timeout(Duration::from_secs(120))
                .https_only(true)
                .build()?,
            shutdown: shutdown.child_token(),
            jobs: Mutex::new(BTreeMap::new()),
            workers: Mutex::new(Vec::new()),
            busy: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    pub fn is_busy(&self, directory: &str) -> bool {
        let directory = directory.strip_prefix("llamacpp::").unwrap_or(directory);
        lock(&self.busy).contains(directory)
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let workers = std::mem::take(&mut *lock(&self.workers));
        for worker in workers {
            if let Err(error) = worker.await {
                tracing::error!(%error, "Model download worker failed");
            }
        }
    }
}
