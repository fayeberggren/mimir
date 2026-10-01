use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::sync::CancellationToken;

pub fn health() -> Value {
    let path = binary();
    json!({"available":path.is_some(),"binary":path.clone().unwrap_or_default(),"reason":if path.is_some(){""}else{"bubblewrap is unavailable"}})
}
fn binary() -> Option<String> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join("bwrap"))
            .find(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
    })
}

pub fn assess(args: &Value) -> Value {
    let command = args["command"].as_str().unwrap_or("");
    let network = args["allow_network"].as_bool().unwrap_or(false);
    let mut matches = Vec::<String>::new();
    let mut destructive = false;
    let tokens = tokenize(command);
    let safe = [
        "pwd", "ls", "cat", "head", "tail", "wc", "rg", "grep", "egrep", "fgrep", "sed", "awk",
        "sort", "uniq", "cut", "tr", "echo", "printf", "date", "uname", "id", "whoami", "stat",
        "file", "du", "df", "find", "git", "readlink", "realpath", "basename", "dirname", "which",
        "true", "false", "test", "[", "cd",
    ];
    let mut expect = true;
    for (i, token) in tokens.iter().enumerate() {
        if [";", "|", "||", "&&", "&", "(", ")"].contains(&token.as_str()) {
            expect = true;
            continue;
        }
        if token.starts_with('>') || token == "<>" {
            matches.push("output redirection".into());
            continue;
        }
        if !expect {
            continue;
        }
        if token.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        }) {
            continue;
        }
        expect = false;
        let name = Path::new(token)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(token);
        if [
            "rm", "rmdir", "unlink", "shred", "truncate", "dd", "wipefs", "fdisk", "parted",
            "mkfs", "mkswap",
        ]
        .contains(&name)
            || name.starts_with("mkfs.")
        {
            destructive = true;
            matches.push(name.into());
        } else if !safe.contains(&name) {
            matches.push(format!("command {name}"));
        }
        let tail = tokens[i + 1..]
            .iter()
            .take_while(|s| ![";", "|", "||", "&&", "&"].contains(&s.as_str()))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if name == "git" {
            let sub = tail
                .iter()
                .find(|s| !s.starts_with('-'))
                .copied()
                .unwrap_or("");
            if ![
                "status",
                "diff",
                "log",
                "show",
                "rev-parse",
                "ls-files",
                "ls-tree",
                "describe",
                "blame",
                "check-ignore",
                "version",
                "help",
            ]
            .contains(&sub)
            {
                destructive |= ["reset", "restore", "clean", "checkout"].contains(&sub);
                matches.push(format!("git {sub}"));
            }
        }
        if name == "find"
            && tail.iter().any(|s| {
                matches!(
                    *s,
                    "-delete"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprintf"
                        | "-fls"
                )
            })
        {
            destructive |= tail.contains(&"-delete");
            matches.push("find mutation or command execution".into());
        }
        if name == "sed"
            && tail.iter().any(|s| {
                *s == "--in-place"
                    || s.starts_with("--in-place=")
                    || s.starts_with("-i")
                    || s.contains("w ")
                    || s.contains("e ")
            })
        {
            matches.push("sed mutation or command execution".into());
        }
        if name == "awk"
            && tail
                .iter()
                .any(|s| s.contains("system") || s.contains('>') || s.contains('|'))
        {
            matches.push("awk mutation or command execution".into());
        }
    }
    // Shell substitutions and expansion may execute commands beyond the visible command word.
    if command.contains("$(") || command.contains('`') || command.contains("${") {
        matches.push("shell evaluation".into());
    }
    if network {
        matches.push("network access".into());
    }
    matches.sort();
    matches.dedup();
    let approval = !matches.is_empty();
    json!({"requires_approval":approval,"risk_tier":if destructive{"destructive"}else if approval{"write"}else{"read"},"reason":if approval{format!("Sandboxed CLI command requests approval for {}.",matches.join(", "))}else{String::new()},"matched_terms":matches})
}
fn tokenize(command: &str) -> Vec<String> {
    let mut out = vec![];
    let mut token = String::new();
    let mut quote = None;
    let mut escaped = false;
    for c in command.chars() {
        if escaped {
            token.push(c);
            escaped = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                token.push(c);
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            continue;
        }
        if c.is_whitespace() {
            if !token.is_empty() {
                out.push(std::mem::take(&mut token));
            }
        } else if ";|&()<>".contains(c) {
            if !token.is_empty() {
                out.push(std::mem::take(&mut token));
            }
            out.push(c.to_string());
        } else {
            token.push(c);
        }
    }
    if !token.is_empty() {
        out.push(token);
    }
    out
}

pub async fn execute(
    config: &Value,
    cwd: &Path,
    cancel: CancellationToken,
    read_only: bool,
) -> Result<Value> {
    let binary = binary().context("bubblewrap is unavailable")?;
    let command = config["command"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("Sandbox tool is missing command")?;
    let network = config["allowNetwork"].as_bool().unwrap_or(false);
    let timeout = config["timeoutMs"]
        .as_u64()
        .unwrap_or(15000)
        .clamp(1000, 60000);
    let max = config["maxOutputBytes"]
        .as_u64()
        .unwrap_or(20000)
        .clamp(1000, 1000000) as usize;
    let workspace = std::fs::canonicalize(cwd)?;
    if !workspace.is_dir() {
        bail!("Workspace is not a directory");
    }
    let temp = std::env::temp_dir().join(format!("mimir-sandbox-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(temp.join("home"))?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(temp.clone());
    let mut process = Command::new(binary);
    process.args([
        "--die-with-parent",
        "--new-session",
        "--unshare-user",
        "--unshare-ipc",
        "--unshare-pid",
        "--unshare-uts",
    ]);
    if !network {
        process.arg("--unshare-net");
    }
    process.args(["--proc", "/proc", "--dev", "/dev"]);
    for path in ["/usr", "/bin", "/lib", "/lib64", "/etc"] {
        if Path::new(path).exists() {
            process.args(["--ro-bind", path, path]);
        }
    }
    process
        .args([
            "--tmpfs",
            "/tmp",
            "--dir",
            "/workspace",
            "--dir",
            "/home",
            "--bind",
        ])
        .arg(temp.join("home"))
        .arg("/home/sandbox");
    process
        .arg(if read_only { "--ro-bind" } else { "--bind" })
        .arg(&workspace)
        .arg("/workspace");
    if network && Path::new("/run/systemd/resolve").exists() {
        process.args(["--ro-bind", "/run/systemd/resolve", "/run/systemd/resolve"]);
    }
    process.args([
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/local/bin:/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/home/sandbox",
        "--setenv",
        "LANG",
        "C.UTF-8",
        "--chdir",
        "/workspace",
        "--",
        "/bin/sh",
        "-c",
        command,
    ]);
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = process.spawn().context("Failed to start sandbox")?;
    let mut stdout = child.stdout.take().context("Missing sandbox stdout")?;
    let mut stderr = child.stderr.take().context("Missing sandbox stderr")?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut out_open = true;
    let mut err_open = true;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut limited = false;
    let deadline = tokio::time::sleep(Duration::from_millis(timeout));
    tokio::pin!(deadline);
    let mut buffer_out = [0u8; 8192];
    let mut buffer_err = [0u8; 8192];
    let status = loop {
        tokio::select! {
            _=cancel.cancelled()=>{cancelled=true;break None;},
            _=&mut deadline=>{timed_out=true;break None;},
            status=child.wait(),if !out_open&&!err_open=>{break Some(status?);},
            n=stdout.read(&mut buffer_out),if out_open=>{let n=n?;if n==0{out_open=false;}else{let keep=n.min(max.saturating_sub(out.len()+err.len()));out.extend_from_slice(&buffer_out[..keep]);if keep<n{limited=true;break None;}}},
            n=stderr.read(&mut buffer_err),if err_open=>{let n=n?;if n==0{err_open=false;}else{let keep=n.min(max.saturating_sub(out.len()+err.len()));err.extend_from_slice(&buffer_err[..keep]);if keep<n{limited=true;break None;}}},
        }
    };
    let status = if let Some(status) = status {
        status
    } else {
        child.kill().await?;
        child.wait().await?
    };
    let success = status.success() && !timed_out && !cancelled && !limited;
    let mut result = json!({"success":success,"sandboxed":true,"command":command,"working_directory":workspace,"network_enabled":network,"exit_code":status.code().unwrap_or(-1),"timed_out":timed_out,"cancelled":cancelled,"output_truncated":limited,"stdout":String::from_utf8_lossy(&out),"stderr":String::from_utf8_lossy(&err)});
    if success {
        result["output"] = if !out.is_empty() {
            result["stdout"].clone()
        } else if !err.is_empty() {
            result["stderr"].clone()
        } else {
            json!("Command completed with no output.")
        };
    } else {
        result["error"] = json!(if cancelled {
            "Tool execution cancelled".into()
        } else if timed_out {
            "Sandbox execution timed out".into()
        } else if limited {
            "Sandbox output limit exceeded".into()
        } else {
            format!("Command exited with code {}", status.code().unwrap_or(-1))
        });
    }
    Ok(result)
}
pub async fn calculate_batch(args: &Value, cancel: CancellationToken) -> Result<Value> {
    const RUNNER: &str = r#"import json, math, statistics, itertools
from pathlib import Path
safe = {k:globals()['__builtins__'][k] for k in []} if isinstance(__builtins__,dict) else {}
import builtins
safe = {k:getattr(builtins,k) for k in ['abs','all','any','bool','dict','enumerate','float','int','len','list','max','min','pow','range','round','set','sorted','str','sum','tuple','zip']}
try:
    request=json.loads(Path('/workspace/request.json').read_text())
    scope={'__builtins__':safe,'input_data':request.get('input',{}),'itertools':itertools,'math':math,'statistics':statistics}
    exec(compile(request.get('program',''),'<calculator_batch>','exec'),scope,scope)
    if 'result' not in scope: raise RuntimeError('Program must assign result')
    output=json.dumps(scope['result'],separators=(',',':'),allow_nan=False)
    if len(output)>20000: raise RuntimeError('Result is too large')
    print(json.dumps({'sandboxed':True,'language':'python','result':scope['result'],'output':output},separators=(',',':'),allow_nan=False))
except Exception as exc:
    print(json.dumps({'error':str(exc)},separators=(',',':')))
"#;
    let root = std::env::temp_dir().join(format!("mimir-calc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root)?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    crate::storage::write_json(&root.join("request.json"), args)?;
    std::fs::write(root.join("runner.py"), RUNNER)?;
    let result=execute(&json!({"command":"python3 /workspace/runner.py","timeoutMs":15000,"maxOutputBytes":200000}),&root,cancel,true).await?;
    if result.get("error").is_some() {
        return Ok(result);
    }
    serde_json::from_str(result["stdout"].as_str().unwrap_or("").trim())
        .context("Calculator batch returned invalid JSON")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mutation_and_substitution_need_approval() {
        assert_eq!(
            assess(&json!({"command":"git status && rg needle ."}))["requires_approval"],
            false
        );
        for command in [
            "rm file",
            "python3 -c 'open(\"f\",\"w\")'",
            "echo $(touch x)",
            "git reset --hard",
            "find . -delete",
            "sed -i s/a/b/ f",
        ] {
            assert_eq!(
                assess(&json!({"command":command}))["requires_approval"],
                true,
                "{command}"
            );
        }
    }
    #[tokio::test]
    async fn sandbox_enforces_read_only_and_reaps_cancelled_commands() {
        if binary().is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file.txt");
        std::fs::write(&file, "before").unwrap();
        let read = execute(
            &json!({"command":"cat file.txt"}),
            root.path(),
            CancellationToken::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(read["stdout"], "before");
        assert_eq!(read["success"], true);
        let write = execute(
            &json!({"command":"printf changed > file.txt"}),
            root.path(),
            CancellationToken::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(write["success"], false);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            trigger.cancel();
        });
        let stopped = tokio::time::timeout(
            Duration::from_secs(2),
            execute(&json!({"command":"sleep 30"}), root.path(), cancel, true),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(stopped["cancelled"], true);
        timer.await.unwrap();
    }
}
