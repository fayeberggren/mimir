#![recursion_limit = "512"]

mod app;
pub mod auth;
pub mod backend_builder;
pub mod chats;
pub mod config;
pub mod generation;
pub mod http;
pub mod inference;
pub mod mcp;
pub mod models;
pub mod storage;
pub use app::{AppState, Paths, initialize, router, run, run_mcp_server, shutdown};
