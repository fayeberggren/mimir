use super::{
    chat::{build_messages, extract_json, prompt_excerpt, str_field, truncate},
    stream::{Phase, generate, phase_event},
    tasks::Task,
};
use crate::{AppState, storage::now_ms};
use anyhow::{Result, bail};
use serde_json::{Value, json};

struct RevisionEvent<'a> {
    id: &'a str,
    operation: &'a str,
    stage: &'a str,
    content: &'a str,
    summary: &'a str,
    issues: &'a [Value],
    final_output: bool,
    change_summary: &'a str,
    mode: &'a str,
}

fn revision_event(task: &Task, event: RevisionEvent<'_>) {
    let RevisionEvent {
        id,
        operation,
        stage,
        content,
        summary,
        issues,
        final_output,
        change_summary,
        mode,
    } = event;
    let mut output = json!({
        "operation": operation, "stage": stage, "timestamp": now_ms(), "content": content,
        "summary": summary, "event_id": id, "mode": mode,
        "patch": [{"op": "replace", "path": "/content", "value": content}],
    });
    if final_output {
        output["final"] = json!(true);
    }
    if !change_summary.is_empty() {
        output["change_summary"] = json!(change_summary);
    }
    if !issues.is_empty() {
        output["issues"] = json!(issues);
    }
    task.emit(json!({"type": "tool_event", "event": "completed", "tool_call": {
        "id": format!("{}_revision_{id}", task.id), "name": format!("draft_editor__{operation}"),
        "canonicalId": format!("draft_editor/{operation}"), "title": "Draft Editor", "packId": "draft_editor",
        "executor": "native", "riskTier": "read", "approvalMode": "auto", "status": "completed",
        "input": {}, "output": output, "modelOutput": summary,
    }}));
}

async fn generate_phase(
    state: &AppState,
    task: &Task,
    messages: Vec<Value>,
    max_tokens: i64,
    phase: Phase<'_>,
) -> Result<String> {
    task.emit(phase_event(&phase, "streaming"));
    let result = generate(state, task, messages, max_tokens, Some(&phase)).await;
    task.emit(phase_event(
        &phase,
        if result.is_ok() {
            "completed"
        } else if task.cancel.is_cancelled() {
            "cancelled"
        } else {
            "failed"
        },
    ));
    result
}

fn append_message(mut messages: Vec<Value>, role: &str, content: String) -> Vec<Value> {
    messages.push(json!({"role": role, "content": content}));
    messages
}

fn with_draft(messages: &[Value], draft: &str, instruction: String) -> Vec<Value> {
    append_message(
        append_message(messages.to_vec(), "assistant", draft.to_owned()),
        "user",
        instruction,
    )
}

const REVIEW_SCHEMA: &str = "Return JSON only with this shape: {\"issues\":[{\"label\":\"...\",\"severity\":\"low|medium|high|none\",\"span\":\"optional short span\",\"note\":\"user-visible review note\",\"recommended_action\":\"targeted edit\"}]}. If there are no material issues, return one issue with label \"none\" and severity \"none\". Do not include private reasoning.";

fn review_issues(review: &str) -> Vec<Value> {
    let source = extract_json(review).unwrap_or(Value::Null);
    let raw = if let Some(issues) = source.as_array().or_else(|| source["issues"].as_array()) {
        issues.clone()
    } else if source.is_object() && source.get("issues").is_none() {
        vec![source]
    } else {
        vec![]
    };
    let mut issues = raw.iter().filter(|issue| issue.is_object()).take(3).enumerate().map(|(index, issue)| {
        let note = ["note", "summary", "text", "recommended_action"].iter().map(|key| str_field(issue, key))
            .find(|value| !value.is_empty()).unwrap_or("Review the draft for clarity and correctness.");
        json!({"id": issue["id"].as_str().unwrap_or(&format!("issue_{}", index + 1)),
            "label": issue["label"].as_str().unwrap_or("review"), "severity": issue["severity"].as_str().unwrap_or("medium"),
            "span": str_field(issue, "span"), "note": note,
            "recommended_action": issue["recommended_action"].as_str().filter(|action| !action.is_empty()).unwrap_or(note),
            "timestamp": now_ms()})
    }).collect::<Vec<_>>();
    if issues.is_empty() {
        let empty = review.trim().is_empty();
        issues.push(json!({"id": "issue_1", "label": if empty { "none" } else { "review" },
            "severity": if empty { "none" } else { "medium" }, "span": "",
            "note": if empty { "No material issues found.".to_owned() } else { truncate(review.trim(), 600) },
            "recommended_action": if empty { "Finalize the draft." } else { "Revise the draft using this review note." },
            "timestamp": now_ms()}));
    }
    issues
}

fn material_issues(issues: &[Value]) -> bool {
    issues
        .iter()
        .any(|issue| issue["label"] != "none" && issue["severity"] != "none")
}

fn review_notes(issues: &[Value]) -> String {
    if issues.is_empty() {
        return "- none: No material issues found. Finalize the draft.".to_owned();
    }
    issues
        .iter()
        .map(|issue| {
            format!(
                "- {} ({}): {} Action: {}",
                str_field(issue, "label"),
                str_field(issue, "severity"),
                str_field(issue, "note"),
                str_field(issue, "recommended_action")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) async fn run_revision(state: &AppState, task: &Task) -> Result<()> {
    let messages = build_messages(&task.request);
    let max_tokens = task.request["max_tokens"].as_i64().unwrap_or(8192);
    let mode = "live_revision";
    revision_event(
        task,
        RevisionEvent {
            id: "draft",
            operation: "create_draft",
            stage: "draft",
            content: "",
            summary: "Drafting a first pass.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let draft_messages = append_message(messages.clone(), "system",
        "Transparent revision mode is active. Produce a complete first draft for the user's latest request. This draft will be reviewed and revised before the final answer is shown. Return only the draft answer; do not mention revision mode, drafts, review steps, hidden reasoning, or internal analysis.".to_owned());
    let draft = generate_phase(
        state,
        task,
        draft_messages,
        max_tokens,
        Phase {
            id: "draft",
            stage: "draft",
            label: "First draft",
            mode,
        },
    )
    .await?;
    if draft.is_empty() {
        bail!("Revision mode draft generation produced no content");
    }
    revision_event(
        task,
        RevisionEvent {
            id: "draft",
            operation: "create_draft",
            stage: "draft",
            content: &draft,
            summary: "Created a working draft.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    revision_event(
        task,
        RevisionEvent {
            id: "review",
            operation: "annotate_issue",
            stage: "review",
            content: &draft,
            summary: "Reviewing the draft.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let review_messages = with_draft(
        &messages,
        &draft,
        format!(
            "Review the draft below for the user's request. Use 1 to 3 concrete notes. {REVIEW_SCHEMA}\n\nDraft:\n{}",
            prompt_excerpt(&draft, 16000)
        ),
    );
    let review = generate_phase(
        state,
        task,
        review_messages,
        (max_tokens / 4).clamp(256, 1024),
        Phase {
            id: "review",
            stage: "review",
            label: "Review output",
            mode,
        },
    )
    .await?;
    let issues = review_issues(&review);
    revision_event(
        task,
        RevisionEvent {
            id: "review",
            operation: "annotate_issue",
            stage: "review",
            content: &draft,
            summary: "Reviewed the draft.",
            issues: &issues,
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    revision_event(
        task,
        RevisionEvent {
            id: "revise",
            operation: "replace_text",
            stage: "revise",
            content: &draft,
            summary: "Revising the draft.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let final_messages = with_draft(
        &messages,
        &draft,
        format!(
            "Revise the draft using the review notes. Return only the final answer for the user. Do not mention the draft, the review process, hidden reasoning, or internal analysis.\n\nReview notes:\n{}\n\nDraft:\n{}",
            prompt_excerpt(&review_notes(&issues), 6000),
            prompt_excerpt(&draft, 20000)
        ),
    );
    let answer = generate_phase(
        state,
        task,
        final_messages,
        max_tokens,
        Phase {
            id: "final",
            stage: "revise",
            label: "Final answer output",
            mode,
        },
    )
    .await?;
    let answer = if answer.is_empty() { &draft } else { &answer };
    let summary = if material_issues(&issues) {
        "Reviewed the draft and applied refinements before finalizing."
    } else {
        "Reviewed the draft and finalized it without material changes."
    };
    revision_event(
        task,
        RevisionEvent {
            id: "commit",
            operation: "commit_final",
            stage: "commit",
            content: answer,
            summary: "Committed the final answer.",
            issues: &issues,
            final_output: true,
            change_summary: summary,
            mode,
        },
    );
    Ok(())
}

fn research_workflow(research: &Value) -> String {
    let steps = research["workflow"]
        .as_array()
        .map(|steps| {
            steps
                .iter()
                .filter_map(|step| {
                    let label = step
                        .as_str()
                        .unwrap_or_else(|| step["label"].as_str().unwrap_or(str_field(step, "id")))
                        .trim();
                    (!label.is_empty()).then(|| format!("- {label}"))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if steps.is_empty() {
        "- Plan\n- Gather evidence\n- Verify\n- Draft\n- Review and refine\n- Final response"
            .to_owned()
    } else {
        steps.join("\n")
    }
}

pub(super) async fn run_research(state: &AppState, task: &Task) -> Result<()> {
    let base = build_messages(&task.request);
    let research = &task.request["research"];
    let max_tokens = task.request["max_tokens"].as_i64().unwrap_or(8192);
    let review_tokens = (max_tokens / 4).clamp(512, 2048);
    let mode = "research";
    let query = str_field(research, "query").trim();
    let query = if query.is_empty() {
        "the user's latest research request"
    } else {
        query
    };
    revision_event(
        task,
        RevisionEvent {
            id: "setup",
            operation: "research_setup",
            stage: "plan",
            content: "",
            summary: "Started the research workflow.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let plan_messages = append_message(
        base.clone(),
        "system",
        format!(
            "Research workflow step 1: plan the work for the user's latest request.\nQuery: {}\n\nWorkflow:\n{}\n\nReturn a compact research plan with the key subquestions, source targets, likely searches, verification criteria, and any assumptions that must be checked. Do not answer the user yet.",
            prompt_excerpt(query, 4000),
            research_workflow(research)
        ),
    );
    let plan = generate_phase(
        state,
        task,
        plan_messages,
        review_tokens,
        Phase {
            id: "research_plan",
            stage: "plan",
            label: "Research plan",
            mode,
        },
    )
    .await?;
    let plan = if plan.is_empty() {
        "No separate research plan was produced.".to_owned()
    } else {
        plan
    };
    revision_event(
        task,
        RevisionEvent {
            id: "plan",
            operation: "research_plan",
            stage: "plan",
            content: &plan,
            summary: "Built a research plan.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let sources = research.get("source_classes").or_else(|| research.get("sourceClasses")).and_then(Value::as_array)
        .map(|sources| sources.iter().filter_map(Value::as_str).filter(|source| !source.is_empty()).collect::<Vec<_>>().join(", "))
        .filter(|sources| !sources.is_empty()).unwrap_or_else(|| "web, academic, official, primary, regulator, standards, original dataset, and peer-reviewed sources where available".to_owned());
    let evidence_messages = append_message(
        base.clone(),
        "system",
        format!(
            "Research workflow step 2: gather evidence for the user's request.\nUse available retrieval tools when they exist. If no retrieval tools are available, state that clearly and use only the conversation context instead of fabricating sources.\nPrefer these source classes: {sources}.\n\nResearch plan:\n{}\n\nReturn evidence notes only: sources consulted, source reliability, important facts, quotes or figures that need citation, gaps, contradictions, and links or source identifiers actually retrieved. Do not write the final answer yet.",
            prompt_excerpt(&plan, 12000)
        ),
    );
    let evidence = generate_phase(
        state,
        task,
        evidence_messages,
        max_tokens,
        Phase {
            id: "research_evidence",
            stage: "research",
            label: "Evidence gathering",
            mode,
        },
    )
    .await?;
    let evidence = if evidence.is_empty() {
        "No evidence notes were produced.".to_owned()
    } else {
        evidence
    };
    revision_event(
        task,
        RevisionEvent {
            id: "evidence",
            operation: "research_evidence",
            stage: "research",
            content: &evidence,
            summary: "Gathered evidence.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let verify_messages = append_message(
        base.clone(),
        "system",
        format!(
            "Research workflow step 3: verify the evidence before drafting.\nCross-check dates, numbers, named entities, causal claims, and anything likely to have changed recently. Prefer primary or official sources over summaries. Flag unresolved conflicts instead of smoothing them over.\n\nResearch plan:\n{}\n\nEvidence notes:\n{}\n\nUse 1 to 4 concrete issues. {REVIEW_SCHEMA}",
            prompt_excerpt(&plan, 8000),
            prompt_excerpt(&evidence, 18000)
        ),
    );
    let verification = generate_phase(
        state,
        task,
        verify_messages,
        review_tokens,
        Phase {
            id: "research_verify",
            stage: "verify",
            label: "Verification",
            mode,
        },
    )
    .await?;
    let verification_issues = review_issues(&verification);
    revision_event(
        task,
        RevisionEvent {
            id: "verify",
            operation: "research_verify",
            stage: "verify",
            content: &evidence,
            summary: "Verified the evidence.",
            issues: &verification_issues,
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let draft_messages = append_message(
        base.clone(),
        "system",
        format!(
            "Research workflow step 4: write the user-facing answer from the verified evidence.\nReturn only the answer for the user. Do not mention drafts, internal workflow, hidden reasoning, or review passes. Cite retrieved sources inline for non-trivial claims when source identifiers or links are available. State caveats and unresolved conflicts clearly.\n\nResearch plan:\n{}\n\nEvidence notes:\n{}\n\nVerification notes:\n{}",
            prompt_excerpt(&plan, 6000),
            prompt_excerpt(&evidence, 20000),
            prompt_excerpt(&review_notes(&verification_issues), 8000)
        ),
    );
    let mut answer = generate_phase(
        state,
        task,
        draft_messages,
        max_tokens,
        Phase {
            id: "research_draft",
            stage: "draft",
            label: "Answer draft",
            mode,
        },
    )
    .await?;
    if answer.is_empty() {
        bail!("Research workflow produced no answer draft");
    }
    revision_event(
        task,
        RevisionEvent {
            id: "draft",
            operation: "create_draft",
            stage: "draft",
            content: &answer,
            summary: "Drafted the answer.",
            issues: &[],
            final_output: false,
            change_summary: "",
            mode,
        },
    );
    let mut last_issues = verification_issues.clone();
    let mut review_passed = false;
    for iteration in 1..=2 {
        let prompt = format!(
            "Research workflow step 5: review the answer before it is shown to the user. This is review pass {iteration}. Check whether the answer is complete, source-grounded, directly answers the request, cites available evidence, avoids unsupported claims, and preserves caveats.\n\nAnswer draft:\n{}\n\nEvidence notes:\n{}\n\nVerification notes:\n{}\n\n{REVIEW_SCHEMA}",
            prompt_excerpt(&answer, 18000),
            prompt_excerpt(&evidence, 14000),
            prompt_excerpt(&review_notes(&verification_issues), 6000)
        );
        let id = format!("research_review_{iteration}");
        let label = if iteration == 1 {
            "Final review".to_owned()
        } else {
            format!("Final review pass {iteration}")
        };
        let review = generate_phase(
            state,
            task,
            with_draft(&base, &answer, prompt),
            review_tokens,
            Phase {
                id: &id,
                stage: "review",
                label: &label,
                mode,
            },
        )
        .await?;
        last_issues = review_issues(&review);
        revision_event(
            task,
            RevisionEvent {
                id: &format!("review_{iteration}"),
                operation: "research_review",
                stage: "review",
                content: &answer,
                summary: "Reviewed the answer draft.",
                issues: &last_issues,
                final_output: false,
                change_summary: "",
                mode,
            },
        );
        if !material_issues(&last_issues) {
            review_passed = true;
            break;
        }
        let prompt = format!(
            "Research workflow step 5: revise the answer using the review notes. Return only the revised user-facing answer. Preserve useful citations, caveats, and directness. Do not mention the review process.\n\nReview notes:\n{}\n\nVerification notes:\n{}\n\nEvidence notes:\n{}\n\nCurrent answer:\n{}",
            prompt_excerpt(&review_notes(&last_issues), 8000),
            prompt_excerpt(&review_notes(&verification_issues), 6000),
            prompt_excerpt(&evidence, 14000),
            prompt_excerpt(&answer, 18000)
        );
        let id = format!("research_revise_{iteration}");
        let label = if iteration == 1 {
            "Refined answer".to_owned()
        } else {
            format!("Refined answer pass {iteration}")
        };
        let revised = generate_phase(
            state,
            task,
            with_draft(&base, &answer, prompt),
            max_tokens,
            Phase {
                id: &id,
                stage: "revise",
                label: &label,
                mode,
            },
        )
        .await?;
        if !revised.is_empty() {
            answer = revised;
        }
        revision_event(
            task,
            RevisionEvent {
                id: &format!("revise_{iteration}"),
                operation: "replace_text",
                stage: "revise",
                content: &answer,
                summary: "Refined the answer.",
                issues: &[],
                final_output: false,
                change_summary: "",
                mode,
            },
        );
    }
    let summary = if review_passed {
        "Research workflow completed and the answer passed final review."
    } else {
        "Research workflow completed and the answer was finalized after the review budget."
    };
    revision_event(
        task,
        RevisionEvent {
            id: "commit",
            operation: "commit_final",
            stage: "commit",
            content: &answer,
            summary: "Committed the final research answer.",
            issues: &last_issues,
            final_output: true,
            change_summary: summary,
            mode,
        },
    );
    Ok(())
}
