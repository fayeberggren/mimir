use anyhow::{Context, Result, bail};
use std::path::Path;
use tokio::fs;

pub(super) async fn remove_directory_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn server_name() -> &'static str {
    if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    }
}

pub(super) async fn stage_runtime(source: &Path, staging: &Path, tag: &str) -> Result<()> {
    let mut entries = fs::read_dir(source)
        .await
        .context("Build produced no runtime directory")?;
    let mut binary_found = false;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let binary = name_str == server_name();
        let library = name_str.ends_with(".so")
            || name_str.contains(".so.")
            || name_str.ends_with(".dylib")
            || name_str.ends_with(".dll");
        if binary || library {
            fs::copy(entry.path(), staging.join(name)).await?;
            binary_found |= binary;
        }
    }
    if !binary_found {
        bail!("Build did not produce llama-server");
    }
    fs::write(staging.join(".mimir-version"), tag).await?;
    Ok(())
}

pub(super) async fn recover_install(output: &Path, backup: &Path) -> Result<()> {
    if fs::try_exists(backup).await? {
        if fs::try_exists(output).await? {
            remove_directory_if_exists(backup).await?;
        } else {
            fs::rename(backup, output).await?;
        }
    }
    Ok(())
}

pub(super) async fn install_staged(staging: &Path, output: &Path, backup: &Path) -> Result<()> {
    let had_runtime = fs::try_exists(output).await?;
    if had_runtime {
        fs::rename(output, backup).await?;
    }
    if let Err(error) = fs::rename(staging, output).await {
        if had_runtime {
            fs::rename(backup, output)
                .await
                .context("Runtime installation failed and rollback failed")?;
        }
        return Err(error.into());
    }
    remove_directory_if_exists(backup).await?;
    Ok(())
}
