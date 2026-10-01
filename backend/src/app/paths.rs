use crate::storage::write_json;
use anyhow::{Context, Result};
use include_dir::{Dir, include_dir};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};

static TOOLPACKS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/toolpacks");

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
    pub tooling_config_path: PathBuf,
    pub system_toolpacks_dir: PathBuf,
    pub user_toolpacks_dir: PathBuf,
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
            tooling_config_path: data_dir.join("tooling.json"),
            system_toolpacks_dir: exec_dir.join("toolpacks"),
            user_toolpacks_dir: data_dir.join("toolpacks"),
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
            &self.user_toolpacks_dir,
        ] {
            fs::create_dir_all(dir)?;
        }
        if !self.mcp_config_path.exists() {
            write_json(&self.mcp_config_path, &json!({"mcpServers":{}}))?;
        }
        if !self.tooling_config_path.exists() {
            write_json(
                &self.tooling_config_path,
                &json!({"disabledPackIds":[],"notes":"Mimir internal tool-system config."}),
            )?;
        }
        sync_bundled(&TOOLPACKS, &self.system_toolpacks_dir)?;
        Ok(())
    }
}

fn sync_bundled(bundle: &Dir<'_>, root: &Path) -> Result<()> {
    fn collect<'a>(dir: &'a Dir<'a>, out: &mut Vec<&'a include_dir::File<'a>>) {
        out.extend(dir.files());
        for child in dir.dirs() {
            collect(child, out);
        }
    }
    let mut files = Vec::new();
    collect(bundle, &mut files);
    fs::create_dir_all(root)?;
    let index = root.join(".mimir-bundled-toolpack-files");
    let previous = fs::read_to_string(&index).unwrap_or_default();
    let mut present = std::collections::BTreeSet::new();
    for file in files {
        let relative = file.path();
        if relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            anyhow::bail!("Invalid bundled pack path");
        }
        let target = root.join(relative);
        if fs::read(&target).ok().as_deref() != Some(file.contents()) {
            crate::storage::atomic_write(&target, file.contents())?;
        }
        present.insert(relative.to_string_lossy().into_owned());
    }
    for stale in previous.lines().filter(|line| !present.contains(*line)) {
        let relative = Path::new(stale);
        if relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            let target = root.join(relative);
            if target.is_file() {
                fs::remove_file(target)?;
            }
        }
    }
    crate::storage::atomic_write(
        &index,
        present
            .into_iter()
            .collect::<Vec<_>>()
            .join("\n")
            .as_bytes(),
    )
}
