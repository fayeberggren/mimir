use super::{BuiltinTools, Context, calculator, file_reader, filesystem, sandbox, schema};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

impl BuiltinTools {
    pub(super) async fn dispatch(
        &self,
        context: &Arc<Context>,
        name: &str,
        args: Value,
        cancel: CancellationToken,
        cwd: &Path,
    ) -> Result<Value> {
        if cancel.is_cancelled() {
            bail!("Tool execution cancelled");
        }
        match name {
            "calculate" => calculator::calculate(&args),
            "calculate_batch" => sandbox::calculate_batch(&args, cancel).await,
            "read_file" => file_reader::read_file(&args, cwd),
            "list_directory" => filesystem::directory(&args, cwd, false),
            "directory_tree" => filesystem::directory(&args, cwd, true),
            "get_working_directory" => Ok(json!({"working_directory":cwd})),
            "change_working_directory" => {
                let target =
                    filesystem::resolve(args["path"].as_str().context("path is required")?, cwd)?;
                if !target.is_dir() {
                    bail!("Path is not a directory");
                }
                *context.cwd.lock().unwrap() = target.clone();
                Ok(json!({"previous_working_directory":cwd,"working_directory":target}))
            }
            "edit_file" => self.files.edit(&args, cwd, true),
            "rollback_file_edit" => self.files.rollback(&args),
            "chat_notes" | "todo_list" => self.workspace.execute(
                &self.paths.data_dir.join("assistant-workspace"),
                &context.chat_id,
                name,
                &args,
            ),
            "run_command" => {
                let risk = sandbox::assess(&args);
                let mut result = sandbox::execute(&json!({"command":args["command"],"allowNetwork":args["allow_network"].as_bool().unwrap_or(false),"timeoutMs":args["timeout_ms"].as_u64().unwrap_or(15000),"maxOutputBytes":args["max_output_chars"].as_u64().unwrap_or(20000)}),
                    cwd, cancel, risk["requires_approval"] != true).await?;
                result["risk_assessment"] = risk;
                Ok(result)
            }
            "search_web" | "fetch_url" | "open_result" | "related_results" | "search_status" => {
                self.search.execute(name, args, cancel).await
            }
            "get_weather" => super::weather::execute(args, &self.config, cancel).await,
            "test_internet_connection" => super::internet::execute(args, cancel).await,
            "inspect_local_ecosystem" => super::ecosystem::execute(cancel).await,
            "get_config" => Ok(self.config.snapshot()),
            "set_config" => self.config.update(args),
            name if schema::DRAFT_TOOL_NAMES.contains(&name) => {
                context.draft.lock().unwrap().execute(name, &args)
            }
            _ => bail!("Unknown built-in MCP tool {name}"),
        }
    }

    pub(super) fn preflight(&self, name: &str, args: &Value, cwd: &Path) -> Result<Option<Value>> {
        if name == "edit_file" {
            let preview = self.files.edit(args, cwd, false)?;
            if preview["changed"] == false || preview.get("error").is_some() {
                return Ok(Some(preview));
            }
        }
        Ok(None)
    }
}
