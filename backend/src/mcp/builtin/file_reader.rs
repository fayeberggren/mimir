use super::document::{eol, lines, version};
use super::filesystem::{read_bounded, resolve};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;
const MAX_READ_BYTES: u64 = 64 * 1024 * 1024;

pub fn read_file(args: &Value, cwd: &Path) -> Result<Value> {
    let path = args["path"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("path is required")?;
    let resolved = resolve(path, cwd)?;
    let bytes = read_bounded(&resolved, MAX_READ_BYTES)?;
    if let Some(i) = bytes.iter().position(|b| *b == 0) {
        bail!("Refusing to read likely binary file; found NUL byte at byte offset {i}");
    }
    let text = String::from_utf8_lossy(&bytes);
    let replaced = matches!(text, std::borrow::Cow::Owned(_));
    let all = lines(&text);
    let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
    let max_lines = args["max_lines"].as_u64().unwrap_or(200).clamp(1, 5000) as usize;
    let max_chars = args["max_chars"].as_u64().unwrap_or(20000).clamp(1, 200000) as usize;
    let selected: Vec<_> = all.iter().skip(start - 1).take(max_lines).collect();
    let begin = selected.first().map(|l| l.start).unwrap_or(text.len());
    let wanted_end = selected.last().map(|l| l.end).unwrap_or(begin);
    let mut end = begin + max_chars.min(wanted_end - begin);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let content = &text[begin..end];
    let count = selected.iter().filter(|l| l.start < end).count();
    let by_chars = end < wanted_end;
    let by_lines = selected.len() == max_lines && wanted_end < text.len();
    let mut metadata = json!({});
    let mut blank = Vec::new();
    let mut truncated = Vec::new();
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    let mut ending_codes = Vec::new();
    for (i, l) in selected.iter().enumerate().take(count) {
        if l.start == l.body_end {
            blank.push(start + i);
        }
        if end < l.end {
            truncated.push(start + i);
        }
        let ending = if end < l.end {
            "none"
        } else {
            match &text[l.body_end..l.end] {
                "\n" => "lf",
                "\r\n" => "crlf",
                "\r" => "other",
                _ => "none",
            }
        };
        *counts.entry(ending).or_default() += 1;
        ending_codes.push((start + i, ending));
    }
    if count > 0 {
        metadata["first_line"] = json!(start);
        metadata["last_line"] = json!(start + count - 1);
        let dominant = ["lf", "crlf", "none", "other"]
            .into_iter()
            .max_by_key(|s| (counts.get(s).copied().unwrap_or(0), usize::from(*s == "lf")))
            .unwrap_or("lf");
        metadata["line_endings"] = json!({"dominant":dominant,"mixed":counts.len()>1});
        if counts.len() > 1 {
            let overrides = ending_codes
                .iter()
                .filter(|(_, ending)| *ending != dominant)
                .collect::<Vec<_>>();
            metadata["line_endings"]["non_dominant_lines"] = json!(
                overrides
                    .iter()
                    .take(100)
                    .map(|(line, ending)| format!("{line}:{ending}"))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            metadata["line_endings"]["non_dominant_lines_truncated"] = json!(overrides.len() > 100);
        }
        for (k, n) in counts {
            metadata["line_endings"][k] = json!(n);
        }
        if !blank.is_empty() {
            metadata["blank_line_ranges"] = json!(ranges(&blank));
        }
        if !truncated.is_empty() {
            metadata["truncated_line_ranges"] = json!(ranges(&truncated));
        }
    }
    let mut result = json!({"path":path,"resolved_path":resolved,"working_directory":cwd,"size_bytes":bytes.len(),"version":version(&bytes),"encoding":"utf-8","eol":eol(&text),"has_trailing_newline":text.ends_with(['\r','\n']),"start_line":start,"end_line":start+count-1,"lines_read":count,"max_lines":max_lines,"max_chars":max_chars,"content_format":"plain","content_is_exact_file_text":!replaced,"content":content,"line_metadata":metadata,"truncated":by_chars||by_lines,"truncated_by_lines":by_lines,"truncated_by_chars":by_chars,"utf8_replacements":replaced,"control_bytes_escaped":false,"total_lines_known":true,"total_lines":all.len(),"view":"plain"});
    if by_chars || by_lines {
        result["next_start_line"] = json!(if by_chars {
            start + count.saturating_sub(1)
        } else {
            start + count
        });
    }
    if args["view"] == "numbered"
        || args["include_numbered_view"] == true
        || args["include_line_numbers"] == true
    {
        result["view"] = json!("numbered");
        result["numbered_content"] = json!(
            lines(content)
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{} | {}", start + i, &content[l.start..l.end]))
                .collect::<String>()
        );
    }
    Ok(result)
}
fn ranges(values: &[usize]) -> String {
    let mut groups = vec![];
    let mut i = 0;
    while i < values.len() {
        let first = values[i];
        let mut last = first;
        while i + 1 < values.len() && values[i + 1] == last + 1 {
            i += 1;
            last = values[i];
        }
        groups.push(if first == last {
            first.to_string()
        } else {
            format!("{first}-{last}")
        });
        i += 1;
    }
    groups.join(",")
}
