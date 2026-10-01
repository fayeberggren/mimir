use super::chat::str_field;
use crate::storage::now_ms;
use serde_json::{Value, json};

pub(super) fn normalized_deltas(choice: &Value) -> Vec<Value> {
    let delta = &choice["delta"];
    let mut deltas = vec![];
    if let Some(reasoning) = delta
        .get("reasoning")
        .or_else(|| delta.get("reasoning_content"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        deltas.push(json!({"reasoning": reasoning}));
    }
    let content = str_field(delta, "content");
    if content.is_empty() {
        return deltas;
    }
    if let Some(entries) = choice["logprobs"]["content"].as_array() {
        let tokens = entries
            .iter()
            .filter(|entry| !str_field(entry, "token").is_empty())
            .collect::<Vec<_>>();
        let reconstructed = tokens
            .iter()
            .map(|entry| str_field(entry, "token"))
            .collect::<String>();
        if !tokens.is_empty() && reconstructed == content {
            deltas.extend(tokens.into_iter().map(|entry| {
                let mut delta = json!({"content": entry["token"]});
                if let Some(logprob) = entry.get("logprob") {
                    delta["logprob"] = logprob.clone();
                }
                delta
            }));
            return deltas;
        }
    }
    let mut normalized = json!({"content": content});
    if let Some(logprob) = delta.get("logprob") {
        normalized["logprob"] = logprob.clone();
    } else if let Some(entries) = choice["logprobs"]["content"]
        .as_array()
        .filter(|entries| entries.len() == 1)
        && let Some(logprob) = entries[0].get("logprob")
    {
        normalized["logprob"] = logprob.clone();
    }
    deltas.push(normalized);
    deltas
}

pub(super) fn sse_payloads(frame: &str) -> Vec<String> {
    frame
        .replace("\r\n", "\n")
        .split("\n\n")
        .filter_map(|frame| {
            let lines = frame
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("data:")
                        .map(|value| value.strip_prefix(' ').unwrap_or(value))
                })
                .collect::<Vec<_>>();
            (!lines.is_empty()).then(|| lines.join("\n"))
        })
        .collect()
}

pub(super) fn error_message(error: &Value) -> String {
    error
        .as_str()
        .or_else(|| error["message"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| error.to_string())
}

fn push_part(parts: &mut Vec<Value>, kind: &str, content: &str) {
    if content.is_empty() {
        return;
    }
    if let Some(last) = parts.last_mut().filter(|part| part["type"] == kind) {
        last["content"] = json!(format!("{}{content}", str_field(last, "content")));
    } else {
        parts.push(json!({"type": kind, "content": content}));
    }
}

fn upsert(values: &mut Vec<Value>, value: Value) {
    let id = str_field(&value, "id");
    if let Some(previous) = values
        .iter_mut()
        .find(|previous| !id.is_empty() && str_field(previous, "id") == id)
    {
        *previous = value;
    } else {
        values.push(value);
    }
}

const REASONING_TAGS: [(&str, &str); 4] = [
    ("<think>", "</think>"),
    ("<thinking>", "</thinking>"),
    ("<reasoning>", "</reasoning>"),
    ("<thought>", "</thought>"),
];

pub(super) fn split_reasoning(value: &str) -> Vec<Value> {
    let mut parts = vec![];
    let mut remaining = value;
    while !remaining.is_empty() {
        let lower = remaining.to_ascii_lowercase();
        let next = REASONING_TAGS
            .iter()
            .filter_map(|(open, close)| lower.find(open).map(|index| (index, open, close)))
            .min_by_key(|(index, _, _)| *index);
        let Some((index, open, close)) = next else {
            push_part(&mut parts, "text", remaining);
            break;
        };
        push_part(&mut parts, "text", &remaining[..index]);
        let start = index + open.len();
        if let Some(end) = lower[start..].find(close).map(|index| start + index) {
            push_part(&mut parts, "reasoning", &remaining[start..end]);
            remaining = &remaining[end + close.len()..];
        } else {
            push_part(&mut parts, "reasoning", &remaining[start..]);
            break;
        }
    }
    parts
}

pub(super) fn parse_output(chunks: &[String]) -> Value {
    let mut raw_parts = vec![];
    let mut reasoning_parts = vec![];
    let mut calls = vec![];
    let mut logprobs = vec![];
    let mut trace = json!({});
    for chunk in chunks {
        for payload in sse_payloads(chunk) {
            let Ok(event) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            match str_field(&event, "type") {
                "retract" => {
                    raw_parts.clear();
                    reasoning_parts.clear();
                    calls.clear();
                    logprobs.clear();
                    trace = json!({});
                    continue;
                }
                "revision_model_output" => {
                    apply_phase_output(&mut trace, &event);
                    continue;
                }
                "revision_event" => {
                    apply_draft_output(&mut trace, &event["output"]);
                    continue;
                }
                "tool_event" | "tool_execution" => {
                    let call = &event["tool_call"];
                    if (call["serverId"] == "builtin"
                        && crate::mcp::builtin::schema::DRAFT_TOOL_NAMES
                            .contains(&str_field(call, "toolName")))
                        || str_field(call, "packId") == "draft_editor"
                        || str_field(call, "name").starts_with("draft_editor__")
                        || str_field(call, "canonicalId").starts_with("draft_editor/")
                    {
                        apply_draft_output(&mut trace, &call["output"]);
                    } else if call.is_object() {
                        upsert(&mut calls, call.clone());
                        let id = str_field(call, "id");
                        if let Some(previous) = reasoning_parts
                            .iter_mut()
                            .find(|part: &&mut Value| part["toolCallId"] == id)
                        {
                            previous["toolCall"] = call.clone();
                        } else {
                            reasoning_parts.push(
                                json!({"type": "tool_call", "toolCallId": id, "toolCall": call}),
                            );
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let delta = &event["choices"][0]["delta"];
            let reasoning = str_field(delta, "reasoning");
            push_part(&mut raw_parts, "reasoning", reasoning);
            push_part(&mut reasoning_parts, "text", reasoning);
            let text = str_field(delta, "content");
            push_part(&mut raw_parts, "text", text);
            if !text.is_empty()
                && let Some(logprob) = delta.get("logprob")
            {
                logprobs.push(json!({"text": text, "logprob": logprob}));
            }
        }
    }
    let mut parts = vec![];
    for raw in raw_parts {
        if raw["type"] == "reasoning" {
            push_part(&mut parts, "reasoning", str_field(&raw, "content"));
        } else {
            for part in split_reasoning(str_field(&raw, "content")) {
                push_part(
                    &mut parts,
                    str_field(&part, "type"),
                    str_field(&part, "content"),
                );
            }
        }
    }
    let content = parts
        .iter()
        .filter(|part| part["type"] == "text")
        .map(|part| str_field(part, "content"))
        .collect::<String>();
    let reasoning = parts
        .iter()
        .filter(|part| part["type"] == "reasoning")
        .map(|part| str_field(part, "content"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let content = if content.trim().is_empty() {
        str_field(&trace, "finalContent").trim().to_owned()
    } else {
        content.trim().to_owned()
    };
    let inline_reasoning = parts.iter().any(|part| part["type"] == "reasoning");
    if !inline_reasoning {
        parts.clear();
    }
    json!({"content": content, "reasoning": reasoning.trim(), "parts": parts,
        "reasoningParts": reasoning_parts, "toolCalls": calls, "logprobs": logprobs, "revisionTrace": trace})
}

fn ensure_trace(trace: &mut Value, timestamp: i64) {
    if !trace.is_object() {
        *trace = json!({});
    }
    let object = trace.as_object_mut().unwrap();
    object.entry("mode").or_insert(json!("live_revision"));
    object.entry("events").or_insert(json!([]));
    object.entry("issues").or_insert(json!([]));
    object.entry("startedAt").or_insert(json!(timestamp));
}

fn apply_draft_output(trace: &mut Value, output: &Value) {
    let operation = str_field(output, "operation");
    if operation.is_empty() || operation == "draft_error" {
        return;
    }
    let timestamp = output["timestamp"].as_i64().unwrap_or_else(now_ms);
    ensure_trace(trace, timestamp);
    if let Some(mode) = output.get("mode") {
        trace["mode"] = mode.clone();
    }
    trace["updatedAt"] = json!(timestamp);
    trace["stage"] = output
        .get("stage")
        .cloned()
        .unwrap_or_else(|| json!("draft"));
    trace["committed"] = json!(output["final"] == true);
    if let Some(content) = output.get("content") {
        trace["currentDraft"] = content.clone();
        if output["final"] == true {
            trace["finalContent"] = content.clone();
        }
    }
    if let Some(summary) = output.get("change_summary").or_else(|| {
        (output["final"] == true)
            .then(|| output.get("summary"))
            .flatten()
    }) {
        trace["changeSummary"] = summary.clone();
    }
    let issues = trace["issues"].as_array_mut().unwrap();
    if let Some(issue) = output.get("issue").filter(|issue| issue.is_object()) {
        upsert(issues, issue.clone());
    }
    if let Some(next) = output["issues"].as_array() {
        for issue in next {
            upsert(issues, issue.clone());
        }
    }
    let mut event = json!({"id": output["event_id"], "operation": operation, "stage": trace["stage"], "timestamp": timestamp});
    for (source, target) in [
        ("summary", "summary"),
        ("change_summary", "changeSummary"),
        ("patch", "patch"),
    ] {
        if let Some(value) = output.get(source) {
            event[target] = value.clone();
        }
    }
    if output["issue"].is_object() {
        event["issueId"] = output["issue"]["id"].clone();
    }
    upsert(trace["events"].as_array_mut().unwrap(), event);
}

fn apply_phase_output(trace: &mut Value, event: &Value) {
    let id = str_field(event, "phase_id");
    if id.is_empty() {
        return;
    }
    let timestamp = event["timestamp"].as_i64().unwrap_or_else(now_ms);
    ensure_trace(trace, timestamp);
    if let Some(mode) = event.get("mode") {
        trace["mode"] = mode.clone();
    }
    if let Some(stage) = event.get("stage") {
        trace["stage"] = stage.clone();
    }
    trace["updatedAt"] = json!(timestamp);
    trace
        .as_object_mut()
        .unwrap()
        .entry("modelOutputs")
        .or_insert(json!([]));
    let phases = trace["modelOutputs"].as_array_mut().unwrap();
    let index = phases
        .iter()
        .position(|phase| phase["id"] == id)
        .unwrap_or_else(|| {
            phases.push(json!({"id": id, "content": "", "reasoning": "", "startedAt": timestamp}));
            phases.len() - 1
        });
    let phase = &mut phases[index];
    for key in ["stage", "label", "status"] {
        if let Some(value) = event.get(key) {
            phase[key] = value.clone();
        }
    }
    if event["status"] == "completed" {
        phase["completedAt"] = json!(timestamp);
    }
    phase["updatedAt"] = json!(timestamp);
    for (delta, target) in [("delta", "content"), ("reasoning_delta", "reasoning")] {
        if let Some(text) = event[delta].as_str() {
            phase[target] = json!(format!("{}{text}", str_field(phase, target)));
        }
    }
    if let Some(call) = event.get("tool_call").filter(|call| call.is_object()) {
        phase
            .as_object_mut()
            .unwrap()
            .entry("toolCalls")
            .or_insert(json!([]));
        upsert(phase["toolCalls"].as_array_mut().unwrap(), call.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::super::chat::truncate;
    use super::*;

    #[test]
    fn streamed_reasoning_logprobs_and_tools_survive_persistence() {
        let deltas = normalized_deltas(
            &json!({"delta": {"content": "Hello world", "reasoning_content": "Think"},
            "logprobs": {"content": [{"token": "Hello", "logprob": -0.1}, {"token": " world", "logprob": -1.2}]}}),
        );
        let mut chunks = deltas
            .into_iter()
            .map(|delta| format!("data: {}\n\n", json!({"choices": [{"delta": delta}]})))
            .collect::<Vec<_>>();
        chunks.push(format!("data: {}\n\n", json!({"type": "tool_event", "tool_call": {"id": "call", "name": "calculator__calculate", "status": "completed"}})));
        let output = parse_output(&chunks);
        assert_eq!(output["content"], "Hello world");
        assert_eq!(output["reasoning"], "Think");
        assert_eq!(output["logprobs"].as_array().unwrap().len(), 2);
        assert_eq!(output["toolCalls"][0]["id"], "call");
        assert_eq!(output["parts"][0]["type"], "reasoning");
    }

    #[test]
    fn tag_fragments_and_unicode_are_parsed_without_byte_truncation() {
        let chunks = ["Visible <Thi", "nk>考える</Think> café"].map(|text| {
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": text}}]})
            )
        });
        let output = parse_output(&chunks);
        assert_eq!(output["content"], "Visible  café");
        assert_eq!(output["reasoning"], "考える");
        assert_eq!(truncate("ééé", 2), "éé");
    }

    #[test]
    fn replay_parser_accepts_crlf_and_multiline_json() {
        let payloads =
            sse_payloads("data: {\r\ndata: \"choices\": []\r\ndata: }\r\n\r\ndata: [DONE]\r\n\r\n");
        assert_eq!(payloads.len(), 2);
        assert!(serde_json::from_str::<Value>(&payloads[0]).is_ok());
        assert_eq!(payloads[1], "[DONE]");
    }

    #[test]
    fn revision_trace_keeps_phase_output_and_final_content() {
        let chunks = [
            json!({"type": "revision_model_output", "phase_id": "draft", "stage": "draft", "label": "First draft", "delta": "early", "timestamp": 1}),
            json!({"type": "revision_event", "output": {
                "operation": "commit_final", "event_id": "commit", "content": "final", "stage": "commit", "final": true, "timestamp": 2,
            }}),
        ].map(|event| format!("data: {event}\n\n"));
        let output = parse_output(&chunks);
        assert_eq!(output["content"], "final");
        assert_eq!(
            output["revisionTrace"]["modelOutputs"][0]["content"],
            "early"
        );
        assert_eq!(output["revisionTrace"]["committed"], true);
        assert!(output["toolCalls"].as_array().unwrap().is_empty());
    }

    #[test]
    fn actual_mcp_draft_events_and_historical_traces_replay_the_same_content() {
        let result =
            json!({"operation":"commit_final","content":"final","final":true,"timestamp":2});
        for call in [
            json!({"serverId":"builtin","toolName":"commit_final","name":"builtin__commit_final","output":result}),
            json!({"packId":"draft_editor","name":"draft_editor__commit_final","output":result}),
        ] {
            let output = parse_output(&[format!(
                "data: {}\n\n",
                json!({"type":"tool_event","tool_call":call})
            )]);
            assert_eq!(output["content"], "final");
            assert_eq!(output["revisionTrace"]["committed"], true);
            assert!(output["toolCalls"].as_array().unwrap().is_empty());
        }
    }
}
