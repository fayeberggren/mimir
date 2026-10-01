use super::{ChatStore, STORAGE_KEY, graph::validate_graph, model::*};
use crate::{
    auth::{self, EncryptionKey},
    storage,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path as FsPath, PathBuf},
};

impl ChatStore {
    pub(super) fn rotation_files(&self, key: &EncryptionKey) -> Result<Vec<(PathBuf, Value)>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry.path().extension().is_some_and(|ext| ext == "json")
            {
                let path = entry.path();
                let value = read_json(&path, key)?
                    .context("Encrypted chat file disappeared during rotation")?;
                files.push((path, value));
            }
        }
        // Legacy conversations may not have been migrated yet. They need the new key too.
        if self.legacy.is_file() && !files.iter().any(|(path, _)| path == &self.legacy) {
            let value = read_json(&self.legacy, key)?
                .context("Legacy chat store disappeared during rotation")?;
            files.push((self.legacy.clone(), value));
        }
        Ok(files)
    }

    pub(super) fn load_root(&self, key: &EncryptionKey) -> Result<Value> {
        if let Some(root) = read_json(&self.index, key)? {
            if !root.is_object() {
                bail!("Chat index must be an object");
            }
            return normalize_root(root);
        }
        let legacy = read_json(&self.legacy, key)?.unwrap_or_else(default_root);
        let mut root = normalize_root(legacy.clone())?;
        let mut summaries = Vec::new();
        for raw in root["chats"].as_array().unwrap() {
            validate_graph(raw)?;
            let chat = normalize_chat(raw.clone());
            if text(&chat, "id").is_empty() {
                bail!("Legacy chat is missing an id");
            }
            let summary = build_summary(&chat, None);
            self.write_chat_file(&summary, &chat, key)?;
            summaries.push(summary);
        }
        root["chats"] = Value::Array(summaries);
        self.write_root(&root, key)?;
        // Retain legacy data as a recovery source rather than deleting originals.
        Ok(root)
    }

    pub(super) fn write_root(&self, root: &Value, key: &EncryptionKey) -> Result<()> {
        write_json(&self.index, root, key)
    }

    pub(super) fn chat_path(&self, summary: &Value) -> Result<PathBuf> {
        let filename = match summary.get(STORAGE_KEY).and_then(Value::as_str) {
            Some(key) if !key.is_empty() => key.to_owned(),
            _ => timestamp(summary.get("createdAt"), 0).to_string(),
        };
        if filename.is_empty()
            || filename.len() > 128
            || !filename
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            bail!("Invalid chat storage filename");
        }
        Ok(self.directory.join(format!("{filename}.json")))
    }

    pub(super) fn load_chat_file(&self, summary: &Value, key: &EncryptionKey) -> Result<Value> {
        let path = self.chat_path(summary)?;
        // Earlier UI versions created a summary before sending the first full chat.
        let raw = read_json(&path, key)?.unwrap_or_else(|| json!({}));
        if !raw.is_object() {
            bail!("Chat file must be an object");
        }
        validate_graph(&raw)?;
        let mut chat = normalize_chat(raw);
        for field in [
            "id",
            "title",
            "createdAt",
            "updatedAt",
            "model",
            "toolScope",
            "toolScopeMigrationWarnings",
            "researchEnabled",
        ] {
            if let Some(value) = summary.get(field) {
                chat[field] = value.clone();
            }
        }
        Ok(chat)
    }

    pub(super) fn write_chat_file(
        &self,
        summary: &Value,
        chat: &Value,
        key: &EncryptionKey,
    ) -> Result<()> {
        write_json(
            &self.chat_path(summary)?,
            &normalize_chat(chat.clone()),
            key,
        )
    }
}

pub(super) fn read_json(path: &FsPath, key: &EncryptionKey) -> Result<Option<Value>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Cannot read {}", path.display())),
    };
    let raw = serde_json::from_slice(&bytes)
        .with_context(|| format!("Invalid JSON in {}", path.display()))?;
    auth::decrypt_value(raw, key)
        .map(Some)
        .with_context(|| format!("Cannot decrypt {}", path.display()))
}

fn write_json(path: &FsPath, value: &Value, key: &EncryptionKey) -> Result<()> {
    storage::write_json(path, &auth::encrypt_value(value, key)?)
}
