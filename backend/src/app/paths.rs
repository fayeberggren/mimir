use crate::storage::write_json;
use anyhow::{Context, Result};
use serde_json::json;
use std::{fs, path::PathBuf};

#[derive(Clone, Debug)]
pub struct Paths {
    pub exec_dir: PathBuf,
    pub data_dir: PathBuf,
    pub libs_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub build_cache_dir: PathBuf,
    pub models_dir: PathBuf,
    pub settings_path: PathBuf,
    pub mcp_config_path: PathBuf,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let exec_dir = std::env::current_exe()?
            .parent()
            .context("Executable has no parent")?
            .to_path_buf();
        let data_dir = std::env::var_os("MIMIR_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| exec_dir.join("data"));
        Ok(Self {
            libs_dir: data_dir.join("libs"),
            logs_dir: data_dir.join("logs"),
            build_cache_dir: data_dir.join("build-cache"),
            models_dir: data_dir.join("models"),
            settings_path: data_dir.join("settings.json"),
            mcp_config_path: data_dir.join("mcp.json"),
            exec_dir,
            data_dir,
        })
    }
    pub fn initialize(&self) -> Result<()> {
        for dir in [
            &self.data_dir,
            &self.libs_dir,
            &self.logs_dir,
            &self.build_cache_dir,
            &self.models_dir,
        ] {
            fs::create_dir_all(dir)?;
        }
        if !self.mcp_config_path.exists() {
            write_json(&self.mcp_config_path, &json!({"mcpServers":{}}))?;
        }
        Ok(())
    }
}
