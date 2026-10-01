use crate::storage::now_ms;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
#[derive(Default)]
pub struct Draft {
    pub content: String,
    pub issues: Vec<Value>,
    pub committed: bool,
}
impl Draft {
    pub fn execute(&mut self, handler: &str, args: &Value) -> Result<Value> {
        let (operation, stage) = match handler {
            "draft_editor_create" => {
                self.content = args["content"]
                    .as_str()
                    .context("content is required")?
                    .into();
                self.committed = false;
                ("create_draft", "draft")
            }
            "draft_editor_annotate_issue" => {
                let mut issue = args.clone();
                issue["id"] = json!(format!("issue_{}", self.issues.len() + 1));
                issue["timestamp"] = json!(now_ms());
                self.issues.push(issue);
                ("annotate_issue", "review")
            }
            "draft_editor_replace_text"
            | "draft_editor_insert_after"
            | "draft_editor_delete_text" => {
                if self.content.is_empty() {
                    bail!("No draft exists yet. Call create_draft first.");
                }
                let target = args["target"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("target must not be empty")?;
                let occurrence = args["occurrence"].as_u64().unwrap_or(1).max(1) as usize;
                let index = self
                    .content
                    .match_indices(target)
                    .nth(occurrence - 1)
                    .map(|(i, _)| i)
                    .context("Target text was not found in the current draft.")?;
                self.committed = false;
                match handler {
                    "draft_editor_replace_text" => {
                        self.content.replace_range(
                            index..index + target.len(),
                            args["replacement"]
                                .as_str()
                                .context("replacement is required")?,
                        );
                        ("replace_text", "revise")
                    }
                    "draft_editor_insert_after" => {
                        self.content.insert_str(
                            index + target.len(),
                            args["insertion"]
                                .as_str()
                                .context("insertion is required")?,
                        );
                        ("insert_after", "revise")
                    }
                    _ => {
                        self.content.replace_range(index..index + target.len(), "");
                        ("delete_text", "revise")
                    }
                }
            }
            "draft_editor_commit_final" => {
                if let Some(content) = args["content"].as_str() {
                    self.content = content.into();
                }
                if self.content.is_empty() {
                    bail!("Cannot commit an empty draft.");
                }
                self.committed = true;
                ("commit_final", "commit")
            }
            _ => bail!("Unknown draft editor operation."),
        };
        let summary = args[if operation == "commit_final" {
            "change_summary"
        } else if operation == "annotate_issue" {
            "note"
        } else {
            "summary"
        }]
        .as_str()
        .unwrap_or(if self.committed {
            "Final answer committed."
        } else {
            "Draft updated."
        });
        let mut result = json!({"operation":operation,"stage":stage,"timestamp":now_ms(),"content":self.content,"summary":summary,"issues":self.issues,"patch":[{"op":"replace","path":"/content","value":self.content}],"output":format!("{summary}\n\n{}:\n{}",if self.committed{"Committed final answer"}else{"Current draft"},self.content)});
        if operation == "annotate_issue" {
            result["issue"] = self.issues.last().cloned().unwrap_or(Value::Null);
        }
        if self.committed {
            result["final"] = json!(true);
            result["change_summary"] = json!(summary);
        }
        Ok(result)
    }
}
