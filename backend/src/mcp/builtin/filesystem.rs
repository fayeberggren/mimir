use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

pub fn resolve(path: &str, cwd: &Path) -> Result<PathBuf> {
    let input = Path::new(if path.is_empty() { "." } else { path });
    let path = if input.is_absolute() {
        input.to_path_buf()
    } else {
        cwd.join(input)
    };
    let mut missing = Vec::new();
    let mut ancestor = path.as_path();
    while !ancestor.exists() {
        if let Some(name) = ancestor.file_name() {
            missing.push(name.to_os_string());
        } else {
            bail!("Invalid path");
        }
        ancestor = ancestor.parent().context("Invalid path")?;
    }
    let mut result = fs::canonicalize(ancestor)?;
    for part in missing.iter().rev() {
        result.push(part);
    }
    let mut normalized = PathBuf::new();
    for c in result.components() {
        match c {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            _ => normalized.push(c.as_os_str()),
        }
    }
    Ok(normalized)
}
pub(super) fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    if !path.is_file() {
        bail!("Path is not a regular file");
    }
    if fs::metadata(path)?.len() > max {
        bail!("File exceeds maximum size of {max} bytes");
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        bail!("File exceeds maximum size of {max} bytes");
    }
    Ok(bytes)
}
fn entries(path: &Path, hidden: bool, dirs_only: bool, limit: usize) -> Result<(Vec<Value>, bool)> {
    let mut out = Vec::new();
    let mut truncated = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !hidden && name.starts_with('.') {
            continue;
        }
        let meta = entry.path().symlink_metadata()?;
        let kind = if meta.is_symlink() {
            "symlink"
        } else if meta.is_dir() {
            "directory"
        } else if meta.is_file() {
            "file"
        } else {
            "other"
        };
        if dirs_only && kind != "directory" {
            continue;
        }
        if out.len() >= limit {
            truncated = true;
            break;
        }
        let mut v = json!({"name":name,"path":entry.path(),"type":kind});
        if kind == "file" {
            v["size_bytes"] = json!(meta.len());
        }
        out.push(v);
    }
    out.sort_by_key(|v| {
        (
            v["type"] != "directory",
            v["name"].as_str().unwrap_or("").to_lowercase(),
        )
    });
    Ok((out, truncated))
}
pub fn directory(args: &Value, cwd: &Path, tree: bool) -> Result<Value> {
    let path = args["path"].as_str().unwrap_or(".");
    let resolved = resolve(path, cwd)?;
    if !resolved.is_dir() {
        bail!("Path is not a directory");
    }
    let hidden = args["include_hidden"].as_bool().unwrap_or(false);
    let dirs = args["dirs_only"].as_bool().unwrap_or(false);
    let max = args["max_entries"]
        .as_u64()
        .unwrap_or(200)
        .clamp(1, if tree { 2000 } else { 1000 }) as usize;
    let mut result = json!({"path":path,"resolved_path":resolved,"working_directory":cwd,"include_hidden":hidden,"dirs_only":dirs,"max_entries":max});
    if tree {
        let depth = args["max_depth"].as_u64().unwrap_or(2).min(8) as usize;
        let mut text = format!("{}\n", resolved.display());
        let mut count = 0;
        let mut truncated = false;
        tree_walk(
            &resolved,
            "",
            depth,
            max,
            hidden,
            dirs,
            &mut count,
            &mut truncated,
            &mut text,
        )?;
        if truncated {
            text.push_str("[truncated]\n");
        }
        result["tree"] = json!(text);
        result["max_depth"] = json!(depth);
        result["entry_count"] = json!(count);
        result["truncated"] = json!(truncated);
    } else {
        let (list, truncated) = entries(&resolved, hidden, dirs, max)?;
        result["entry_count"] = json!(list.len());
        result["entries"] = json!(list);
        result["truncated"] = json!(truncated);
    }
    Ok(result)
}
#[allow(clippy::too_many_arguments)]
fn tree_walk(
    path: &Path,
    prefix: &str,
    depth: usize,
    max: usize,
    hidden: bool,
    dirs: bool,
    count: &mut usize,
    truncated: &mut bool,
    text: &mut String,
) -> Result<()> {
    if depth == 0 {
        return Ok(());
    }
    let (list, more) = entries(path, hidden, dirs, max.saturating_sub(*count))?;
    *truncated |= more;
    for (i, v) in list.iter().enumerate() {
        if *count >= max {
            *truncated = true;
            break;
        }
        let last = i + 1 == list.len();
        let dir = v["type"] == "directory";
        text.push_str(&format!(
            "{prefix}{}{}{}\n",
            if last { "`-- " } else { "|-- " },
            v["name"].as_str().unwrap_or(""),
            if dir { "/" } else { "" }
        ));
        *count += 1;
        if dir {
            tree_walk(
                Path::new(v["path"].as_str().unwrap()),
                &format!("{prefix}{}", if last { "    " } else { "|   " }),
                depth - 1,
                max,
                hidden,
                dirs,
                count,
                truncated,
                text,
            )?;
        }
    }
    Ok(())
}
