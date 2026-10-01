use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use regex::Regex;
use reqwest::{
    Client, Url,
    header::{HeaderMap, IF_MODIFIED_SINCE, IF_NONE_MATCH, LOCATION},
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;

mod crawler;
mod fetch;
mod index;
mod query;
mod robots;
#[cfg(test)]
mod tests;
use fetch::{Extracted, FetchTimeout, canonicalize, public_address, selector, text};
use index::{Document, SCHEMA, quality, simhash};
use robots::{parse_robots, robots_allows};
const DAY: i64 = 86_400_000;

const AGENT: &str = "mimir-websearch/1.0";

const LIVE_PROVIDER: &str = "https://html.duckduckgo.com/html/";

const MAX_LINKS: usize = 256;

const MAX_DEPTH: i64 = 2;

fn now() -> i64 {
    crate::storage::now_ms()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn truncate(value: &str, count: usize) -> String {
    value.chars().take(count).collect()
}

fn words(value: &str) -> Vec<String> {
    value
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2)
        .map(str::to_lowercase)
        .collect()
}

fn clean(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn matches_domain(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

#[derive(Clone)]
struct Options {
    storage_root: PathBuf,
    live_provider: String,
    max_body: usize,
    http_timeout: Duration,
    robots_timeout: Duration,
    background: bool,
    live_fallback: bool,
    bootstrap: usize,
    allow_private: bool,
}

#[derive(Default)]
struct WorkerStatus {
    last_tick: i64,
    last_error: String,
}

pub struct SearchEngine {
    options: Options,
    database: Arc<Mutex<Connection>>,
    shutdown: CancellationToken,
    worker: Mutex<Option<JoinHandle<()>>>,
    status: Mutex<WorkerStatus>,
    wake: Notify,
    hosts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SearchEngine {
    pub fn new(paths: &crate::Paths, shutdown: CancellationToken) -> Result<Self> {
        Self::with_options(
            Options {
                storage_root: paths.data_dir.join("web-search"),
                live_provider: LIVE_PROVIDER.to_owned(),
                max_body: 2 * 1024 * 1024,
                http_timeout: Duration::from_secs(8),
                robots_timeout: Duration::from_millis(2500),
                background: true,
                live_fallback: true,
                bootstrap: 3,
                allow_private: false,
            },
            shutdown,
        )
    }

    fn with_options(options: Options, shutdown: CancellationToken) -> Result<Self> {
        std::fs::create_dir_all(&options.storage_root)?;
        let database = Connection::open(options.storage_root.join("index.sqlite3"))?;
        database.busy_timeout(Duration::from_secs(5))?;
        database.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")?;
        database.execute_batch(SCHEMA)?;
        Ok(Self {
            options,
            database: Arc::new(Mutex::new(database)),
            shutdown: shutdown.child_token(),
            worker: Mutex::new(None),
            status: Mutex::new(WorkerStatus::default()),
            wake: Notify::new(),
            hosts: Mutex::new(HashMap::new()),
        })
    }

    async fn db<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let database = self.database.clone();
        tokio::task::spawn_blocking(move || operation(&mut lock(&database))).await?
    }

    pub async fn initialize(self: &Arc<Self>) -> Result<()> {
        let mut worker = lock(&self.worker);
        ensure!(!self.shutdown.is_cancelled(), "Web search is shutting down");
        if self.options.background && worker.is_none() {
            let engine = self.clone();
            *worker = Some(tokio::spawn(async move { engine.run_worker().await }));
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.wake.notify_waiters();
        let worker = lock(&self.worker).take();
        if let Some(worker) = worker
            && let Err(error) = worker.await
        {
            tracing::error!(%error, "Web search worker failed");
        }
        if let Err(error) = self
            .db(|database| {
                database.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
                Ok(())
            })
            .await
        {
            tracing::warn!(%error, "Could not checkpoint the web search index");
        }
    }

    pub fn health(&self) -> Value {
        let worker = lock(&self.worker);
        let status = lock(&self.status);
        json!({
            "available": !self.shutdown.is_cancelled(), "initialized": true,
            "storage_root": self.options.storage_root,
            "database_path": self.options.storage_root.join("index.sqlite3"),
            "live_search_enabled": self.options.live_fallback,
            "live_search_base_url": self.options.live_provider,
            "http_timeout_ms": self.options.http_timeout.as_millis(),
            "robots_timeout_ms": self.options.robots_timeout.as_millis(),
            "max_body_bytes": self.options.max_body,
            "worker_running": worker.as_ref().is_some_and(|worker| !worker.is_finished()) && !self.shutdown.is_cancelled(),
            "worker_error": status.last_error,
        })
    }

    pub async fn execute(
        &self,
        name: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        ensure!(arguments.is_object(), "Tool arguments must be an object");
        ensure!(!self.shutdown.is_cancelled(), "Web search is shutting down");
        match name {
            "websearch_search" => self.search(arguments, &cancel).await,
            "websearch_fetch_url" => {
                let result = self.fetch(&arguments, 0, "", &cancel).await;
                match result {
                    Err(_) if cancel.is_cancelled() || self.shutdown.is_cancelled() => Ok(
                        json!({ "status": "cancelled", "url": arguments["url"], "error": "Fetch cancelled", "retryable": false }),
                    ),
                    Err(error) => Ok(
                        json!({ "status": "error", "url": arguments["url"], "error": error.to_string(), "retryable": true, "timed_out": error.downcast_ref::<FetchTimeout>().is_some() || error.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_timeout()) }),
                    ),
                    result => result,
                }
            }
            "websearch_open_result" => self.open(arguments).await,
            "websearch_related_results" => self.related(arguments).await,
            "websearch_status" => self.statistics().await,
            _ => bail!("Unknown web search tool {name}"),
        }
    }
}
