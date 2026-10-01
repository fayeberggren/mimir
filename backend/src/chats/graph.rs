use super::model::text;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::HashSet;

pub(super) fn root_node(id: &str) -> Value {
    json!({"id":id,"role":"system","content":"","timestamp":0,"parentId":null,"children":[]})
}

pub(super) fn default_graph() -> Value {
    json!({"version":1,"rootId":"root","leafId":null,"nodes":{"root":root_node("root")},"selections":{}})
}

pub(super) fn validate_graph(chat: &Value) -> Result<()> {
    if let Some(graph) = chat.get("graph") {
        if !graph.is_object() {
            bail!("Chat graph must be an object");
        }
        if let Some(nodes) = graph.get("nodes")
            && (!nodes.is_object()
                || nodes
                    .as_object()
                    .unwrap()
                    .values()
                    .any(|node| !node.is_object()))
        {
            bail!("Chat graph nodes must be objects");
        }
        if graph
            .get("selections")
            .is_some_and(|value| !value.is_object())
        {
            bail!("Chat graph selections must be an object");
        }
    }
    Ok(())
}

pub(super) fn append_child(children: &mut Value, id: &str) {
    if !children.is_array() {
        *children = json!([]);
    }
    let children = children.as_array_mut().unwrap();
    if !children.iter().any(|child| child.as_str() == Some(id)) {
        children.push(json!(id));
    }
}

fn graph_has_node(graph: &Value, id: &str) -> bool {
    !id.is_empty()
        && graph
            .get("nodes")
            .and_then(|nodes| nodes.get(id))
            .is_some_and(Value::is_object)
}

pub(super) fn merge_graph(current: &Value, incoming: &Value) -> Value {
    if incoming.get("_replace").and_then(Value::as_bool) == Some(true) || !current.is_object() {
        let mut result = incoming.clone();
        result.as_object_mut().unwrap().remove("_replace");
        return result;
    }
    let mut merged = current.clone();
    for (field, value) in incoming.as_object().unwrap() {
        merged[field] = value.clone();
    }
    if !merged.get("nodes").is_some_and(Value::is_object) {
        merged["nodes"] = json!({});
    }
    if !merged.get("selections").is_some_and(Value::is_object) {
        merged["selections"] = json!({});
    }
    let incoming_ids: HashSet<&str> = incoming
        .get("nodes")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|nodes| nodes.keys().map(String::as_str))
        .collect();
    if let Some(nodes) = current.get("nodes").and_then(Value::as_object) {
        for (id, node) in nodes {
            if !merged["nodes"].get(id).is_some_and(Value::is_object) {
                merged["nodes"][id] = node.clone();
            } else if let Some(children) = node.get("children").and_then(Value::as_array) {
                for child in children.iter().filter_map(Value::as_str) {
                    append_child(&mut merged["nodes"][id]["children"], child);
                }
            }
        }
    }
    if let Some(selections) = current.get("selections").and_then(Value::as_object) {
        for (parent, child) in selections {
            let Some(child) = child.as_str() else {
                continue;
            };
            if graph_has_node(&merged, child)
                && (!incoming_ids.contains(child)
                    || !graph_has_node(&merged, text(&merged["selections"], parent)))
            {
                merged["selections"][parent] = json!(child);
            }
        }
    }
    let incoming_leaf = text(&merged, "leafId").to_owned();
    let current_leaf = text(current, "leafId");
    if graph_has_node(&merged, current_leaf)
        && (!graph_has_node(&merged, &incoming_leaf) || !incoming_ids.contains(current_leaf))
    {
        merged["leafId"] = json!(current_leaf);
    }
    merged
}
