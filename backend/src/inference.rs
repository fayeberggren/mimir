use crate::{Paths, config::Config};
use reqwest::Client;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

mod models;
mod protocol;
mod routes;
mod runtime;

pub use routes::routes;
use runtime::Runtime;

const BACKENDS: [&str; 4] = ["cpu", "cuda", "rocm", "vulkan"];

pub struct Inference {
    paths: Paths,
    config: Arc<Config>,
    client: Client,
    runtime: Mutex<Option<Runtime>>,
    runtime_install: Arc<RwLock<()>>,
    shutdown: CancellationToken,
}

#[derive(Clone)]
struct Endpoint {
    url: String,
    cancel: CancellationToken,
}

impl Inference {
    pub fn new(paths: &Paths, config: Arc<Config>, shutdown: CancellationToken) -> Self {
        Self {
            paths: paths.clone(),
            config,
            client: Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .build()
                .expect("valid HTTP client configuration"),
            runtime: Mutex::new(None),
            runtime_install: Arc::new(RwLock::new(())),
            shutdown,
        }
    }
}
