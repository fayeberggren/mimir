use anyhow::{Context, Result};
use rmcp::model::Tool;

pub const DEFAULT_TOOL_NAMES: &[&str] = &[
    "chat_notes",
    "todo_list",
    "calculate",
    "calculate_batch",
    "run_command",
    "read_file",
    "change_working_directory",
    "directory_tree",
    "edit_file",
    "get_working_directory",
    "list_directory",
    "test_internet_connection",
    "inspect_local_ecosystem",
    "get_weather",
    "fetch_url",
    "open_result",
    "related_results",
    "search_status",
    "search_web",
];
pub const DRAFT_TOOL_NAMES: &[&str] = &[
    "create_draft",
    "annotate_issue",
    "replace_text",
    "insert_after",
    "delete_text",
    "commit_final",
];

pub fn tools() -> Result<Vec<Tool>> {
    serde_json::from_str(include_str!("tools.json"))
        .context("Invalid built-in MCP tool definitions")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    #[test]
    fn standard_definitions_cover_every_domain_without_custom_execution_fields() {
        let tools = tools().unwrap();
        let names = tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<BTreeSet<_>>();
        assert_eq!(names.len(), 28);
        for name in DEFAULT_TOOL_NAMES.iter().chain(DRAFT_TOOL_NAMES) {
            assert!(names.contains(*name));
        }
        for tool in tools {
            let value = serde_json::to_value(tool).unwrap();
            assert_eq!(value["inputSchema"]["type"], "object");
            assert_eq!(value["inputSchema"]["additionalProperties"], false);
            for field in [
                "executor",
                "native",
                "policy",
                "selection",
                "packId",
                "alwaysVisible",
            ] {
                assert!(value.get(field).is_none(), "{field}");
            }
        }
        assert!(!names.contains("search_tool_catalog"));
        assert!(!names.contains("load_tool_definitions"));
    }

    #[test]
    fn edit_and_cli_schemas_retain_version_and_resource_bounds() {
        let definitions: Value = serde_json::from_str(include_str!("tools.json")).unwrap();
        let tool = |name: &str| {
            definitions
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap()
        };
        assert_eq!(
            tool("edit_file")["inputSchema"]["required"],
            json!(["path", "operation", "expected_version"])
        );
        assert_eq!(
            tool("run_command")["inputSchema"]["properties"]["timeout_ms"]["maximum"],
            60000
        );
        assert_eq!(
            tool("run_command")["inputSchema"]["properties"]["max_output_chars"]["maximum"],
            200000
        );
    }
}
