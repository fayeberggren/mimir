use super::super::AvailableTool;
use super::super::builtin::schema::{DEFAULT_TOOL_NAMES, DRAFT_TOOL_NAMES};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Scope {
    #[serde(default = "default_tools")]
    use_default_tools: bool,
    #[serde(default)]
    tools: Vec<ToolId>,
    #[serde(default)]
    servers: Vec<String>,
}

fn default_tools() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolId {
    server: String,
    name: String,
}

pub(super) fn validate_scope(scope: &Value) -> Result<()> {
    let scope: Scope = serde_json::from_value(scope.clone()).context("Invalid MCP tool scope")?;
    if scope
        .tools
        .iter()
        .any(|tool| tool.server.is_empty() || tool.name.is_empty())
        || scope.servers.iter().any(String::is_empty)
    {
        bail!("MCP server and tool identities must not be empty");
    }
    Ok(())
}

pub(super) fn select(
    available: Vec<AvailableTool>,
    scope: &Value,
    revision_mode: bool,
) -> Result<BTreeMap<String, AvailableTool>> {
    validate_scope(scope)?;
    let scope: Scope = serde_json::from_value(scope.clone()).context("Invalid MCP tool scope")?;
    let mut wanted = scope
        .tools
        .into_iter()
        .map(|id| (id.server, id.name))
        .collect::<BTreeSet<_>>();
    let servers = scope.servers.into_iter().collect::<BTreeSet<_>>();
    wanted.extend(
        available
            .iter()
            .filter(|item| servers.contains(&item.server))
            .map(|item| (item.server.clone(), item.tool.name.to_string())),
    );
    if scope.use_default_tools {
        wanted.extend(
            DEFAULT_TOOL_NAMES
                .iter()
                .map(|name| ("builtin".to_owned(), (*name).to_owned())),
        );
    }
    if revision_mode {
        wanted.extend(
            DRAFT_TOOL_NAMES
                .iter()
                .map(|name| ("builtin".to_owned(), (*name).to_owned())),
        );
    }
    let mut selected = BTreeMap::new();
    for item in available {
        if wanted.remove(&(item.server.clone(), item.tool.name.to_string())) {
            let name = model_name(&item.server, &item.tool.name);
            if selected.insert(name.clone(), item).is_some() {
                bail!("MCP tools produce a duplicate model function name: {name}");
            }
        }
    }
    if let Some((server, name)) = wanted.first() {
        bail!("Selected MCP tool is unavailable: {server}/{name}");
    }
    Ok(selected)
}

pub(super) fn model_name(server: &str, tool: &str) -> String {
    let readable = format!("{server}__{tool}")
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if server == "builtin" && readable.len() <= 64 && readable == format!("{server}__{tool}") {
        return readable;
    }
    // Hash the two identities separately from their readable representation so
    // Unicode, truncation, and names containing separators cannot collide.
    let mut digest = Sha256::new();
    digest.update(server.as_bytes());
    digest.update([0]);
    digest.update(tool.as_bytes());
    format!(
        "{}__{}",
        &readable[..readable.len().min(48)],
        &hex::encode(digest.finalize())[..12]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_names_preserve_identity_under_unicode_separator_and_length_normalization() {
        assert_eq!(model_name("builtin", "calculate"), "builtin__calculate");
        assert_ne!(model_name("a__b", "c"), model_name("a", "b__c"));
        assert_ne!(model_name("a/b", "c"), model_name("a_b", "c"));
        assert_ne!(model_name("s", "工具"), model_name("s", "__"));
        let name = model_name(&"s".repeat(100), &"t".repeat(100));
        assert!(name.len() <= 64);
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        );
    }

    #[test]
    fn scope_defaults_and_explicit_selection_are_independent() {
        let scope: Scope = serde_json::from_value(
            serde_json::json!({"tools":[{"server":"remote","name":"lookup"}]}),
        )
        .unwrap();
        assert!(scope.use_default_tools);
        assert_eq!(scope.tools.len(), 1);
        let scope: Scope =
            serde_json::from_value(serde_json::json!({"useDefaultTools":false,"tools":[]}))
                .unwrap();
        assert!(!scope.use_default_tools);
        assert!(scope.tools.is_empty());
        assert!(serde_json::from_value::<Scope>(serde_json::json!({"enabledPackIds":[]})).is_err());
    }
}
