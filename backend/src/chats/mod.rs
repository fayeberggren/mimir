mod graph;
mod http;
mod model;
mod persistence;
#[cfg(test)]
mod tests;

pub use http::routes;

use crate::{auth::AuthStore, http::ApiError, storage};
use anyhow::{Context, Result, bail};
use axum::http::StatusCode;
use graph::{append_child, validate_graph};
use model::*;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const STORAGE_KEY: &str = "_storageKey";

pub struct ChatStore {
    directory: PathBuf,
    index: PathBuf,
    legacy: PathBuf,
    auth: Arc<AuthStore>,
    // Serializes login/key rotation with all encrypted reads and writes.
    operations: Mutex<()>,
}

impl ChatStore {
    pub fn new(directory: PathBuf, auth: Arc<AuthStore>, legacy: PathBuf) -> Result<Self> {
        fs::create_dir_all(&directory).context("Cannot create chat directory")?;
        let index = directory.join("index.json");
        Ok(Self {
            directory,
            index,
            legacy,
            auth,
            operations: Mutex::new(()),
        })
    }

    pub fn login(&self, password: &str, limit: i64) -> Result<String, ApiError> {
        let _operation = self.operations.lock().unwrap();
        if self.auth.check_login_limit(limit) {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Panel login rate limit exceeded",
            ));
        }
        let Some(verified) = self.auth.verify_password(password, true)? else {
            self.auth.record_failure();
            return Err(ApiError::unauthorized("Incorrect password"));
        };
        let files = if AuthStore::needs_upgrade(&verified) {
            self.rotation_files(&verified.key)?
        } else {
            Vec::new()
        };
        self.auth.complete_login(verified, files)?;
        self.auth.clear_failures();
        Ok(self.auth.create_session()?)
    }

    pub fn reauth(&self, password: &str, session: &str, limit: i64) -> Result<String, ApiError> {
        let _operation = self.operations.lock().unwrap();
        if self.auth.check_login_limit(limit) {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Panel login rate limit exceeded",
            ));
        }
        if self.auth.verify_password(password, false)?.is_none() {
            self.auth.record_failure();
            return Err(ApiError::unauthorized("Incorrect password"));
        }
        Ok(self.auth.issue_reauth(session)?)
    }

    pub fn load_summaries(&self) -> Result<Value> {
        let _operation = self.operations.lock().unwrap();
        let key = self.auth.unlocked_key()?;
        Ok(strip_storage_keys(self.load_root(&key)?))
    }

    pub fn load_chat(&self, chat_id: &str) -> Result<Option<Value>> {
        let _operation = self.operations.lock().unwrap();
        let key = self.auth.unlocked_key()?;
        let root = self.load_root(&key)?;
        find_summary(&root, chat_id)
            .map(|summary| self.load_chat_file(summary, &key))
            .transpose()
    }

    pub fn save_summaries_merged(&self, incoming: &Value) -> Result<Value> {
        if !incoming.is_object() {
            bail!("Chat summaries must be an object");
        }
        let _operation = self.operations.lock().unwrap();
        let key = self.auth.unlocked_key()?;
        let mut root = self.load_root(&key)?;
        if incoming.get("currentChatId").is_some_and(Value::is_string) {
            root["currentChatId"] = incoming["currentChatId"].clone();
        }
        if let Some(pins) = incoming.get("pins") {
            root["pins"] = normalize_pins(pins);
        }
        if let Some(chats) = incoming.get("chats").and_then(Value::as_array) {
            let mut seen = HashSet::new();
            let mut next = Vec::new();
            for chat in chats {
                let id = text(chat, "id");
                if !chat.is_object() || id.is_empty() || !seen.insert(id.to_owned()) {
                    continue;
                }
                // Never accept client-supplied filenames. Existing keys stay stable on rename.
                let existing = find_summary(&root, id);
                let summary = build_summary(chat, existing);
                let summary = existing.map_or(summary.clone(), |old| merge_metadata(old, &summary));
                next.push(summary);
            }
            for current in root["chats"].as_array().unwrap() {
                let id = text(current, "id");
                if !id.is_empty() && seen.insert(id.to_owned()) {
                    next.push(current.clone());
                }
            }
            root["chats"] = Value::Array(next);
        }
        self.write_root(&root, &key)?;
        Ok(strip_storage_keys(root))
    }

    pub fn save_chat_merged(&self, incoming: &Value) -> Result<Value> {
        if !incoming.is_object() || text(incoming, "id").is_empty() {
            bail!("Chat id is required");
        }
        validate_graph(incoming)?;
        let _operation = self.operations.lock().unwrap();
        let key = self.auth.unlocked_key()?;
        let mut root = self.load_root(&key)?;
        let existing = find_summary(&root, text(incoming, "id")).cloned();
        let merged = match existing.as_ref() {
            Some(summary) => {
                let current = self.load_chat_file(summary, &key)?;
                // Merge before normalization so absent metadata does not replace existing values.
                merge_chat(&current, incoming)
            }
            None => incoming.clone(),
        };
        let chat = normalize_chat(merged);
        let summary = build_summary(&chat, existing.as_ref());
        replace_summary(&mut root, &summary);
        // Publishing the index last leaves at worst an unreferenced, recoverable chat file.
        self.write_chat_file(&summary, &chat, &key)?;
        self.write_root(&root, &key)?;
        Ok(chat)
    }

    pub fn delete_chat(&self, chat_id: &str) -> Result<bool> {
        let _operation = self.operations.lock().unwrap();
        let key = self.auth.unlocked_key()?;
        let mut root = self.load_root(&key)?;
        let Some(deleted) = find_summary(&root, chat_id).cloned() else {
            return Ok(false);
        };
        root["chats"]
            .as_array_mut()
            .unwrap()
            .retain(|summary| text(summary, "id") != chat_id);
        root["pins"]
            .as_array_mut()
            .unwrap()
            .retain(|pin| pin.as_str() != Some(chat_id));
        if text(&root, "currentChatId") == chat_id {
            root["currentChatId"] = root["chats"]
                .as_array()
                .unwrap()
                .first()
                .map_or_else(|| json!(""), |summary| summary["id"].clone());
        }
        self.write_root(&root, &key)?;
        let path = self.chat_path(&deleted)?;
        // Some old stores share a timestamp filename. Keep it while still referenced.
        let referenced = root["chats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|summary| self.chat_path(summary).is_ok_and(|other| other == path));
        if !referenced {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("Cannot remove deleted chat file"),
            }
        }
        Ok(true)
    }

    pub fn append_assistant_message(
        &self,
        chat_id: &str,
        parent_user_id: &str,
        message: &Value,
    ) -> Result<bool> {
        let _operation = self.operations.lock().unwrap();
        let key = self.auth.unlocked_key()?;
        let mut root = self.load_root(&key)?;
        let Some(summary) = find_summary(&root, chat_id).cloned() else {
            return Ok(false);
        };
        let mut chat = self.load_chat_file(&summary, &key)?;
        let graph = &mut chat["graph"];
        let requested = if parent_user_id.is_empty() {
            graph
                .get("leafId")
                .and_then(Value::as_str)
                .filter(|leaf| !leaf.is_empty())
                .unwrap_or_else(|| text(graph, "rootId"))
                .to_owned()
        } else {
            parent_user_id.to_owned()
        };
        // An explicitly supplied parent must still exist. Appending to root would misplace a result.
        let parent = if graph["nodes"].get(&requested).is_some_and(Value::is_object) {
            requested
        } else if !parent_user_id.is_empty() {
            return Ok(false);
        } else {
            text(graph, "rootId").to_owned()
        };
        if !graph["nodes"].get(&parent).is_some_and(Value::is_object) {
            return Ok(false);
        }
        let id = format!("node_{}", Uuid::new_v4());
        let timestamp = storage::now_ms();
        let mut node = json!({"id":id,"role":"assistant","timestamp":timestamp,"parentId":parent,"children":[]});
        for field in [
            "content",
            "reasoning",
            "parts",
            "reasoningParts",
            "toolCalls",
            "tokenLogprobs",
            "revisionTrace",
            "research",
        ] {
            if let Some(value) = message.get(field) {
                node[field] = value.clone();
            }
        }
        if let Some(logprobs) = message.get("logprobs") {
            node["tokenLogprobs"] = logprobs.clone();
        }
        graph["nodes"][&id] = node;
        append_child(&mut graph["nodes"][&parent]["children"], &id);
        graph["selections"][&parent] = json!(id);
        graph["leafId"] = json!(id);
        chat["updatedAt"] = json!(timestamp);
        let next_summary = build_summary(&chat, Some(&summary));
        replace_summary(&mut root, &next_summary);
        self.write_chat_file(&next_summary, &chat, &key)?;
        self.write_root(&root, &key)?;
        Ok(true)
    }
}
