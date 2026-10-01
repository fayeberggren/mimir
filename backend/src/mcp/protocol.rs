use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::HashSet;

pub const PROTOCOL_VERSION: &str = "2026-07-28";
pub(super) const VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
pub(super) const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";

pub(super) fn client_meta() -> Value {
    json!({VERSION_META:PROTOCOL_VERSION,"io.modelcontextprotocol/clientInfo":{"name":"Mimir","version":env!("CARGO_PKG_VERSION")},CLIENT_CAPABILITIES:{}})
}
pub(super) fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect()
}

pub(super) fn qualified_name(server: &str, tool: &str) -> String {
    let mut name = format!("{}__{}", safe_name(server), safe_name(tool));
    name.truncate(64);
    name
}
pub(super) fn encode_header(value: &str) -> String {
    if value.bytes().all(|c| (0x20..=0x7e).contains(&c))
        && value.trim() == value
        && !value.starts_with("=?base64?")
    {
        value.into()
    } else {
        format!("=?base64?{}?=", STANDARD.encode(value))
    }
}
pub(super) fn decode_header(value: &str) -> Result<String> {
    if let Some(value) = value
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    {
        Ok(String::from_utf8(STANDARD.decode(value)?)?)
    } else {
        Ok(value.into())
    }
}

#[derive(Debug)]
pub(super) struct HeaderBinding {
    name: String,
    kind: String,
    path: Vec<String>,
}
pub(super) fn header_bindings(schema: &Value) -> Result<Vec<HeaderBinding>> {
    fn visit(
        node: &Value,
        path: &mut Vec<String>,
        allowed: bool,
        chain: bool,
        names: &mut HashSet<String>,
        out: &mut Vec<HeaderBinding>,
    ) -> Result<()> {
        if let Some(object) = node.as_object() {
            if let Some(header) = object.get("x-mcp-header") {
                let name = header.as_str().context("x-mcp-header must be a string")?;
                if !allowed || name.is_empty() {
                    bail!("x-mcp-header must annotate a property reachable through properties");
                }
                let parsed = axum::http::HeaderName::from_bytes(name.as_bytes())?;
                let kind = node["type"].as_str().unwrap_or_default();
                if !["string", "integer", "boolean"].contains(&kind) {
                    bail!("x-mcp-header requires a string, integer, or boolean property");
                }
                if !names.insert(parsed.to_string()) {
                    bail!("x-mcp-header names must be unique");
                }
                out.push(HeaderBinding {
                    name: name.into(),
                    kind: kind.into(),
                    path: path.clone(),
                });
            }
            for (key, value) in object {
                if key == "properties" {
                    if let Some(properties) = value.as_object() {
                        for (key, value) in properties {
                            path.push(key.clone());
                            visit(value, path, chain, chain, names, out)?;
                            path.pop();
                        }
                    }
                } else if key != "x-mcp-header" {
                    visit(value, path, false, false, names, out)?;
                }
            }
        } else if let Some(array) = node.as_array() {
            for value in array {
                visit(value, path, false, false, names, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(
        schema,
        &mut Vec::new(),
        false,
        true,
        &mut HashSet::new(),
        &mut out,
    )?;
    Ok(out)
}
pub(super) fn custom_headers(schema: &Value, args: &Value) -> Result<Vec<(String, String)>> {
    let mut headers = Vec::new();
    for binding in header_bindings(schema)? {
        let Some(value) = binding
            .path
            .iter()
            .try_fold(args, |value, key| value.get(key))
        else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let text = match binding.kind.as_str() {
            "string" => value
                .as_str()
                .context("Header-bound value must be a string")?
                .to_owned(),
            "integer" => {
                let integer = value
                    .as_i64()
                    .context("Header-bound value must be an integer")?;
                if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&integer) {
                    bail!("x-mcp-header integer is outside the safe integer range");
                }
                integer.to_string()
            }
            "boolean" => value
                .as_bool()
                .context("Header-bound value must be a boolean")?
                .to_string(),
            _ => unreachable!(),
        };
        // The annotation names a parameter header, never a raw transport header.
        headers.push((format!("Mcp-Param-{}", binding.name), encode_header(&text)));
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headers_preserve_unicode_and_reject_duplicate_bindings() {
        for text in [
            "plain",
            " hello ",
            "mímir",
            "line\nvalue",
            "=?base64?YWJj?=",
        ] {
            assert_eq!(decode_header(&encode_header(text)).unwrap(), text);
        }
        assert!(header_bindings(&json!({"properties":{"a":{"type":"string","x-mcp-header":"X-Test"},"b":{"type":"integer","x-mcp-header":"x-test"}}})).is_err());
        assert!(
            header_bindings(
                &json!({"properties":{"a":{"type":"string","x-mcp-header":"Authorization"}}})
            )
            .is_ok()
        );
        assert!(header_bindings(&json!({"properties":{"a":{"items":{"properties":{"b":{"type":"string","x-mcp-header":"X-Test"}}}}}})).is_err());
    }
    #[test]
    fn binding_tracks_nested_property_path() {
        let schema = json!({"properties":{"filter":{"properties":{"count":{"type":"integer","x-mcp-header":"X-Count"}}}}});
        assert_eq!(
            custom_headers(&schema, &json!({"filter":{"count":3}})).unwrap(),
            vec![("Mcp-Param-X-Count".into(), "3".into())]
        );
    }
}
