use super::document::{Line, lines, normalize_eol, preferred_eol, version};
use super::filesystem::{read_bounded, resolve};
use crate::storage::{now_ms, write_json};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};
const MAX_EDIT_BYTES: usize = 5 * 1024 * 1024;

pub struct FileTools {
    lock: Mutex<()>,
}
impl FileTools {
    pub fn new() -> Self {
        Self {
            lock: Mutex::new(()),
        }
    }
    pub fn edit(&self, args: &Value, cwd: &Path, apply: bool) -> Result<Value> {
        let _lock = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("File edit lock poisoned"))?;
        edit_file(args, cwd, apply)
    }
    pub fn rollback(&self, args: &Value) -> Result<Value> {
        let _lock = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("File edit lock poisoned"))?;
        rollback(args)
    }
}
fn contained(path: &str, cwd: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = fs::canonicalize(cwd)?;
    let target = resolve(path, &root)?;
    if target == root || !target.starts_with(&root) {
        bail!("Target path escapes the active workspace");
    }
    let checkpoint_root = resolve(".mimir/checkpoints", &root)?;
    if !checkpoint_root.starts_with(&root) || target.starts_with(&checkpoint_root) {
        bail!("Refusing to edit checkpoint storage or use redirected checkpoint storage");
    }
    Ok((root, target))
}
fn text_field<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key].as_str().context(format!("{key} is required"))
}
fn position(content: &str, list: &[Line], p: &Value) -> Result<usize> {
    let line = p["line"].as_u64().context("Position line is required")? as usize;
    let column = p["column"]
        .as_u64()
        .context("Position column is required")? as usize;
    if line == list.len() + 1
        && column == 0
        && (content.is_empty() || content.ends_with(['\n', '\r']))
    {
        return Ok(content.len());
    }
    let l = line
        .checked_sub(1)
        .and_then(|n| list.get(n))
        .context("Position line is out of bounds")?;
    let body = &content[l.start..l.body_end];
    // Keep the existing byte-column contract while rejecting split UTF-8 code points.
    if column > body.len() || !body.is_char_boundary(column) {
        bail!("Position column is out of bounds or splits a UTF-8 character");
    }
    Ok(l.start + column)
}
fn transform(args: &Value, current: &str) -> Result<(String, usize, usize, usize)> {
    let op = text_field(args, "operation")?;
    let list = lines(current);
    let ending = preferred_eol(current);
    let mut next = current.to_string();
    let mut replacements = 0;
    let mut first = 1;
    let mut last = list.len().max(1);
    match op {
        "write" => next = text_field(args, "content")?.to_string(),
        "append" => {
            let content = text_field(args, "content")?;
            let mut block = if !current.is_empty() && !current.ends_with(['\r', '\n']) {
                ending.to_string()
            } else {
                String::new()
            };
            block.push_str(&normalize_eol(content, ending));
            if !block.ends_with(ending) {
                block.push_str(ending);
            }
            next.push_str(&block);
        }
        "set_end_of_line" => {
            let e = text_field(args, "eol")?;
            next = normalize_eol(
                current,
                match e {
                    "lf" => "\n",
                    "crlf" => "\r\n",
                    _ => bail!("eol must be lf or crlf"),
                },
            );
        }
        "replace" => {
            let old = text_field(args, "old_text")?;
            if old.is_empty() {
                bail!("old_text must not be empty");
            }
            let new = text_field(args, "new_text")?;
            let matches: Vec<_> = current.match_indices(old).collect();
            if matches.is_empty() {
                bail!("old_text was not found");
            }
            if matches.len() > 1 && args["replace_all"] != true {
                bail!("old_text is ambiguous; set replace_all to replace every occurrence");
            }
            replacements = if args["replace_all"] == true {
                matches.len()
            } else {
                1
            };
            next = if args["replace_all"] == true {
                current.replace(old, new)
            } else {
                current.replacen(old, new, 1)
            };
        }
        "edit" => {
            let edits = args["edits"]
                .as_array()
                .filter(|a| !a.is_empty() && a.len() <= 100)
                .context("edits must contain 1 to 100 edits")?;
            let mut normalized = Vec::new();
            for (i, edit) in edits.iter().enumerate() {
                let kind = text_field(edit, "op")?;
                let (start, end) = if kind == "insert" {
                    let p = position(current, &list, &edit["at"])?;
                    (p, p)
                } else {
                    (
                        position(current, &list, &edit["range"]["start"])?,
                        position(current, &list, &edit["range"]["end"])?,
                    )
                };
                if end < start {
                    bail!("Edit range must be forward");
                }
                if !matches!(kind, "insert" | "replace" | "delete") {
                    bail!("Unknown edit operation");
                }
                let text = if kind == "delete" {
                    String::new()
                } else {
                    normalize_eol(text_field(edit, "text")?, ending)
                };
                normalized.push((start, end, i, text));
            }
            normalized.sort_by_key(|(s, e, i, _)| (*s, *e, *i));
            for pair in normalized.windows(2) {
                if pair[1].0 < pair[0].1 || pair[0].0 == pair[1].0 {
                    bail!("Edit ranges overlap or share an insertion position");
                }
            }
            replacements = normalized.len();
            for (start, end, _, text) in normalized.into_iter().rev() {
                next.replace_range(start..end, &text);
            }
        }
        "set_line" | "replace_line" | "replace_lines" | "delete_line" | "delete_lines"
        | "insert_before" | "insert_before_line" | "insert_after" | "insert_after_line" => {
            let range = matches!(op, "replace_lines" | "delete_lines");
            let n = args[if range { "start_line" } else { "line" }]
                .as_u64()
                .context("line is required")? as usize;
            let end = if range {
                args["end_line"].as_u64().unwrap_or(n as u64) as usize
            } else {
                n
            };
            first = n;
            last = end;
            let empty_insert = current.is_empty()
                && n == 1
                && matches!(op, "insert_before" | "insert_before_line");
            let l = if empty_insert {
                Line {
                    start: 0,
                    body_end: 0,
                    end: 0,
                }
            } else {
                n.checked_sub(1)
                    .and_then(|i| list.get(i))
                    .cloned()
                    .context("line is out of bounds")?
            };
            let line_op = matches!(op, "set_line" | "replace_line");
            let insertion = op.starts_with("insert_");
            let endline = if range {
                if end < n {
                    bail!("end_line must be after start_line");
                }
                list.get(end - 1).context("end_line is out of bounds")?
            } else {
                &l
            };
            let old = if range || op == "delete_line" {
                &current[l.start..endline.end]
            } else {
                &current[l.start..l.body_end]
            };
            if let Some(expected) = args["expected_old_text"].as_str()
                && old != expected
            {
                bail!("expected_old_text does not match current content");
            }
            if line_op {
                let text = text_field(args, "content")?;
                if text.contains(['\r', '\n']) {
                    bail!("set_line content must not contain line breaks");
                }
                next.replace_range(l.start..l.body_end, text);
            } else if insertion {
                let after = op.starts_with("insert_after");
                let mut text = normalize_eol(text_field(args, "content")?, ending);
                if !text.ends_with(ending) {
                    text.push_str(ending);
                }
                if after && l.end == l.body_end && !current.is_empty() {
                    text.insert_str(0, ending);
                }
                next.insert_str(if after { l.end } else { l.start }, &text);
            } else {
                let text = if op == "replace_lines" {
                    normalize_eol(text_field(args, "content")?, ending)
                } else {
                    String::new()
                };
                next.replace_range(l.start..endline.end, &text);
            }
            replacements = 1;
        }
        _ => bail!("Unsupported file edit operation: {op}"),
    }
    if next.len() > MAX_EDIT_BYTES {
        bail!("Edited file exceeds maximum size");
    }
    if next.contains('\0') {
        bail!("Refusing to write a binary file");
    }
    Ok((next, replacements, first, last))
}
fn write_preserving_mode(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Target has no parent directory")?;
    let temporary = parent.join(format!(".mimir-edit-{}", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> Result<()> {
        let mut file = options.open(&temporary)?;
        if let Ok(metadata) = fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
fn edit_file(args: &Value, cwd: &Path, apply: bool) -> Result<Value> {
    let path = text_field(args, "path")?;
    let operation = text_field(args, "operation")?;
    let (root, target) = contained(path, cwd)?;
    let existed = target.exists();
    if !existed
        && !args["create_if_missing"]
            .as_bool()
            .unwrap_or(matches!(operation, "write" | "append"))
    {
        bail!("File does not exist");
    }
    let bytes = if existed {
        read_bounded(&target, MAX_EDIT_BYTES as u64)?
    } else {
        vec![]
    };
    if bytes.contains(&0) {
        bail!("Refusing to edit likely binary file");
    }
    let current =
        std::str::from_utf8(&bytes).context("Refusing to edit a file with invalid UTF-8")?;
    let previous = if existed {
        version(&bytes)
    } else {
        "missing".to_string()
    };
    let expected = text_field(args, "expected_version")?;
    if expected != previous {
        return Ok(json!({
            "error":"expected_version does not match the current file version; re-read the file and retry",
            "expected_version":expected,"current_version":previous,"stale":true,
            "path":path,"resolved_path":target
        }));
    }
    let (next, replacements, first, last) = transform(args, current)?;
    let changed = next != current || !existed;
    let relative = target.strip_prefix(&root)?;
    let mut result = json!({"path":path,"resolved_path":target,"workspace_directory":root,"operation":operation,"created_file":!existed,"bytes_before":bytes.len(),"bytes_after":next.len(),"previous_version":previous,"version":if changed{version(next.as_bytes())}else{previous.clone()},"replacements":replacements,"checkpoint":null,"rollback_available":false,"edited_files":[],"changed":changed,"lines_before":lines(current).len(),"lines_after":lines(&next).len(),"affected_start_line":first,"affected_end_line":last});
    result["line_count_before"] = json!(lines(current).len());
    result["line_count_after"] = json!(lines(&next).len());
    result["line_delta"] = json!(lines(&next).len() as i64 - lines(current).len() as i64);
    if !changed {
        result["output"] =
            json!("No file changes were needed; target content already matched the request.");
        return Ok(result);
    }
    if !apply {
        result["preflight"] = json!(true);
        return Ok(result);
    }
    if !target.parent().unwrap().is_dir() {
        if args["create_parent_directories"] == true {
            fs::create_dir_all(target.parent().unwrap())?;
        } else {
            bail!("Parent directory does not exist");
        }
    }
    let id = format!("{}-{}", now_ms(), uuid::Uuid::new_v4());
    let directory = root.join(".mimir/checkpoints").join(&id);
    fs::create_dir_all(&directory)?;
    if existed {
        crate::storage::atomic_write(&directory.join("before"), &bytes)?;
    }
    let metadata = json!({"id":id,"operation":operation,"workspace_directory":root,"path":relative,"resolved_path":target,"existed_before":existed,"created_at_ms":now_ms(),"after_version":version(next.as_bytes())});
    write_json(&directory.join("metadata.json"), &metadata)?;
    // Verify again after checkpoint creation so another writer cannot silently overwrite a stale document.
    if target.exists() != existed || (existed && fs::read(&target)? != bytes) {
        bail!("File changed while preparing its checkpoint");
    }
    write_preserving_mode(&target, next.as_bytes())?;
    let checkpoint = json!({"id":id,"directory":directory,"metadata_path":directory.join("metadata.json"),"content_path":if existed{directory.join("before").to_string_lossy().into_owned()}else{String::new()},"existed_before":existed});
    result["checkpoint"] = checkpoint;
    result["rollback_available"] = json!(true);
    let mut edited = result.clone();
    edited["path"] = json!(relative);
    edited.as_object_mut().unwrap().remove("edited_files");
    result["edited_files"] = json!([edited]);
    result["output"] = json!(format!("File edit completed with checkpoint {id}"));
    Ok(result)
}
fn rollback(args: &Value) -> Result<Value> {
    let id = text_field(args, "checkpoint_id")?;
    if id.is_empty()
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        bail!("checkpoint_id must be a safe checkpoint identifier");
    }
    let root = fs::canonicalize(text_field(args, "workspace_directory")?)?;
    let checkpoint_root = resolve(".mimir/checkpoints", &root)?;
    if !checkpoint_root.starts_with(&root) {
        bail!("Checkpoint storage escapes the workspace");
    }
    let directory = fs::canonicalize(checkpoint_root.join(id))?;
    if !directory.starts_with(&checkpoint_root) {
        bail!("Checkpoint path escapes checkpoint storage");
    }
    let metadata: Value = serde_json::from_slice(&read_bounded(
        &directory.join("metadata.json"),
        1024 * 1024,
    )?)?;
    let path = text_field(&metadata, "path")?;
    if let Some(requested) = args["path"].as_str()
        && requested != path
    {
        bail!("Requested path does not match checkpoint");
    }
    let (_, target) = contained(path, &root)?;
    let existed = metadata["existed_before"]
        .as_bool()
        .context("Checkpoint metadata is missing existed_before")?;
    let original = if existed {
        let before = fs::canonicalize(directory.join("before"))?;
        if !before.starts_with(&directory) {
            bail!("Checkpoint content escapes checkpoint directory");
        }
        Some(read_bounded(&before, MAX_EDIT_BYTES as u64)?)
    } else {
        None
    };
    let current = if target.exists() {
        Some(read_bounded(&target, MAX_EDIT_BYTES as u64)?)
    } else {
        None
    };
    let already_restored = original == current;
    if !already_restored
        && let Some(expected) = metadata["after_version"].as_str()
        && current
            .as_ref()
            .is_none_or(|bytes| version(bytes) != expected)
    {
        bail!("File changed since this checkpoint; rollback would overwrite newer changes");
    }
    if !already_restored && let Some(bytes) = original {
        fs::create_dir_all(target.parent().unwrap())?;
        write_preserving_mode(&target, &bytes)?;
    } else if !already_restored && target.exists() {
        fs::remove_file(&target)?;
    }
    Ok(
        json!({"checkpoint_id":id,"path":path,"resolved_path":target,"workspace_directory":root,"existed_before":existed,"restored_previous_content":existed,"deleted_created_file":!existed,"already_restored":already_restored,"rolled_back_at_ms":now_ms(),"output":format!("Rolled back {path} using checkpoint {id}")}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::builtin::file_reader::read_file;
    #[test]
    fn edits_are_version_guarded_and_rollback_cannot_destroy_newer_work() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("test.txt");
        fs::write(&file, "one\r\ntwo\r\n").unwrap();
        let tools = FileTools::new();
        let read = read_file(&json!({"path":"test.txt"}), temp.path()).unwrap();
        let edit=tools.edit(&json!({"path":"test.txt","operation":"set_line","line":2,"content":"second","expected_version":read["version"]}),temp.path(),true).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\r\nsecond\r\n");
        assert_eq!(tools.edit(&json!({"path":"test.txt","operation":"write","content":"stale","expected_version":read["version"]}),temp.path(),true).unwrap()["stale"],true);
        fs::write(&file, "newer").unwrap();
        assert!(tools.rollback(&json!({"workspace_directory":temp.path(),"checkpoint_id":edit["checkpoint"]["id"]})).is_err());
    }
    #[test]
    fn ranges_apply_against_original_and_cannot_overlap() {
        let args = json!({"operation":"edit","edits":[{"op":"replace","range":{"start":{"line":1,"column":0},"end":{"line":1,"column":1}},"text":"A"},{"op":"replace","range":{"start":{"line":2,"column":0},"end":{"line":2,"column":1}},"text":"B"}]});
        assert_eq!(transform(&args, "a\nb\n").unwrap().0, "A\nB\n");
        let bad = json!({"operation":"edit","edits":[{"op":"insert","at":{"line":1,"column":0},"text":"x"},{"op":"insert","at":{"line":1,"column":0},"text":"y"}]});
        assert!(transform(&bad, "abc").is_err());
    }
    #[test]
    fn append_and_empty_insert_preserve_line_block_contract() {
        assert_eq!(
            transform(&json!({"operation":"append","content":""}), "last")
                .unwrap()
                .0,
            "last\n"
        );
        assert_eq!(
            transform(&json!({"operation":"append","content":"next"}), "last")
                .unwrap()
                .0,
            "last\nnext\n"
        );
        assert_eq!(
            transform(
                &json!({"operation":"append","content":"next\n"}),
                "last\r\n"
            )
            .unwrap()
            .0,
            "last\r\nnext\r\n"
        );
        assert_eq!(
            transform(
                &json!({"operation":"insert_before","line":1,"content":""}),
                "first\n"
            )
            .unwrap()
            .0,
            "\nfirst\n"
        );
    }
    #[test]
    fn checkpoint_rollback_retries_converge() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("note.txt");
        fs::write(&file, "before").unwrap();
        let tools = FileTools::new();
        let edit=tools.edit(&json!({"path":"note.txt","operation":"write","content":"after","expected_version":version(b"before")}),temp.path(),true).unwrap();
        let args =
            json!({"workspace_directory":temp.path(),"checkpoint_id":edit["checkpoint"]["id"]});
        tools.rollback(&args).unwrap();
        assert_eq!(tools.rollback(&args).unwrap()["already_restored"], true);
        assert_eq!(fs::read_to_string(file).unwrap(), "before");
    }
    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_outside_workspace() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), temp.path().join("outside")).unwrap();
        assert!(contained("outside/file", temp.path()).is_err());
    }
}
