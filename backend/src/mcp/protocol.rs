use anyhow::{Context, Result, bail};
use rmcp::model::{CallToolResponse, ProtocolVersion};
use serde_json::Value;
use std::collections::HashSet;

pub const PROTOCOL_VERSION: &str = "2026-07-28";
pub const CONTEXT_META_KEY: &str = "org.codeberg.faevon.mimir/context";

pub fn response_value(response: CallToolResponse) -> Result<Value> {
    match response {
        CallToolResponse::Complete(result) => Ok(serde_json::to_value(result)?),
        CallToolResponse::InputRequired(result) => Ok(serde_json::to_value(result)?),
        _ => bail!("MCP task responses are not supported by this client"),
    }
}

pub(super) fn latest_only() -> Vec<ProtocolVersion> {
    vec![ProtocolVersion::V_2026_07_28]
}

pub(super) fn validate_config(root: &Value) -> Result<()> {
    let root = root
        .as_object()
        .context("MCP configuration must be an object")?;
    if root.keys().any(|key| key != "mcpServers") {
        bail!("MCP configuration contains unsupported top-level fields");
    }
    let servers = root
        .get("mcpServers")
        .and_then(Value::as_object)
        .context("mcpServers must be an object")?;
    let mut names = HashSet::new();
    for (name, config) in servers {
        if name.is_empty() || name == "builtin" || !names.insert(name) {
            bail!("MCP server id is empty, duplicated, or reserved: {name}");
        }
        let object = config
            .as_object()
            .context("MCP server configuration must be an object")?;
        if let Some(key) = object.keys().find(|key| {
            ![
                "command", "args", "env", "cwd", "url", "headers", "disabled", "type",
            ]
            .contains(&key.as_str())
        }) {
            bail!("Unsupported MCP server configuration field: {key}");
        }
        if object
            .get("disabled")
            .is_some_and(|value| !value.is_boolean())
        {
            bail!("MCP disabled must be a boolean");
        }
        let command = optional_string(config, "command")?;
        let url = optional_string(config, "url")?;
        if command.is_some() == url.is_some() {
            bail!("MCP server {name} needs exactly one command or URL");
        }
        let kind = optional_string(config, "type")?;
        if let Some(command) = command {
            if command.is_empty() || command.contains('\0') {
                bail!("MCP command cannot be empty or contain NUL");
            }
            if kind.is_some_and(|kind| kind != "stdio") {
                bail!("MCP command transport must be stdio");
            }
            if object.contains_key("headers") {
                bail!("MCP stdio transport does not accept HTTP headers");
            }
            if let Some(args) = object.get("args") {
                let args = args
                    .as_array()
                    .context("MCP command args must be an array")?;
                for arg in args {
                    if arg.as_str().is_none_or(|arg| arg.contains('\0')) {
                        bail!("MCP command args must be strings without NUL");
                    }
                }
            }
            if let Some(env) = object.get("env") {
                for (key, value) in env.as_object().context("MCP env must be an object")? {
                    if key.is_empty()
                        || key.contains(['=', '\0'])
                        || value.as_str().is_none_or(|value| value.contains('\0'))
                    {
                        bail!("MCP environment entries must have valid string names and values");
                    }
                }
            }
            if let Some(cwd) = optional_string(config, "cwd")?
                && (cwd.is_empty() || cwd.contains('\0'))
            {
                bail!("MCP working directory cannot be empty or contain NUL");
            }
        } else {
            if object
                .keys()
                .any(|key| ["args", "env", "cwd"].contains(&key.as_str()))
            {
                bail!("MCP HTTP transport does not accept process configuration");
            }
            if kind.is_some_and(|kind| !["http", "streamable-http"].contains(&kind)) {
                bail!("MCP URL transport must be Streamable HTTP");
            }
            let parsed = reqwest::Url::parse(url.unwrap())?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.fragment().is_some()
            {
                bail!("MCP URL must use HTTP or HTTPS without credentials or fragments");
            }
            if let Some(headers) = object.get("headers") {
                let mut seen = HashSet::new();
                for (name, value) in headers
                    .as_object()
                    .context("MCP headers must be an object")?
                {
                    let parsed = reqwest::header::HeaderName::from_bytes(name.as_bytes())?;
                    if !seen.insert(parsed.clone())
                        || matches!(
                            parsed.as_str(),
                            "accept" | "mcp-session-id" | "last-event-id"
                        )
                        || parsed == "mcp-protocol-version"
                        || parsed == "mcp-method"
                        || parsed == "mcp-name"
                        || parsed.as_str().starts_with("mcp-param-")
                    {
                        bail!("MCP transport headers cannot be configured or duplicated");
                    }
                    reqwest::header::HeaderValue::from_str(
                        value
                            .as_str()
                            .context("MCP header values must be strings")?,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn optional_string<'a>(value: &'a Value, field: &str) -> Result<Option<&'a str>> {
    value
        .get(field)
        .map(|value| {
            value
                .as_str()
                .with_context(|| format!("MCP {field} must be a string"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn configuration_rejects_reserved_servers_and_ambiguous_transports() {
        for value in [
            json!({"mcpServers":{"builtin":{"command":"program"}}}),
            json!({"mcpServers":{"a":{"command":"program","url":"https://example.test/mcp"}}}),
            json!({"mcpServers":{"a":{"command":"program","args":[3]}}}),
            json!({"mcpServers":{"a":{"url":"file:///tmp/server"}}}),
            json!({"mcpServers":{"a":{"url":"http://localhost/mcp","headers":{"Mcp-Method":"tools/call"}}}}),
            json!({"mcpServers":{"a":{"url":"http://localhost/mcp","headers":{"Accept":"application/json"}}}}),
            json!({"mcpServers":{"a":{"url":"http://localhost/mcp","headers":{"Mcp-Session-Id":"stale"}}}}),
            json!({"mcpServers":{"a":{"url":"http://localhost/mcp","headers":{"Last-Event-Id":"stale"}}}}),
            json!({"mcpServers":{"a":{"command":"program","disabled":"yes"}}}),
        ] {
            assert!(validate_config(&value).is_err(), "{value}");
        }
        validate_config(&json!({"mcpServers":{
            "local":{"command":"program","args":["arg"],"env":{"NAME":"value"},"cwd":"/tmp","type":"stdio"},
            "remote":{"url":"https://example.test/mcp","headers":{"Authorization":"Bearer value"},"type":"streamable-http","disabled":true}
        }})).unwrap();
    }
}
