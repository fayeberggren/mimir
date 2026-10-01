//! Convert persisted selections from the removed pack format into MCP selections.
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub fn migrate_scope(scope: &Value, server_ids: &[String]) -> (Value, Vec<String>) {
    let legacy = scope.is_array()
        || scope.get("enabledPackIds").is_some()
        || scope.get("useDefaultPacks").is_some();
    if !legacy {
        return (scope.clone(), Vec::new());
    }
    let explicit = scope.is_array() || scope["enabledPackIds"].is_array();
    if scope["useDefaultPacks"].as_bool().unwrap_or(!explicit) {
        return (
            json!({"useDefaultTools":true,"tools":[],"servers":[]}),
            Vec::new(),
        );
    }
    let builtin: BTreeMap<String, Vec<String>> = serde_json::from_str(include_str!(
        "../../../frontend/js/services/legacy-tool-scope.json"
    ))
    .expect("Bundled selection migration map must be valid JSON");
    let mut tools = BTreeSet::new();
    let mut servers = BTreeSet::new();
    let mut warnings = BTreeSet::new();
    let packs = scope
        .as_array()
        .or_else(|| scope["enabledPackIds"].as_array());
    for pack in packs.into_iter().flatten().filter_map(Value::as_str) {
        if let Some(names) = builtin.get(pack) {
            tools.extend(names.iter().cloned());
            continue;
        }
        let matches = server_ids
            .iter()
            .filter(|server| format!("mcp_{}", legacy_server_name(server)) == pack)
            .collect::<Vec<_>>();
        if let [server] = matches.as_slice() {
            servers.insert((*server).clone());
        } else {
            warnings.insert(format!(
                "The previous tool selection '{pack}' could not be migrated. Configure an MCP server and select its tools to replace it."
            ));
        }
    }
    (
        json!({"useDefaultTools":false,"tools":tools.into_iter().map(|name|json!({"server":"builtin","name":name})).collect::<Vec<_>>(),"servers":servers}),
        warnings.into_iter().collect(),
    )
}

fn legacy_server_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .take(32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_builtin_tools_and_unavailable_servers_preserve_scope() {
        let (scope, warnings) = migrate_scope(
            &json!({"enabledPackIds":["calculator","mcp_Research_Server","calculator"]}),
            &["Research Server".into()],
        );
        assert_eq!(scope["useDefaultTools"], false);
        assert_eq!(
            scope["tools"],
            json!([
                {"server":"builtin","name":"calculate"},
                {"server":"builtin","name":"calculate_batch"}
            ])
        );
        assert_eq!(scope["servers"], json!(["Research Server"]));
        assert!(warnings.is_empty());
    }

    #[test]
    fn ambiguous_or_removed_selections_are_reported_without_enabling_tools() {
        let (scope, warnings) = migrate_scope(
            &json!(["mcp_a_b", "my_custom_pack"]),
            &["a b".into(), "a_b".into()],
        );
        assert_eq!(scope["tools"], json!([]));
        assert_eq!(scope["servers"], json!([]));
        assert_eq!(warnings.len(), 2);
        let (scope, warnings) = migrate_scope(
            &json!({"useDefaultPacks":true,"enabledPackIds":["my_custom_pack"]}),
            &[],
        );
        assert_eq!(scope["useDefaultTools"], true);
        assert!(warnings.is_empty());
        let (scope, _) = migrate_scope(&json!({"enabledPackIds":null}), &[]);
        assert_eq!(scope["useDefaultTools"], true);
    }
}
