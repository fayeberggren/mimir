"""Exercise phase orchestration against the smoke server's LM Studio fixture."""

import json
import sys
from urllib.error import HTTPError
from urllib.request import Request, urlopen


BASE, TOKEN = sys.argv[1:]
HEADERS = {"Origin": BASE, "Authorization": f"Bearer {TOKEN}"}


def request(path, body=None, method=None, headers=None):
    data = None if body is None else json.dumps(body).encode()
    outgoing = {**HEADERS, **(headers or {})}
    if data is not None:
        outgoing["Content-Type"] = "application/json"
    try:
        with urlopen(Request(BASE + path, data=data, method=method, headers=outgoing), timeout=30) as response:
            return response.headers, response.read().decode()
    except HTTPError as error:
        raise AssertionError(f"{method or ('POST' if body is not None else 'GET')} {path}: HTTP {error.code}: {error.read().decode()}") from error


def api(path, body=None, method=None):
    return json.loads(request(path, body, method)[1])


def create_chat(chat_id, prompt):
    graph = {
        "version": 1, "rootId": "root", "leafId": "user", "selections": {"root": "user"},
        "nodes": {
            "root": {"id": "root", "role": "system", "content": "", "parentId": None, "children": ["user"]},
            "user": {"id": "user", "role": "user", "content": prompt, "parentId": "root", "children": []},
        },
    }
    return api(f"/api/chats/{chat_id}", {"title": chat_id, "graph": graph}, "PUT")


def workflow(chat_id, mode, expected_phases, expected_answer, **options):
    prompt = f"Smoke phase workflow {mode} request."
    create_chat(chat_id, prompt)
    submitted = api("/api/tasks/generate", {
        "model": "stub-model", "prompt": prompt, "messages": [{"role": "user", "content": prompt}],
        "chat_id": chat_id, "parent_user_node_id": "user", "max_tokens": 128,
        "tool_scope": {"useDefaultTools": False, "tools": []}, **options,
    })
    task_id = submitted["task_id"]
    headers, full_stream = request(f"/api/tasks/{task_id}/stream")
    assert headers.get_content_type() == "text/event-stream", headers
    frames = [frame + "\n\n" for frame in full_stream.split("\n\n") if frame]
    assert frames[-1] == "data: [DONE]\n\n", frames
    assert frames.count("data: [DONE]\n\n") == 1, frames
    events = [json.loads(frame.removeprefix("data: ").strip()) for frame in frames[:-1]]
    assert not any("error" in event for event in events), events
    phase_events = [event for event in events if event.get("type") == "revision_model_output"]
    phase_ids = list(dict.fromkeys(event["phase_id"] for event in phase_events))
    assert phase_ids == expected_phases, phase_ids
    for phase_id in phase_ids:
        phase = [event for event in phase_events if event["phase_id"] == phase_id]
        assert phase[0]["status"] == "streaming", phase
        assert [event["status"] for event in phase if event["status"] != "streaming"] == ["completed"], phase
        assert "".join(event.get("delta", "") for event in phase), phase
        assert "".join(event.get("reasoning_delta", "") for event in phase) == f"Reasoning for {phase_id}.", phase
        assert all(event["mode"] == mode for event in phase), phase

    waited = api(f"/api/tasks/{task_id}/wait")
    snapshot = api(f"/api/tasks/{task_id}")
    assert waited["status"] == snapshot["status"] == "completed", (waited, snapshot)
    assert snapshot["finalized"] is True, snapshot
    assert snapshot["chunkCount"] == len(frames), snapshot
    result = waited["result"]
    assert result == snapshot["result"], (waited, snapshot)
    assert result["content"] == expected_answer, result
    assert result["reasoning"] == "", result
    trace = result["revisionTrace"]
    assert trace["mode"] == mode and trace["committed"] is True, trace
    assert trace["stage"] == "commit", trace
    assert trace["currentDraft"] == trace["finalContent"] == expected_answer, trace
    outputs = trace["modelOutputs"]
    assert [output["id"] for output in outputs] == expected_phases, outputs
    for output in outputs:
        streamed = [event for event in phase_events if event["phase_id"] == output["id"]]
        assert output["content"] == "".join(event.get("delta", "") for event in streamed), output
        assert output["reasoning"] == "".join(event.get("reasoning_delta", "") for event in streamed), output
        assert output["status"] == "completed", output
        assert output["startedAt"] <= output["completedAt"], output
    assert trace["events"][-1]["operation"] == "commit_final", trace
    revision_records = [event["output"] for event in events if event.get("type") == "revision_event"]
    assert revision_records and revision_records[-1]["operation"] == "commit_final", events
    assert all(record["event_id"] and isinstance(record["timestamp"], int) for record in revision_records), revision_records
    assert all(record["mode"] == mode for record in revision_records), revision_records
    # Progress updates share an event ID. The trace retains its latest payload
    # in the order each logical event first appeared.
    latest_records = {record["event_id"]: record for record in revision_records}
    logical_events = []
    latest_issues = {}
    for record in latest_records.values():
        event = {"id": record["event_id"], **{
            key: record[key] for key in ["operation", "stage", "timestamp", "summary", "patch"]
        }}
        if "change_summary" in record:
            event["changeSummary"] = record["change_summary"]
        logical_events.append(event)
    for record in revision_records:
        latest_issues.update({issue["id"]: issue for issue in record.get("issues", [])})
    assert trace["events"] == logical_events, (logical_events, trace)
    assert trace["issues"] == list(latest_issues.values()), (latest_issues, trace)
    final = revision_records[-1]
    assert final["final"] is True and final["content"] == expected_answer, final
    assert final["patch"] == [{"op": "replace", "path": "/content", "value": expected_answer}], final
    assert trace["changeSummary"] == final["change_summary"], (final, trace)
    # The fixture never requests a tool. Phase orchestration emits app events.
    assert result["toolCalls"] == [], result["toolCalls"]
    assert not any(event.get("type") == "tool_event" for event in events), events

    for offset in [0, 3, len(frames) - 1, len(frames)]:
        _, replay = request(f"/api/tasks/{task_id}/stream", headers={"X-Chunk-Offset": str(offset)})
        assert replay == "".join(frames[offset:]), (offset, replay)

    by_chat = api(f"/api/tasks/by-chat/{chat_id}")
    assert by_chat["found"] is True and by_chat["id"] == task_id, by_chat
    chat = api(f"/api/chats/{chat_id}")
    assistants = [node for node in chat["graph"]["nodes"].values() if node.get("role") == "assistant"]
    assert len(assistants) == 1, chat
    assistant = assistants[0]
    assert assistant["parentId"] == "user" and chat["graph"]["leafId"] == assistant["id"], chat
    assert chat["graph"]["nodes"]["user"]["children"] == [assistant["id"]], chat
    assert assistant["content"] == result["content"], assistant
    assert assistant["revisionTrace"] == trace, assistant
    assert assistant.get("toolCalls", []) == result["toolCalls"], assistant
    # Replay and result retrieval must not append another assistant node.
    assert api(f"/api/chats/{chat_id}") == chat
    return assistant


revision = workflow(
    "smoke-revision-workflow", "live_revision", ["draft", "review", "final"],
    "Revised answer.", revision_mode=True,
)
assert revision["revisionTrace"]["modelOutputs"][0]["content"] == "Revision draft answer.", revision
assert revision["revisionTrace"]["issues"][0]["label"] == "clarity", revision

plan = api("/api/chat/generate-research-plan", {
    "model": "stub-model", "message": "Smoke phase workflow research request.",
})
assert plan["title"] == "Workflow research", plan
assert plan["query"] == "Smoke phase workflow research", plan
assert plan["tasks"] == [
    {"id": "find_primary_evidence", "label": "Find primary evidence"},
    {"id": "check_facts", "label": "Verify the evidence"},
], plan
assert plan["workflow"] == plan["tasks"], plan
assert plan["sourceClasses"] == ["official", "primary"], plan
assert plan["deliverables"] == ["final_answer", "caveats"], plan
assert not {"header", "steps", "source_classes"}.intersection(plan), plan

research = workflow(
    "smoke-research-workflow", "research", [
        "research_plan", "research_evidence", "research_verify", "research_draft",
        "research_review_1", "research_revise_1", "research_review_2",
    ], "Research answer with the retrieval limitation preserved.", job_type="research",
    research={
        "header": plan["title"], "query": plan["query"], "steps": plan["tasks"],
        "source_classes": plan["sourceClasses"], "deliverables": plan["deliverables"],
    },
)
research_parts = [part for part in research["parts"] if part.get("type") == "research"]
assert len(research_parts) == 1, research
metadata = research_parts[0]
assert metadata["status"] == "completed" and metadata["title"] == plan["title"], metadata
assert metadata["tasks"] == plan["tasks"] and metadata["sourceClasses"] == plan["sourceClasses"], metadata
assert metadata["query"] == plan["query"] and metadata["deliverables"] == plan["deliverables"], metadata
assert not {"header", "steps", "source_classes"}.intersection(metadata), metadata
assert "passed final review" in research["revisionTrace"]["changeSummary"], research
assert [part["content"] for part in research["parts"] if part.get("type") == "text"] == [research["content"]], research

print("[smoke] Revision/research phases, replay, planner aliases, and persisted results passed")
