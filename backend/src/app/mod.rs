mod assets;
mod logging;
mod paths;
mod routes;
mod runtime;
mod security;
mod watcher;

use crate::{auth, backend_builder, chats, config, generation, inference, mcp, models};

pub use paths::Paths;
pub use routes::router;
pub use runtime::{initialize, run, run_mcp_server, shutdown};
use std::sync::{Arc, atomic::AtomicBool};
use tokio_util::sync::CancellationToken;

pub struct AppState {
    pub paths: Paths,
    pub config: Arc<config::Config>,
    pub auth: Arc<auth::AuthStore>,
    pub chats: Arc<chats::ChatStore>,
    pub inference: Arc<inference::Inference>,
    pub tasks: Arc<generation::TaskManager>,
    pub mcp: Arc<mcp::McpHub>,
    pub models: Arc<models::ModelManager>,
    pub builder: Arc<backend_builder::BackendBuilder>,
    pub shutdown: CancellationToken,
    pub restart: AtomicBool,
    pub frontend_origins: Vec<String>,
}
