use super::{BackendBuilder, Stage, append_log};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{fs, io::AsyncWriteExt};

impl BackendBuilder {
    pub(super) async fn download_source(&self, tag: &str, target: &Path, log: &Path) -> Result<()> {
        let partial = target.with_extension("tar.gz.part");
        let url = format!("https://github.com/ggml-org/llama.cpp/archive/refs/tags/{tag}.tar.gz");
        append_log(log, &format!("[BackendBuilder] Downloading {url}\n")).await?;
        let result = async {
            let response = tokio::select! {
                _ = self.shutdown.cancelled() => bail!("Build cancelled"),
                response = self.client.get(url).send() => response?,
            }.error_for_status()?;
            let total = response.content_length();
            let mut stream = response.bytes_stream();
            let mut file = fs::File::create(&partial).await?;
            let mut bytes = 0u64;
            let mut last_percent = 0;
            loop {
                let chunk = tokio::select! {
                    _ = self.shutdown.cancelled() => bail!("Build cancelled"),
                    chunk = tokio::time::timeout(Duration::from_secs(120), stream.next()) => chunk.context("Source download timed out")?,
                };
                let Some(chunk) = chunk else { break };
                let chunk = chunk?;
                bytes += chunk.len() as u64;
                if bytes > 256 * 1024 * 1024 { bail!("Source archive exceeds 256 MiB"); }
                file.write_all(&chunk).await?;
                if let Some(total) = total.filter(|total| *total > 0) {
                    let percent = ((bytes.saturating_mul(100) / total).min(100)) as u8;
                    if percent != last_percent {
                        self.progress(Stage::Download, Some(percent)).await;
                        last_percent = percent;
                    }
                }
            }
            if bytes == 0 || total.is_some_and(|total| total != bytes) {
                bail!("Incomplete source archive download");
            }
            file.sync_all().await?;
            drop(file);
            fs::rename(&partial, target).await?;
            Ok(())
        }.await;
        if result.is_err() {
            let _ = fs::remove_file(&partial).await;
        }
        self.progress(Stage::Download, Some(100)).await;
        result
    }
}

pub(super) fn unpack_source(archive: &Path, destination: &Path) -> Result<PathBuf> {
    let file = std::fs::File::open(archive)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.unpack(destination)
        .context("Invalid llama.cpp source archive")?;
    let roots = std::fs::read_dir(destination)?.collect::<std::io::Result<Vec<_>>>()?;
    if roots.len() != 1 || !roots[0].file_type()?.is_dir() {
        bail!("Source archive must contain one directory");
    }
    let root = roots[0].path();
    if !root.join("CMakeLists.txt").is_file() {
        bail!("Source archive is missing CMakeLists.txt");
    }
    Ok(root)
}
