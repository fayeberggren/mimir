use super::output::{error_message, split_reasoning};
use crate::{
    AppState,
    http::{ApiError, ApiResult},
};
use anyhow::{Result, bail};
use axum::{Json, extract::State, http::StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn validate_request(body: &Value) -> Result<(), ApiError> {
    if !body.is_object() || !body["model"].is_string() || !body["prompt"].is_string() {
        return Err(ApiError::bad_request(
            "Missing required fields: model, prompt",
        ));
    }
    if str_field(body, "model").trim().is_empty() {
        return Err(ApiError::bad_request("Model must not be empty"));
    }
    if body
        .get("messages")
        .is_some_and(|messages| !messages.is_array())
    {
        return Err(ApiError::bad_request("messages must be an array"));
    }
    if body.get("tools").is_some() {
        return Err(ApiError::bad_request(
            "Raw tool definitions are unsupported; select MCP tools with tool_scope",
        ));
    }
    if let Some(scope) = body.get("tool_scope") {
        crate::mcp::validate_tool_scope(scope)
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
    }
    Ok(())
}

pub(super) async fn chat(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    validate_request(&body)?;
    let request = completion_request(
        &body,
        build_messages(&body),
        body["max_tokens"].as_i64().unwrap_or(8192),
    );
    Ok(Json(state.inference.completion(request).await?))
}

pub(super) async fn token_count(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    if body.get("tools").is_some() {
        return Err(ApiError::bad_request(
            "Raw tool definitions are unsupported; select MCP tools with tool_scope",
        ));
    }
    if let Some(scope) = body.get("tool_scope") {
        crate::mcp::validate_tool_scope(scope)
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
    }
    if !body["model"].is_string()
        || !(body["messages"].is_array()
            || body["prompt"].is_string()
            || body["system_prompt"].is_string())
    {
        return Err(ApiError::bad_request(
            "Missing required fields: model and prompt/messages/system_prompt",
        ));
    }
    let session_id = format!("token_count_{}", uuid::Uuid::new_v4());
    state
        .mcp
        .begin_task_session(
            &session_id,
            "",
            body.get("tool_scope").cloned().unwrap_or_else(|| json!({})),
            body["revision_mode"].as_bool().unwrap_or(false),
        )
        .await?;
    let tools = state.mcp.functions(&session_id);
    state.mcp.end_task_session(&session_id);
    let messages = token_count_messages(build_messages(&body), &tools);
    Ok(Json(
        state
            .inference
            .count_tokens(str_field(&body, "model"), json!(messages))
            .await?,
    ))
}

pub(super) fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(super) fn truncate(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

pub(super) fn prompt_excerpt(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let mut output = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        output.push_str("\n\n[truncated]");
    }
    output
}

pub(super) fn build_messages(body: &Value) -> Vec<Value> {
    let mut messages = body["messages"].as_array().cloned().unwrap_or_else(|| {
        let mut entries = Vec::<String>::new();
        for line in str_field(body, "prompt").lines() {
            if entries.is_empty() || line.starts_with("User:") || line.starts_with("Assistant:") {
                entries.push(line.to_owned());
            } else {
                let current = entries.last_mut().unwrap();
                current.push('\n');
                current.push_str(line);
            }
        }
        entries
            .into_iter()
            .filter_map(|entry| {
                let entry = entry.trim_start();
                if entry.is_empty() {
                    return None;
                }
                let (role, content) = if let Some(content) = entry.strip_prefix("User:") {
                    ("user", content.trim_start_matches([' ', '\t']))
                } else if let Some(content) = entry.strip_prefix("Assistant:") {
                    ("assistant", content.trim_start_matches([' ', '\t']))
                } else {
                    ("user", entry)
                };
                Some(json!({"role": role, "content": content}))
            })
            .collect()
    });
    let system = str_field(body, "system_prompt");
    if !system.is_empty() {
        if let Some(first) = messages
            .first_mut()
            .filter(|message| message["role"] == "system" && message["content"].is_string())
        {
            let existing = str_field(first, "content");
            first["content"] = json!(if existing.is_empty() {
                system.to_owned()
            } else {
                format!("{system}\n\n{existing}")
            });
        } else {
            messages.insert(0, json!({"role": "system", "content": system}));
        }
    }
    messages
}

pub(super) fn completion_request(body: &Value, messages: Vec<Value>, max_tokens: i64) -> Value {
    let mut request =
        json!({"model": body["model"], "messages": messages, "max_tokens": max_tokens.max(1)});
    if let Some(temperature) = body["temperature"].as_f64().filter(|value| *value >= 0.0) {
        request["temperature"] = json!(temperature);
    }
    if let Some(context) = body["context_window"].as_i64().filter(|value| *value > 0) {
        request["num_ctx"] = json!(context);
    }
    request
}

pub(super) fn token_count_messages(mut messages: Vec<Value>, tools: &Value) -> Vec<Value> {
    if tools.as_array().is_some_and(|tools| !tools.is_empty()) {
        messages.push(
            json!({"role": "system", "content": format!("Available tool schemas:\n{tools}")}),
        );
    }
    messages
}

pub(super) fn remaining_completion_budget(
    requested: i64,
    context: i64,
    prompt: i64,
) -> Result<i64> {
    let remaining = context.saturating_sub(prompt);
    if remaining <= 0 {
        bail!(
            "The conversation and tool results fill the model context window; shorten the conversation before continuing"
        );
    }
    Ok(requested.max(1).min(remaining))
}

pub(super) fn extract_json(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str(text.trim()) {
        return Some(value);
    }
    // Deserialize one JSON value from each opening delimiter, preserving
    // braces in quoted strings and tolerating surrounding Markdown fences.
    for (index, character) in text
        .char_indices()
        .filter(|(_, character)| matches!(character, '{' | '['))
    {
        let _ = character;
        if let Some(Ok(value)) = serde_json::Deserializer::from_str(&text[index..])
            .into_iter::<Value>()
            .next()
        {
            return Some(value);
        }
    }
    None
}

fn assistant_text(response: &Value) -> String {
    let content = &response["choices"][0]["message"]["content"];
    let text = if let Some(text) = content.as_str() {
        text.to_owned()
    } else if let Some(parts) = content.as_array() {
        parts
            .iter()
            .filter(|part| part["type"] == "text")
            .map(|part| str_field(part, "text"))
            .collect()
    } else {
        String::new()
    };
    split_reasoning(&text)
        .iter()
        .filter(|part| part["type"] == "text")
        .map(|part| str_field(part, "content"))
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(super) async fn title(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let message = str_field(&body, "message");
    if message.is_empty() {
        return Err(ApiError::bad_request("Missing required field: message"));
    }
    let prompt = ["title_system_prompt", "system_prompt"]
        .iter()
        .map(|key| str_field(&body, key))
        .find(|prompt| !prompt.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| state.config.get_string("aiTitleSystemPrompt"));
    let mut messages = vec![];
    if !prompt.is_empty() {
        messages.push(json!({"role": "system", "content": prompt}));
    }
    messages.push(json!({"role": "user", "content": message}));
    let response = state
        .inference
        .completion(json!({"model": body["model"], "messages": messages,
        "max_tokens": 24, "temperature": 0, "reasoning_effort": "none", "reasoning_tokens": 0,
        "stop": ["\n", "<think>", "<reasoning>"]}))
        .await?;
    if let Some(error) = response.get("error") {
        return Err(ApiError::new(StatusCode::BAD_GATEWAY, error_message(error)));
    }
    let text = assistant_text(&response);
    let text = text.trim_matches(|character: char| character.is_whitespace() || character == '"');
    let text = text.lines().next().unwrap_or("").trim();
    if text.is_empty() {
        return Err(ApiError::internal("Failed to generate title"));
    }
    let title = if text.chars().count() > 60 {
        format!("{}...", truncate(text, 57))
    } else {
        text.to_owned()
    };
    Ok(Json(json!({"title": title})))
}

fn task_id(value: &str, index: usize) -> String {
    let mut id = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            id.push(character.to_ascii_lowercase());
        } else if matches!(character, ' ' | '-' | '_') && !id.is_empty() && !id.ends_with('_') {
            id.push('_');
        }
    }
    let id = id.trim_end_matches('_');
    if id.is_empty() {
        format!("task_{index}")
    } else {
        truncate(id, 48)
    }
}

fn normalize_tasks(source: &Value, query: &str) -> Vec<Value> {
    let mut tasks = source.as_array().map(|items| items.iter().filter_map(|item| {
        let label = item.as_str().unwrap_or_else(|| ["label", "title", "task", "step"].iter().map(|key| str_field(item, key)).find(|label| !label.is_empty()).unwrap_or("")).trim();
        (!label.is_empty()).then(|| (truncate(label, 220), str_field(item, "id").to_owned()))
    }).take(8).enumerate().map(|(index, (label, id))| json!({"id": task_id(if id.is_empty() { &label } else { &id }, index + 1), "label": label})).collect::<Vec<_>>()).unwrap_or_default();
    if tasks.is_empty() {
        tasks = vec![
            json!({"id": "scope", "label": format!("Clarify the exact question and break {query} into researchable parts.")}),
            json!({"id": "sources", "label": "Find relevant primary or high-quality sources before drafting."}),
            json!({"id": "verify", "label": "Cross-check important facts, dates, numbers, and source conflicts."}),
            json!({"id": "answer", "label": "Write a concise final answer with citations and caveats."}),
        ];
    }
    tasks
}

fn string_list(source: &Value, defaults: &[&str]) -> Value {
    let values = source
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let text = item
                        .as_str()
                        .unwrap_or_else(|| item["label"].as_str().unwrap_or(str_field(item, "id")))
                        .trim();
                    (!text.is_empty()).then(|| truncate(text, 64))
                })
                .take(8)
                .collect::<Vec<_>>()
        })
        .filter(|values| !values.is_empty());
    values.map_or_else(|| json!(defaults), |values| json!(values))
}

pub(super) async fn research_plan(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let message = body["message"]
        .as_str()
        .or_else(|| body["query"].as_str())
        .unwrap_or("")
        .trim();
    if message.is_empty() {
        return Err(ApiError::bad_request("Missing required field: message"));
    }
    let model = str_field(&body, "model").trim();
    if model.is_empty() {
        return Err(ApiError::bad_request("Missing required field: model"));
    }
    let system = ["planner_system_prompt", "system_prompt"]
        .iter()
        .map(|key| str_field(&body, key))
        .find(|prompt| !prompt.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| state.config.get_string("aiResearchPlannerSystemPrompt"));
    let context = &body["context"];
    let mut compact = json!({});
    if let Some(original) = context["originalRequest"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
    {
        compact["originalRequest"] = json!(truncate(original.trim(), 2000));
    }
    if context["currentPlan"].is_object() {
        let plan = &context["currentPlan"];
        let mut current = json!({"tasks": normalize_tasks(&plan["tasks"], str_field(plan, "query")),
            "sourceClasses": string_list(&plan["sourceClasses"], &["web", "academic"]),
            "deliverables": string_list(&plan["deliverables"], &["final_answer", "inline_citations", "source_list", "caveats"])});
        for (key, limit) in [("query", 1000), ("title", 160), ("status", 64)] {
            let value = str_field(plan, key).trim();
            if !value.is_empty() {
                current[key] = json!(truncate(value, limit));
            }
        }
        compact["currentPlan"] = current;
    }
    let context_prompt = if compact.as_object().unwrap().is_empty() {
        String::new()
    } else {
        format!("Prior research context:\n{compact}\n\n")
    };
    let planner_prompt = format!(
        "{context_prompt}Latest user message:\n{message}\n\nIf prior research context is provided, treat the latest message as a possible suggestion, edit, aside, or addition to that existing research plan. Preserve the original research intent unless the latest message clearly replaces it. Return the updated research preview JSON now."
    );
    let mut messages = vec![];
    if !system.is_empty() {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": planner_prompt}));
    let response = state.inference.completion(json!({"model": model, "messages": messages,
        "max_tokens": body["max_tokens"].as_i64().unwrap_or(768).clamp(128, 4096), "temperature": 0})).await?;
    if let Some(error) = response.get("error") {
        return Err(ApiError::new(StatusCode::BAD_GATEWAY, error_message(error)));
    }
    let text = assistant_text(&response);
    let plan = extract_json(&text)
        .filter(|plan| plan.is_object())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "Research planner did not return valid JSON",
            )
        })?;
    let query = [
        str_field(&plan, "query"),
        str_field(&context["currentPlan"], "query"),
        str_field(context, "originalRequest"),
        message,
    ]
    .into_iter()
    .find(|query| !query.trim().is_empty())
    .unwrap_or(message)
    .trim();
    let title = ["title", "header", "name"]
        .iter()
        .map(|key| str_field(&plan, key))
        .find(|title| !title.trim().is_empty())
        .unwrap_or(message);
    let tasks = normalize_tasks(
        plan.get("tasks")
            .or_else(|| plan.get("steps"))
            .or_else(|| plan.get("workflow"))
            .unwrap_or(&Value::Null),
        message,
    );
    let classes = plan
        .get("sourceClasses")
        .or_else(|| plan.get("source_classes"))
        .unwrap_or(&Value::Null);
    Ok(Json(
        json!({"title": truncate(title.trim(), 96), "query": truncate(query, 2000), "tasks": tasks, "workflow": tasks,
        "sourceClasses": string_list(classes, &["web", "academic"]),
        "deliverables": string_list(&plan["deliverables"], &["final_answer", "inline_citations", "source_list", "caveats"])}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_round_completion_budget_never_exceeds_remaining_context() {
        assert_eq!(remaining_completion_budget(8192, 4096, 4090).unwrap(), 6);
        assert_eq!(remaining_completion_budget(128, 4096, 100).unwrap(), 128);
        assert!(remaining_completion_budget(128, 4096, 4096).is_err());
        assert!(remaining_completion_budget(128, 4096, 4097).is_err());
    }

    #[test]
    fn generation_rejects_custom_tool_definitions_and_pack_scopes() {
        assert!(validate_request(&json!({"model":"model","prompt":"hi","tools":[]})).is_err());
        assert!(validate_request(&json!({"model":"model","prompt":"hi","tool_scope":{"enabledPackIds":["calculator"]}})).is_err());
        assert!(validate_request(&json!({"model":"model","prompt":"hi","tool_scope":{"useDefaultTools":false,"tools":[],"servers":[]}})).is_ok());
    }
}
