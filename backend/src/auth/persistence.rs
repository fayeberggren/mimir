use crate::storage;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub(super) struct RotationEntry {
    pub(super) destination: PathBuf,
    pub(super) staged: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(super) struct RotationJournal {
    pub(super) entries: Vec<RotationEntry>,
}

pub(super) fn rotation_path(auth_path: &Path) -> PathBuf {
    auth_path.with_file_name(".mimir-auth-rotation.json")
}

pub(super) fn commit_rotation(
    journal_path: &Path,
    replacements: Vec<(PathBuf, Value)>,
) -> Result<()> {
    if journal_path.exists() {
        bail!("An encryption rotation already needs recovery");
    }
    let transaction = Uuid::new_v4();
    let mut journal = RotationJournal {
        entries: Vec::new(),
    };
    for (destination, value) in replacements {
        let staged = destination.with_file_name(format!(
            ".mimir-rotate-{transaction}-{}",
            journal.entries.len()
        ));
        if let Err(error) = storage::write_json(&staged, &value) {
            for entry in &journal.entries {
                let _ = fs::remove_file(&entry.staged);
            }
            return Err(error).context("Cannot prepare encryption rotation");
        }
        journal.entries.push(RotationEntry {
            destination,
            staged,
        });
    }
    if let Err(error) = storage::write_json(journal_path, &serde_json::to_value(&journal)?) {
        for entry in &journal.entries {
            let _ = fs::remove_file(&entry.staged);
        }
        return Err(error).context("Cannot record encryption rotation");
    }
    recover_rotation(journal_path)
}

pub(super) fn recover_rotation(journal_path: &Path) -> Result<()> {
    let bytes = match fs::read(journal_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("Cannot read encryption rotation journal"),
    };
    let journal: RotationJournal =
        serde_json::from_slice(&bytes).context("Invalid encryption rotation journal")?;
    if journal.entries.is_empty() {
        bail!("Encryption rotation journal is empty");
    }
    for entry in &journal.entries {
        if entry.destination.parent() != entry.staged.parent()
            || !entry
                .staged
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".mimir-rotate-"))
        {
            bail!("Invalid encryption rotation staging path");
        }
        if entry.staged.exists() {
            fs::rename(&entry.staged, &entry.destination)
                .context("Cannot install rotated encrypted data")?;
            sync_parent(&entry.destination)?;
        } else if !entry.destination.is_file() {
            bail!("Encryption rotation lost a staged file");
        }
    }
    fs::remove_file(journal_path).context("Cannot finish encryption rotation")?;
    sync_parent(journal_path)
}

fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}
