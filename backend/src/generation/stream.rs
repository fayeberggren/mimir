use super::{
    chat::{completion_request, remaining_completion_budget, str_field, token_count_messages},
    output::{error_message, normalized_deltas, parse_output, sse_payloads},
    tasks::Task,
};
use crate::{AppState, storage::now_ms};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone)]
pub(super) struct Phase<'a> {
    pub(super) id: &'a str,
    pub(super) stage: &'a str,
    pub(super) label: &'a str,
    pub(super) mode: &'a str,
}

fn publish(task: &Task, event: Value, phase: Option<&Phase<'_>>) {
    if let Some(phase) = phase {
        let mut output = phase_event(phase, "streaming");
        if event.get("tool_call").is_some() {
            output["tool_call"] = event["tool_call"].clone();
            output["tool_event"] = event["event"].clone();
        } else {
            let delta = &event["choices"][0]["delta"];
            if let Some(content) = delta["content"].as_str() {
                output["delta"] = json!(content);
            }
            if let Some(reasoning) = delta["reasoning"].as_str() {
                output["reasoning_delta"] = json!(reasoning);
            }
            if output.get("delta").is_none() && output.get("reasoning_delta").is_none() {
                return;
            }
        }
        task.emit(output);
    } else {
        task.emit(event);
    }
}

pub(super) fn phase_event(phase: &Phase<'_>, status: &str) -> Value {
    json!({"type": "revision_model_output", "phase_id": phase.id, "stage": phase.stage,
        "label": phase.label, "status": status, "timestamp": now_ms(), "mode": phase.mode})
}

#[derive(Default)]
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
}

fn tool_arguments(raw: &str) -> Result<Value> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    let args: Value = serde_json::from_str(raw)?;
    if !args.is_object() {
        bail!("Tool arguments must be an object");
    }
    Ok(args)
}

fn recoverable_tool_error(error: &str, calls: &BTreeMap<usize, ToolCall>) -> bool {
    !calls.is_empty() && error.contains("Failed to parse tool call arguments as JSON")
}

fn forward_tool_event(
    task: &Task,
    event: Value,
    phase: Option<&Phase<'_>>,
    latest_call: &mut Value,
    terminal_seen: &mut bool,
) {
    if event["tool_call"]["id"] == latest_call["id"] {
        *terminal_seen |= terminal_tool_event(&event, str_field(latest_call, "id"));
        *latest_call = event["tool_call"].clone();
    }
    publish(task, event, phase);
}

fn cancelled_tool_event(mut call: Value) -> Value {
    call["status"] = json!("cancelled");
    call["error"] = json!("Tool execution cancelled");
    call["modelOutput"] = call["error"].clone();
    let resolved_at = now_ms();
    if let Some(approval) = call.get_mut("approval") {
        cancel_pending_approval(approval, resolved_at);
    }
    if let Some(elicitations) = call.get_mut("elicitations").and_then(Value::as_array_mut) {
        for elicitation in elicitations {
            cancel_pending_approval(elicitation, resolved_at);
        }
    }
    json!({"type": "tool_event", "event": "cancelled", "tool_call": call})
}

fn cancel_pending_approval(approval: &mut Value, resolved_at: i64) {
    if approval["status"] == "pending" {
        approval["status"] = json!("cancelled");
        approval["resolvedAt"] = json!(resolved_at);
    }
}

pub(super) async fn generate(
    state: &AppState,
    task: &Task,
    mut messages: Vec<Value>,
    max_tokens: i64,
    phase: Option<&Phase<'_>>,
) -> Result<String> {
    let mut output_chunks = Vec::<String>::new();
    // A bound prevents a model repeatedly requesting tools from retaining a
    // task forever. Each legitimate round may execute multiple tool calls.
    for _ in 0..128 {
        if task.cancel.is_cancelled() {
            bail!("Generation cancelled");
        }
        let tools = state.mcp.functions(&task.id);
        let has_tools = tools.as_array().is_some_and(|tools| !tools.is_empty());
        let mut round_max_tokens = max_tokens;
        if let Some(context) = task.request["context_window"]
            .as_i64()
            .filter(|value| *value > 0)
        {
            let count = tokio::select! {
                _ = task.cancel.cancelled() => bail!("Generation cancelled"),
                count = state.inference.count_tokens(str_field(&task.request, "model"), json!(token_count_messages(messages.clone(), &tools))) => count,
            };
            match count {
                Ok(count) => {
                    if let Some(prompt) =
                        count["prompt_tokens"].as_i64().filter(|value| *value >= 0)
                    {
                        round_max_tokens =
                            remaining_completion_budget(max_tokens, context, prompt)?;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "Could not count context before generation round")
                }
            }
        }
        let mut request = completion_request(&task.request, messages.clone(), round_max_tokens);
        if has_tools {
            request["tools"] = tools;
            request["tool_choice"] = json!("auto");
        } else if task.request["logprobs"] == true && phase.is_none() {
            request["logprobs"] = json!(true);
        }
        let mut upstream = tokio::select! {
            _ = task.cancel.cancelled() => bail!("Generation cancelled"),
            response = state.inference.stream(request, task.cancel.clone()) => response?,
        };
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut round_content = String::new();
        let mut round_reasoning = String::new();
        'round_stream: while let Some(frame) = tokio::select! {
            _ = task.cancel.cancelled() => None,
            chunk = upstream.next() => chunk,
        } {
            let frame = match frame {
                Ok(frame) => frame,
                Err(error) if recoverable_tool_error(&error.to_string(), &calls) => break,
                Err(error) => return Err(error),
            };
            for payload in sse_payloads(&frame) {
                if payload == "[DONE]" {
                    continue;
                }
                let value: Value =
                    serde_json::from_str(&payload).context("Invalid upstream SSE JSON")?;
                if let Some(error) = value.get("error") {
                    if recoverable_tool_error(&error_message(error), &calls) {
                        break 'round_stream;
                    }
                    bail!("{}", error_message(error));
                }
                if value.get("type").is_some() && value.get("choices").is_none() {
                    publish(task, value.clone(), phase);
                    output_chunks.push(format!("data: {value}\n\n"));
                    continue;
                }
                let choice = &value["choices"][0];
                let delta = &choice["delta"];
                if let Some(entries) = delta["tool_calls"].as_array() {
                    for (position, entry) in entries.iter().enumerate() {
                        let index = entry["index"].as_u64().unwrap_or(position as u64) as usize;
                        let call = calls.entry(index).or_default();
                        if let Some(id) = entry["id"].as_str().filter(|id| !id.is_empty()) {
                            call.id = id.to_owned();
                        }
                        if let Some(name) = entry["function"]["name"].as_str() {
                            call.name.push_str(name);
                        }
                        if let Some(args) = entry["function"]["arguments"].as_str() {
                            call.arguments.push_str(args);
                        }
                    }
                }
                for normalized in normalized_deltas(choice) {
                    round_content.push_str(str_field(&normalized, "content"));
                    round_reasoning.push_str(str_field(&normalized, "reasoning"));
                    let event = json!({"choices": [{"delta": normalized}]});
                    publish(task, event.clone(), phase);
                    output_chunks.push(format!("data: {event}\n\n"));
                }
            }
        }
        if task.cancel.is_cancelled() {
            bail!("Generation cancelled");
        }
        if calls.is_empty() {
            return Ok(str_field(&parse_output(&output_chunks), "content").to_owned());
        }
        for call in calls.values_mut() {
            if call.id.is_empty() {
                call.id = format!("call_{}", uuid::Uuid::new_v4());
            }
        }
        let assistant_calls = calls.values().map(|call| json!({
            "id": call.id, "type": "function", "function": {"name": call.name,
                "arguments": tool_arguments(&call.arguments).map(|args| args.to_string()).unwrap_or_else(|_| "{}".to_owned())},
        })).collect::<Vec<_>>();
        let mut assistant = json!({"role": "assistant", "content": if round_content.is_empty() { Value::Null } else { json!(round_content) }, "tool_calls": assistant_calls});
        if !round_reasoning.is_empty() {
            assistant["reasoning_content"] = json!(round_reasoning);
        }
        messages.push(assistant);
        for call in calls.values() {
            if task.cancel.is_cancelled() {
                bail!("Generation cancelled");
            }
            let model_output = match tool_arguments(&call.arguments) {
                Ok(args) => {
                    let mut events = state.mcp.subscribe(&task.id)?;
                    let mut terminal_seen = false;
                    let mut latest_call = json!({"id": call.id, "name": call.name, "input": args, "status": "queued"});
                    let execution = state.mcp.execute_call(&task.id, &call.name, &call.id, args);
                    tokio::pin!(execution);
                    let result = loop {
                        tokio::select! {
                            _ = task.cancel.cancelled() => {
                                state.mcp.cancel_task(&task.id);
                                while let Ok(event) = events.try_recv() {
                                    forward_tool_event(task, event, phase, &mut latest_call, &mut terminal_seen);
                                }
                                if !terminal_seen {
                                    publish(task, cancelled_tool_event(latest_call), phase);
                                }
                                bail!("Generation cancelled");
                            },
                            event = events.recv() => if let Ok(event) = event {
                                forward_tool_event(task, event, phase, &mut latest_call, &mut terminal_seen);
                            },
                            result = &mut execution => break result,
                        }
                    };
                    while let Ok(event) = events.try_recv() {
                        forward_tool_event(
                            task,
                            event,
                            phase,
                            &mut latest_call,
                            &mut terminal_seen,
                        );
                    }
                    match result {
                        Ok(result) => {
                            if !terminal_seen {
                                let status = str_field(&result.tool_call, "status");
                                let event = json!({"type": "tool_event", "event": status, "tool_call": result.tool_call});
                                publish(task, event, phase);
                            }
                            result.model_output
                        }
                        Err(error) => {
                            let output = json!({"error": error.to_string()});
                            if !terminal_seen {
                                latest_call["status"] = json!("failed");
                                latest_call["output"] = output.clone();
                                latest_call["modelOutput"] = json!(output.to_string());
                                publish(
                                    task,
                                    json!({"type": "tool_event", "event": "failed", "tool_call": latest_call}),
                                    phase,
                                );
                            }
                            output.to_string()
                        }
                    }
                }
                Err(error) => {
                    let output = json!({"error": format!("Invalid tool arguments: {error}"), "raw_arguments": call.arguments});
                    let event = json!({"type": "tool_event", "event": "failed", "tool_call": {
                        "id": call.id, "name": call.name, "status": "failed", "input": {}, "output": output, "modelOutput": output.to_string(),
                    }});
                    publish(task, event, phase);
                    output.to_string()
                }
            };
            messages
                .push(json!({"role": "tool", "tool_call_id": call.id, "content": model_output}));
        }
    }
    bail!("Generation exceeded the tool round limit")
}

fn terminal_tool_event(event: &Value, id: &str) -> bool {
    event["tool_call"]["id"] == id
        && matches!(
            str_field(&event["tool_call"], "status"),
            "completed" | "failed" | "denied" | "cancelled"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_argument_recovery_accepts_empty_objects_and_rejects_nonobjects() {
        assert_eq!(tool_arguments("").unwrap(), json!({}));
        assert_eq!(tool_arguments("  ").unwrap(), json!({}));
        assert_eq!(tool_arguments("{\"x\":1}").unwrap(), json!({"x":1}));
        for raw in ["null", "[]", "1", "\"text\"", "{bad"] {
            assert!(tool_arguments(raw).is_err(), "{raw}");
        }
        let mut calls = BTreeMap::new();
        let error = "Failed to parse tool call arguments as JSON: incomplete input";
        assert!(!recoverable_tool_error(error, &calls));
        calls.insert(0, ToolCall::default());
        assert!(recoverable_tool_error(error, &calls));
        assert!(!recoverable_tool_error("Model unavailable", &calls));
    }

    #[test]
    fn cancelled_call_resolves_the_approval_snapshot() {
        let event = cancelled_tool_event(
            json!({"id":"call","name":"edit","status":"waiting_approval","approval":{"id":"approval","status":"pending"}}),
        );
        assert_eq!(event["tool_call"]["status"], "cancelled");
        assert_eq!(event["tool_call"]["approval"]["status"], "cancelled");
        let approved = json!({"id":"first","status":"approved","resolvedAt":123});
        let event = cancelled_tool_event(
            json!({"id":"call","name":"edit","status":"waiting_approval","elicitations":[approved,{"id":"second","status":"pending"}]}),
        );
        assert_eq!(event["tool_call"]["elicitations"][0], approved);
        assert_eq!(event["tool_call"]["elicitations"][1]["status"], "cancelled");
        for status in ["approved", "denied", "cancelled"] {
            let approval = json!({"id": "approval", "status": status, "resolvedAt": 123});
            let event = cancelled_tool_event(
                json!({"id":"call","name":"edit","status":"executing","approval": approval}),
            );
            assert_eq!(event["tool_call"]["status"], "cancelled");
            assert_eq!(event["tool_call"]["approval"], approval);
        }
    }
}
