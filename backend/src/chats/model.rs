use super::{
    STORAGE_KEY,
    graph::{default_graph, merge_graph, root_node},
};
use crate::storage;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub(super) fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or("")
}

pub(super) fn timestamp(value: Option<&Value>, fallback: i64) -> i64 {
    value
        .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
        .filter(|value| *value > 0)
        .unwrap_or(fallback)
}

pub(super) fn default_root() -> Value {
    json!({"chats":[],"currentChatId":"","pins":[]})
}

pub(super) fn normalize_pins(pins: &Value) -> Value {
    let mut seen = HashSet::new();
    Value::Array(
        pins.as_array()
            .into_iter()
            .flatten()
            .filter_map(|pin| pin.as_str())
            .filter(|id| !id.is_empty() && seen.insert((*id).to_owned()))
            .map(|id| json!(id))
            .collect(),
    )
}

pub(super) fn normalize_root(mut root: Value) -> Result<Value> {
    if !root.is_object() {
        bail!("Chat index must be an object");
    }
    if root.get("chats").is_some_and(|chats| !chats.is_array()) {
        bail!("Chat index summaries must be an array");
    }
    if !root.get("chats").is_some_and(Value::is_array) {
        root["chats"] = json!([]);
    }
    let mut ids = HashSet::new();
    for summary in root["chats"].as_array().unwrap() {
        let id = text(summary, "id");
        if !summary.is_object() || id.is_empty() || !ids.insert(id) {
            bail!("Chat index contains an invalid or duplicate chat id");
        }
    }
    if !root.get("currentChatId").is_some_and(Value::is_string) {
        root["currentChatId"] = json!("");
    }
    root["pins"] = normalize_pins(&root["pins"]);
    Ok(root)
}

pub(super) fn normalize_chat(mut chat: Value) -> Value {
    if !chat.is_object() {
        chat = json!({});
    }
    let created = timestamp(
        chat.get("createdAt"),
        timestamp(chat.get("updatedAt"), storage::now_ms()),
    );
    let updated = timestamp(chat.get("updatedAt"), created).max(created);
    chat["id"] = json!(text(&chat, "id"));
    if !chat.get("title").is_some_and(Value::is_string) {
        chat["title"] = json!("New Chat");
    }
    chat["createdAt"] = json!(created);
    chat["updatedAt"] = json!(updated);
    for (field, valid) in [
        (
            "model",
            chat.get("model")
                .is_some_and(|v| v.as_str().is_some_and(|v| !v.is_empty())),
        ),
        (
            "toolScope",
            chat.get("toolScope").is_some_and(Value::is_object),
        ),
        (
            "researchEnabled",
            chat.get("researchEnabled").is_some_and(Value::is_boolean),
        ),
    ] {
        if !valid {
            chat.as_object_mut().unwrap().remove(field);
        }
    }
    chat.as_object_mut().unwrap().remove(STORAGE_KEY);
    if !chat.get("graph").is_some_and(Value::is_object) {
        chat["graph"] = default_graph();
    }
    let graph = &mut chat["graph"];
    if !graph.get("nodes").is_some_and(Value::is_object) {
        graph["nodes"] = json!({});
    }
    if !graph.get("selections").is_some_and(Value::is_object) {
        graph["selections"] = json!({});
    }
    let root_id = if text(graph, "rootId").is_empty() {
        "root"
    } else {
        text(graph, "rootId")
    }
    .to_owned();
    graph["rootId"] = json!(root_id);
    if !graph["nodes"].get(&root_id).is_some_and(Value::is_object) {
        graph["nodes"][&root_id] = root_node(&root_id);
    }
    graph.as_object_mut().unwrap().remove("_replace");
    chat
}

pub(super) fn build_summary(chat: &Value, existing: Option<&Value>) -> Value {
    let created = timestamp(
        existing.and_then(|summary| summary.get("createdAt")),
        timestamp(chat.get("createdAt"), storage::now_ms()),
    );
    let updated = timestamp(chat.get("updatedAt"), created).max(timestamp(
        existing.and_then(|summary| summary.get("updatedAt")),
        created,
    ));
    let mut summary = json!({"id":text(chat,"id"),"title":chat.get("title").and_then(Value::as_str).unwrap_or("New Chat"),
        "createdAt":created,"updatedAt":updated});
    for field in [
        "model",
        "toolScope",
        "toolScopeMigrationWarnings",
        "researchEnabled",
    ] {
        if let Some(value) = chat
            .get(field)
            .or_else(|| existing.and_then(|summary| summary.get(field)))
        {
            summary[field] = value.clone();
        }
    }
    summary[STORAGE_KEY] = existing
        .and_then(|summary| summary.get(STORAGE_KEY))
        .cloned()
        .or_else(|| {
            existing.map(|summary| json!(timestamp(summary.get("createdAt"), created).to_string()))
        })
        .unwrap_or_else(|| json!(Uuid::new_v4().simple().to_string()));
    summary
}

pub(super) fn find_summary<'a>(root: &'a Value, id: &str) -> Option<&'a Value> {
    root.get("chats")?
        .as_array()?
        .iter()
        .find(|summary| text(summary, "id") == id)
}

pub(super) fn replace_summary(root: &mut Value, summary: &Value) {
    let chats = root["chats"].as_array_mut().unwrap();
    if let Some(current) = chats
        .iter_mut()
        .find(|current| text(current, "id") == text(summary, "id"))
    {
        *current = summary.clone();
    } else {
        chats.push(summary.clone());
    }
}

pub(super) fn strip_storage_keys(mut root: Value) -> Value {
    for summary in root["chats"].as_array_mut().unwrap() {
        if let Some(object) = summary.as_object_mut() {
            object.remove(STORAGE_KEY);
        }
    }
    root
}

pub(super) fn merge_metadata(current: &Value, incoming: &Value) -> Value {
    let mut merged = current.clone();
    for (field, value) in incoming.as_object().unwrap() {
        if field != "createdAt" && field != STORAGE_KEY {
            merged[field] = value.clone();
        }
    }
    if (text(&merged, "title").is_empty() || text(&merged, "title") == "New Chat")
        && !text(current, "title").is_empty()
        && text(current, "title") != "New Chat"
    {
        merged["title"] = current["title"].clone();
    }
    for field in ["model", "toolScope"] {
        let absent = merged.get(field).is_none_or(|value| {
            value.is_null()
                || (field == "model" && value.as_str().is_none_or(str::is_empty))
                || (field == "toolScope" && !value.is_object())
        });
        if absent && let Some(value) = current.get(field) {
            merged[field] = value.clone();
        }
    }
    merged["updatedAt"] =
        json!(timestamp(current.get("updatedAt"), 0).max(timestamp(incoming.get("updatedAt"), 0)));
    merged
}

pub(super) fn merge_chat(current: &Value, incoming: &Value) -> Value {
    let mut merged = merge_metadata(current, incoming);
    if let Some(graph) = incoming.get("graph").filter(|graph| graph.is_object()) {
        merged["graph"] = merge_graph(&current["graph"], graph);
    }
    merged
}
