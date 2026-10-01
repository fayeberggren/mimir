use super::{Definition, Pack, Registry, ToolSystem, document, sandbox};
use anyhow::{Context, Result, bail};
use include_dir::{Dir, include_dir};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs};
static BUNDLED_PACKS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/toolpacks");

impl ToolSystem {
    pub async fn reload(&self) -> Result<()> {
        let tooling = match fs::read(&self.paths.tooling_config_path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Invalid tooling config")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(e.into()),
        };
        let mut registry = Registry {
            tooling,
            ..Registry::default()
        };
        install_synthetic(&mut registry);
        let disabled = registry.tooling["disabledPackIds"]
            .as_array()
            .map(|v| {
                v.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        for directory in BUNDLED_PACKS.dirs() {
            let Some(file) = directory
                .files()
                .find(|f| f.path().file_name().is_some_and(|n| n == "pack.json"))
            else {
                continue;
            };
            let pack: Value = serde_json::from_slice(file.contents())?;
            if disabled.contains(pack["id"].as_str().unwrap_or("")) {
                continue;
            }
            let tool_dir = directory
                .dirs()
                .find(|d| d.path().file_name().is_some_and(|n| n == "tools"));
            let manifests = tool_dir
                .map(|d| {
                    d.files()
                        .map(|f| serde_json::from_slice::<Value>(f.contents()))
                        .collect::<std::result::Result<Vec<_>, _>>()
                })
                .transpose()?
                .unwrap_or_default();
            register_pack(&mut registry, pack, manifests, "system")?;
        }
        for (root, source) in [
            (&self.paths.system_toolpacks_dir, "system"),
            (&self.paths.user_toolpacks_dir, "user"),
        ] {
            if !root.exists() {
                continue;
            }
            let mut paths = fs::read_dir(root)?
                .filter_map(|v| v.ok())
                .map(|v| v.path())
                .filter(|p| p.is_dir())
                .collect::<Vec<_>>();
            paths.sort();
            for path in paths {
                if !path.join("pack.json").is_file() {
                    continue;
                }
                let result = (|| -> Result<()> {
                    let pack: Value = serde_json::from_slice(&fs::read(path.join("pack.json"))?)?;
                    if disabled.contains(pack["id"].as_str().unwrap_or("")) {
                        return Ok(());
                    }
                    let mut files = if path.join("tools").is_dir() {
                        fs::read_dir(path.join("tools"))?
                            .filter_map(|v| v.ok())
                            .map(|v| v.path())
                            .filter(|p| p.extension().is_some_and(|e| e == "json"))
                            .collect::<Vec<_>>()
                    } else {
                        vec![]
                    };
                    files.sort();
                    let tools = files
                        .into_iter()
                        .map(|p| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(p)?)?) })
                        .collect::<Result<Vec<_>>>()?;
                    register_pack(&mut registry, pack, tools, source)
                })();
                if let Err(error) = result {
                    tracing::warn!(pack=%path.display(), %error, "Skipping invalid tool pack");
                }
            }
        }
        let mcp_tools = self.mcp.list_bridged_tools().await;
        let entries = mcp_tools
            .as_array()
            .or_else(|| mcp_tools["tools"].as_array());
        if let Some(entries) = entries {
            for item in entries {
                let name = item["toolName"].as_str().unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let pack = item["packId"].as_str().unwrap_or("mcp");
                let id = item["toolId"].as_str().unwrap_or(name);
                if disabled.contains(pack) {
                    continue;
                }
                registry.packs.entry(pack.into()).or_insert_with(||Pack{manifest:json!({"id":pack,"title":item["packTitle"].as_str().unwrap_or(pack),"version":"mcp","description":"External MCP tools","sourceType":"mcp","defaultEnabled":false}),tools:BTreeSet::new()});
                let definition = Definition {
                    canonical: item["canonicalId"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{pack}/{id}")),
                    pack: pack.into(),
                    id: id.into(),
                    name: model_name(pack, id),
                    title: item["title"].as_str().unwrap_or(id).into(),
                    description: item["description"].as_str().unwrap_or("").into(),
                    executor: "mcp".into(),
                    source: "mcp".into(),
                    schema: item["inputSchema"].clone(),
                    selection: json!({"summary":item["description"],"tags":[],"whenToUse":"Use when this MCP capability matches the task.","whenNotToUse":"Use an internal tool when it already covers the task."}),
                    policy: json!({"riskTier":"read","approvalMode":"auto","network":false,"idempotent":true}),
                    config: json!({"serverName":item["serverName"],"toolName":name}),
                    always: false,
                    catalog: true,
                };
                register_tool(&mut registry, definition)?;
            }
        }
        *self.registry.lock().unwrap() = registry;
        Ok(())
    }
    pub fn functions(&self, task_id: &str) -> Value {
        let Ok(session) = self.session(task_id) else {
            return json!([]);
        };
        let registry = self.registry.lock().unwrap();
        let loaded = session.loaded.lock().unwrap();
        let mut functions = registry
            .tools
            .values()
            .filter(|t| {
                session.enabled.contains(&t.pack) && (t.always || loaded.contains(&t.canonical))
            })
            .map(function)
            .collect::<Vec<_>>();
        for legacy in &session.legacy_tools {
            let name = &legacy["function"]["name"];
            if !functions.iter().any(|f| f["function"]["name"] == *name) {
                functions.push(legacy.clone());
            }
        }
        json!(functions)
    }
    pub fn packs(&self) -> Value {
        let registry = self.registry.lock().unwrap();
        let packs = registry
            .packs
            .values()
            .filter(|p| {
                !matches!(
                    p.manifest["id"].as_str(),
                    Some("system-control" | "draft_editor")
                )
            })
            .map(|p| {
                let mut value = p.manifest.clone();
                let executors = p
                    .tools
                    .iter()
                    .filter_map(|id| registry.tools.get(id))
                    .map(|t| t.executor.clone())
                    .collect::<BTreeSet<_>>();
                value["toolCount"] = json!(p.tools.len());
                value["executors"] = json!(executors);
                value["health"] = json!({"available":true});
                if executors.contains("sandbox")
                    || p.manifest["id"] == "cli"
                    || p.manifest["id"] == "calculator"
                {
                    value["health"]["sandbox"] = sandbox::health();
                }
                if p.manifest["id"] == "websearch" {
                    value["health"]["websearch"] = self.search.health();
                    value["health"]["available"] =
                        value["health"]["websearch"]["available"].clone();
                }
                value
            })
            .collect::<Vec<_>>();
        json!({"packs":packs,"sandbox":sandbox::health()})
    }
    pub fn catalog(&self, query: &str, scope: &Value, limit: usize) -> Value {
        let registry = self.registry.lock().unwrap();
        let enabled = if scope["useDefaultPacks"]
            .as_bool()
            .unwrap_or(!scope["enabledPackIds"].is_array())
        {
            registry
                .packs
                .iter()
                .filter(|(_, p)| p.manifest["defaultEnabled"] == true)
                .map(|(id, _)| id.clone())
                .collect::<BTreeSet<_>>()
        } else {
            scope["enabledPackIds"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        json!({"query":query,"results":catalog_results(&registry,query,Some(&enabled),limit)})
    }
}

fn function(t: &Definition) -> Value {
    json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.schema}})
}
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
fn model_name(pack: &str, id: &str) -> String {
    let full = format!("{}__{}", sanitize(pack), sanitize(id));
    if full.len() <= 64 {
        full
    } else {
        format!("{}_{:016x}", &full[..47], document::fnv(full.as_bytes()))
    }
}
fn merge(base: &mut Value, overlay: Value) {
    if let (Some(base), Some(overlay)) = (base.as_object_mut(), overlay.as_object()) {
        for (key, value) in overlay {
            if let Some(existing) = base
                .get_mut(key)
                .filter(|v| v.is_object() && value.is_object())
            {
                merge(existing, value.clone());
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    } else {
        *base = overlay;
    }
}
fn register_tool(registry: &mut Registry, tool: Definition) -> Result<()> {
    if registry
        .tools
        .values()
        .any(|t| t.name == tool.name && t.canonical != tool.canonical)
    {
        bail!("Tool model name collision: {}", tool.name);
    }
    let pack = registry
        .packs
        .get_mut(&tool.pack)
        .context("Tool refers to a missing pack")?;
    pack.tools.insert(tool.canonical.clone());
    registry.tools.insert(tool.canonical.clone(), tool);
    Ok(())
}
fn register_pack(
    registry: &mut Registry,
    pack: Value,
    tools: Vec<Value>,
    source: &str,
) -> Result<()> {
    let mut candidate = registry.clone();
    register_pack_inner(&mut candidate, pack, tools, source)?;
    *registry = candidate;
    Ok(())
}
fn register_pack_inner(
    registry: &mut Registry,
    mut pack: Value,
    tools: Vec<Value>,
    source: &str,
) -> Result<()> {
    let id = pack["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("Pack id is required")?
        .to_string();
    for key in ["title", "version", "description"] {
        if pack[key].as_str().is_none_or(str::is_empty) {
            bail!("Pack {id} is missing {key}");
        }
    }
    pack["sourceType"] = json!(source);
    if !pack["defaultEnabled"].is_boolean() {
        pack["defaultEnabled"] = json!(source != "mcp");
    }
    let defaults = pack["defaults"]["policy"].clone();
    registry.tools.retain(|_, t| t.pack != id);
    registry.packs.insert(
        id.clone(),
        Pack {
            manifest: pack,
            tools: BTreeSet::new(),
        },
    );
    for tool in tools {
        let tool_id = tool["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Tool id is required")?;
        if sanitize(tool_id) != tool_id {
            bail!("Invalid tool identifier {tool_id}");
        }
        let executor = tool["executor"]
            .as_str()
            .context("Tool executor is required")?;
        if !["native", "sandbox", "http", "mcp"].contains(&executor) {
            bail!("Unknown tool executor {executor}");
        }
        let mut policy = if defaults.is_object() {
            defaults.clone()
        } else {
            json!({})
        };
        merge(&mut policy, tool["policy"].clone());
        for key in ["riskTier", "approvalMode", "network", "idempotent"] {
            if policy.get(key).is_none() {
                bail!("Tool {id}/{tool_id} is missing policy.{key}");
            }
        }
        if !matches!(
            policy["approvalMode"].as_str(),
            Some("auto" | "prompt" | "conditional")
        ) {
            bail!("Invalid approval mode");
        }
        let schema = tool["inputSchema"].clone();
        if !schema.is_object() {
            bail!("Tool schema must be an object");
        }
        let selection = tool["selection"].clone();
        for key in ["summary", "tags", "whenToUse", "whenNotToUse"] {
            if selection.get(key).is_none() {
                bail!("Tool {id}/{tool_id} is missing selection.{key}");
            }
        }
        register_tool(
            registry,
            Definition {
                canonical: format!("{id}/{tool_id}"),
                pack: id.clone(),
                id: tool_id.into(),
                name: model_name(&id, tool_id),
                title: tool["title"]
                    .as_str()
                    .context("Tool title is required")?
                    .into(),
                description: tool["description"]
                    .as_str()
                    .context("Tool description is required")?
                    .into(),
                executor: executor.into(),
                source: source.into(),
                schema,
                selection,
                policy,
                config: tool[executor].clone(),
                always: tool["alwaysVisible"].as_bool().unwrap_or(false),
                catalog: tool["listedInCatalog"].as_bool().unwrap_or(true),
            },
        )?;
    }
    Ok(())
}
pub(super) fn catalog_results(
    registry: &Registry,
    query: &str,
    enabled: Option<&BTreeSet<String>>,
    limit: usize,
) -> Vec<Value> {
    let query = query.trim().to_lowercase();
    let terms = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 2)
        .collect::<Vec<_>>();
    let mut matches = Vec::new();
    for tool in registry.tools.values() {
        if !tool.catalog || enabled.is_some_and(|packs| !packs.contains(&tool.pack)) {
            continue;
        }
        let tags = tool.selection["tags"]
            .as_array()
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let fields = [
            tool.title.to_lowercase(),
            format!("{} {}", tool.id, tool.name).to_lowercase(),
            tool.description.to_lowercase(),
            tool.selection["summary"]
                .as_str()
                .unwrap_or("")
                .to_lowercase(),
            format!("{} {}", tags, tool.pack).to_lowercase(),
            tool.selection["whenToUse"]
                .as_str()
                .unwrap_or("")
                .to_lowercase(),
        ];
        let exact = !query.is_empty() && fields.join(" ").contains(&query);
        let mut score = 1 + usize::from(exact) * 10;
        let mut matched_terms = 0;
        for term in &terms {
            if let Some(index) = fields.iter().position(|field| field.contains(term)) {
                score += 6 - index;
                matched_terms += 1;
            }
        }
        if !query.is_empty() && !exact && matched_terms == 0 {
            continue;
        }
        score += matched_terms * 2;
        let descriptor = json!({
            "tool_id":tool.canonical,"model_name":tool.name,"title":tool.title,
            "description":tool.description,"summary":tool.selection["summary"],
            "pack_id":tool.pack,"source_type":tool.source,"executor":tool.executor,
            "risk_tier":tool.policy["riskTier"],"tags":tool.selection["tags"],
            "when_to_use":tool.selection["whenToUse"],"when_not_to_use":tool.selection["whenNotToUse"]
        });
        matches.push((score, &tool.canonical, descriptor));
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    matches
        .into_iter()
        .take(limit.clamp(1, 50))
        .map(|(_, _, v)| v)
        .collect()
}
fn install_synthetic(registry: &mut Registry) {
    for (id, title) in [
        ("system-control", "Internal Tool Control Plane"),
        ("draft_editor", "Draft Editor"),
    ] {
        registry.packs.insert(id.into(),Pack{manifest:json!({"id":id,"title":title,"version":"1","description":title,"sourceType":"system","defaultEnabled":false}),tools:BTreeSet::new()});
    }
    let specs = [
        (
            "system-control",
            "search_tool_catalog",
            "search_tool_catalog",
            "Search Tool Catalog",
            "Search available tool capabilities before loading their definitions.",
            json!({"query":{"type":"string"},"intent":{"type":"string"},"constraints":{"type":"object"},"limit":{"type":"integer","minimum":1,"maximum":50}}),
            vec!["query"],
        ),
        (
            "system-control",
            "load_tool_definitions",
            "load_tool_definitions",
            "Load Tool Definitions",
            "Load selected in-scope tool definitions for this task.",
            json!({"tool_ids":{"type":"array","items":{"type":"string"},"maxItems":100}}),
            vec!["tool_ids"],
        ),
        (
            "draft_editor",
            "create_draft",
            "draft_editor_create",
            "Create Draft",
            "Create or replace the temporary assistant draft.",
            json!({"content":{"type":"string"},"summary":{"type":"string"}}),
            vec!["content"],
        ),
        (
            "draft_editor",
            "annotate_issue",
            "draft_editor_annotate_issue",
            "Annotate Issue",
            "Record a concrete review note against the draft.",
            json!({"label":{"type":"string"},"severity":{"type":"string"},"span":{"type":"string"},"note":{"type":"string"},"recommended_action":{"type":"string"}}),
            vec!["label", "severity", "note"],
        ),
        (
            "draft_editor",
            "replace_text",
            "draft_editor_replace_text",
            "Replace Text",
            "Replace a targeted span in the assistant draft.",
            json!({"target":{"type":"string"},"replacement":{"type":"string"},"summary":{"type":"string"},"occurrence":{"type":"integer","minimum":1}}),
            vec!["target", "replacement"],
        ),
        (
            "draft_editor",
            "insert_after",
            "draft_editor_insert_after",
            "Insert After",
            "Insert text after a targeted draft span.",
            json!({"target":{"type":"string"},"insertion":{"type":"string"},"summary":{"type":"string"},"occurrence":{"type":"integer","minimum":1}}),
            vec!["target", "insertion"],
        ),
        (
            "draft_editor",
            "delete_text",
            "draft_editor_delete_text",
            "Delete Text",
            "Delete a targeted span from the draft.",
            json!({"target":{"type":"string"},"summary":{"type":"string"},"occurrence":{"type":"integer","minimum":1}}),
            vec!["target"],
        ),
        (
            "draft_editor",
            "commit_final",
            "draft_editor_commit_final",
            "Commit Final",
            "Commit the current draft as the final answer.",
            json!({"content":{"type":"string"},"change_summary":{"type":"string"}}),
            vec!["change_summary"],
        ),
    ];
    for (pack, id, handler, title, description, properties, required) in specs {
        let name = if pack == "system-control" {
            id.into()
        } else {
            format!("{pack}__{id}")
        };
        let canonical = if pack == "system-control" {
            format!("system/{id}")
        } else {
            format!("{pack}/{id}")
        };
        register_tool(registry,Definition{canonical,pack:pack.into(),id:id.into(),name,title:title.into(),description:description.into(),executor:"native".into(),source:"system".into(),schema:json!({"type":"object","additionalProperties":false,"properties":properties,"required":required}),selection:json!({}),policy:json!({"riskTier":"read","approvalMode":"auto","network":false,"idempotent":false}),config:json!({"handler":handler}),always:true,catalog:false}).expect("Synthetic tool definitions are valid");
    }
}
