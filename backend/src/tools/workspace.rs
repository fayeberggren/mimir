use crate::storage::{now_ms, write_json};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{collections::HashSet, fs, path::Path, sync::Mutex};

pub struct Workspace {
    lock: Mutex<()>,
}
impl Workspace {
    pub fn new() -> Self {
        Self {
            lock: Mutex::new(()),
        }
    }
    pub fn execute(&self, root: &Path, chat_id: &str, kind: &str, args: &Value) -> Result<Value> {
        if chat_id.trim().is_empty() {
            bail!("This tool requires an active chat_id so state can be scoped to one chat.");
        }
        let _guard = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("Workspace state lock poisoned"))?;
        let encoded = encode_chat_id(chat_id);
        let path = root.join("chats").join(format!("{encoded}.json"));
        let mut state = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                .context("Invalid assistant workspace state")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                json!({"created_at":now_ms(),"notes":[],"todos":[]})
            }
            Err(e) => return Err(e.into()),
        };
        if !state.is_object() {
            bail!("Invalid assistant workspace state");
        }
        state["chat_id"] = json!(chat_id);
        for key in ["notes", "todos"] {
            if !state[key].is_array() {
                state[key] = json!([]);
            }
        }
        let notes = kind == "assistant_workspace_chat_notes";
        let key = if notes { "notes" } else { "todos" };
        let action = args["action"].as_str().unwrap_or("");
        let id_key = if notes { "note_id" } else { "item_id" };
        let limit = args[if notes { "max_notes" } else { "max_items" }]
            .as_u64()
            .unwrap_or(100)
            .clamp(1, if notes { 200 } else { 500 }) as usize;
        let filter = args[if notes { "category" } else { "status" }]
            .as_str()
            .unwrap_or("");
        let max_items = if notes { 200 } else { 500 };
        let items = state[key].as_array_mut().unwrap();
        let mut result = json!({"action":action,"chat_id":chat_id});
        match action {
            "list" => {}
            "upsert" | "set_plan" | "add" | "update" => {
                let id = if action == "set_plan" {
                    "plan".to_string()
                } else {
                    args[id_key]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!(
                                "{}_{}",
                                if notes { "note" } else { "todo" },
                                uuid::Uuid::new_v4()
                            )
                        })
                };
                let index = items.iter().position(|v| v["id"] == id);
                if action == "update" && index.is_none() {
                    bail!("TODO item was not found.");
                }
                if index.is_none() && items.len() >= max_items {
                    bail!("This chat already has the maximum number of {key}.");
                }
                if notes
                    && (action == "set_plan" || index.is_none())
                    && !args["content"].is_string()
                {
                    bail!("content is required when creating a note or setting the plan.");
                }
                let mut item = index
                    .map(|i| items[i].clone())
                    .unwrap_or_else(|| json!({"id":id,"created_at":now_ms()}));
                apply_fields(&mut item, args, notes, index.is_none())?;
                if action == "set_plan" {
                    item["category"] = json!("plan");
                    if args.get("title").is_none() {
                        item["title"] = json!("Plan");
                    }
                }
                item["updated_at"] = json!(now_ms());
                if let Some(i) = index {
                    items[i] = item.clone();
                } else {
                    items.push(item.clone());
                }
                result[if notes { "note" } else { "item" }] = item;
            }
            "delete" => {
                let id = args[id_key]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context(format!("{id_key} is required for delete."))?;
                let index = items
                    .iter()
                    .position(|v| v["id"] == id)
                    .context("Item was not found.")?;
                result["deleted"] = items.remove(index);
            }
            "clear" | "clear_completed" => {
                let before = items.len();
                items.retain(|v| {
                    if action == "clear_completed" {
                        !closed(v["status"].as_str().unwrap_or("pending"))
                    } else {
                        !filter.is_empty() && v[if notes { "category" } else { "status" }] != filter
                    }
                });
                result["cleared_count"] = json!(before - items.len());
            }
            "replace_all" if !notes => {
                let replacements = args["items"]
                    .as_array()
                    .context("items must be an array for replace_all.")?;
                if replacements.len() > 500 {
                    bail!("replace_all exceeds the maximum number of TODO items.");
                }
                let mut replacement = vec![];
                let mut seen = HashSet::new();
                for v in replacements {
                    let mut id = v["item_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("todo_{}", uuid::Uuid::new_v4()));
                    if !seen.insert(id.clone()) {
                        id = format!("todo_{}", uuid::Uuid::new_v4());
                        seen.insert(id.clone());
                    }
                    let mut item = json!({"id":id,"created_at":now_ms(),"updated_at":now_ms()});
                    apply_fields(&mut item, v, false, true)?;
                    replacement.push(item);
                }
                *items = replacement;
            }
            _ => bail!("Unsupported {key} action: {action}"),
        }
        if action != "list" {
            state["updated_at"] = json!(now_ms());
            write_json(&path, &state)?;
        }
        let items = state[key].as_array().unwrap();
        let listed: Vec<_> = items
            .iter()
            .filter(|v| filter.is_empty() || v[if notes { "category" } else { "status" }] == filter)
            .collect();
        result["count"] = json!(items.len());
        result["truncated"] = json!(listed.len() > limit);
        result[key] = json!(listed.into_iter().take(limit).collect::<Vec<_>>());
        Ok(result)
    }
}
fn closed(s: &str) -> bool {
    matches!(s, "done" | "cancelled")
}
fn apply_fields(item: &mut Value, args: &Value, notes: bool, new: bool) -> Result<()> {
    if let Some(title) = args["title"].as_str() {
        let title = title.trim();
        if title.is_empty() || title.len() > 240 {
            bail!("title must be non-empty and under 240 characters.");
        }
        item["title"] = json!(title);
    } else if new {
        if !notes {
            bail!("title is required when adding a TODO item.");
        }
        item["title"] = json!("Untitled note");
    }
    let body = if notes { "content" } else { "details" };
    if let Some(content) = args[body].as_str() {
        if content.len() > if notes { 24000 } else { 12000 } {
            bail!("{body} is too long.");
        }
        item[body] = json!(content);
    } else if new {
        item[body] = json!("");
    }
    if notes {
        if let Some(c) = args["category"].as_str() {
            item["category"] = json!(c);
        } else if new {
            item["category"] = json!("note");
        }
    } else {
        if let Some(s) = args["status"].as_str() {
            let was_closed = closed(item["status"].as_str().unwrap_or("pending"));
            item["status"] = json!(s);
            if closed(s) && !was_closed {
                item["completed_at"] = json!(now_ms());
            } else if !closed(s) {
                item.as_object_mut().unwrap().remove("completed_at");
            }
        } else if new {
            item["status"] = json!("pending");
        }
        if let Some(p) = args["priority"].as_str() {
            item["priority"] = json!(p);
        } else if new {
            item["priority"] = json!("normal");
        }
    }
    Ok(())
}
fn encode_chat_id(chat_id: &str) -> String {
    let mut encoded = String::new();
    for b in chat_id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("_{b:02X}"));
        }
    }
    if encoded.len() > 120 {
        format!(
            "{}_{:016x}",
            &encoded[..80],
            super::document::fnv(chat_id.as_bytes())
        )
    } else {
        encoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_note_store_allows_updates_and_todos_reopen_cleanly() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::new();
        let state = json!({"chat_id":"chat","created_at":1,"notes":(0..200).map(|i|json!({"id":format!("note_{i}"),"title":"Note","content":"old","category":"note"})).collect::<Vec<_>>(),"todos":[]});
        write_json(&root.path().join("chats/chat.json"), &state).unwrap();
        let updated = workspace
            .execute(
                root.path(),
                "chat",
                "assistant_workspace_chat_notes",
                &json!({"action":"upsert","note_id":"note_0","content":"new"}),
            )
            .unwrap();
        assert_eq!(updated["note"]["content"], "new");
        assert!(
            workspace
                .execute(
                    root.path(),
                    "chat",
                    "assistant_workspace_chat_notes",
                    &json!({"action":"upsert","content":"extra"})
                )
                .is_err()
        );
        let todo = workspace
            .execute(
                root.path(),
                "chat",
                "assistant_workspace_todo_list",
                &json!({"action":"add","title":"Work","status":"done"}),
            )
            .unwrap();
        assert!(todo["item"]["completed_at"].is_number());
        let reopened = workspace
            .execute(
                root.path(),
                "chat",
                "assistant_workspace_todo_list",
                &json!({"action":"update","item_id":todo["item"]["id"],"status":"pending"}),
            )
            .unwrap();
        assert!(reopened["item"].get("completed_at").is_none());
    }
}
