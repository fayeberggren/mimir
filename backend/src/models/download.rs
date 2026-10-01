use super::tokenizer::validate_tokenizer;
use super::*;

pub(super) const QUANTS: &[&str] = &[
    "Q4_K_M", "Q4_K_S", "Q5_K_M", "Q5_K_S", "Q4_0", "Q3_K_M", "Q6_K", "Q8_0", "IQ4_XS", "IQ4_NL",
    "IQ3_M", "IQ3_S", "Q2_K", "IQ2_M", "IQ2_XS", "IQ2_S", "Q4_AWQ", "FP16", "FP32",
];

pub(super) fn is_gguf(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".gguf")
}

pub(super) fn is_mmproj(name: &str) -> bool {
    is_gguf(name) && name.to_ascii_lowercase().contains("mmproj")
}

pub(super) fn quant_priority(name: &str) -> usize {
    let name = name.to_ascii_uppercase();
    QUANTS
        .iter()
        .position(|quant| name.contains(quant))
        .unwrap_or(QUANTS.len())
}

pub(super) fn default_directory(repo: &str, gguf: &str) -> String {
    let mut directory = if repo.contains('/') {
        repo.to_owned()
    } else {
        format!("unknown/{repo}")
    };
    let priority = quant_priority(gguf);
    if priority < QUANTS.len() {
        directory.push_str(&format!("-{}", QUANTS[priority]));
    }
    directory
}

pub(super) fn split_gguf(path: &str) -> Option<(&str, u32, u32)> {
    let stem = path.strip_suffix(".gguf")?;
    let (prefix_and_part, total) = stem.rsplit_once("-of-")?;
    let (prefix, part) = prefix_and_part.rsplit_once('-')?;
    if part.len() != 5 || total.len() != 5 {
        return None;
    }
    let (part, total) = (part.parse::<u32>().ok()?, total.parse::<u32>().ok()?);
    (part > 0 && total > 0 && part <= total).then_some((prefix, part, total))
}

pub(super) fn select_files(
    files: &[ModelFile],
    request: &DownloadRequest,
) -> Result<Vec<ModelFile>> {
    let main = if request.gguf_path.is_empty() {
        files
            .iter()
            .filter(|file| is_gguf(file.path.name()) && !is_mmproj(file.path.name()))
            .min_by(|left, right| {
                (quant_priority(left.path.name()), &left.path.0)
                    .cmp(&(quant_priority(right.path.name()), &right.path.0))
            })
            .context("No suitable GGUF file found")?
    } else {
        files
            .iter()
            .find(|file| file.path.0 == request.gguf_path)
            .context("Selected GGUF file not found in repository")?
    };
    ensure!(
        is_gguf(main.path.name()) && !is_mmproj(main.path.name()),
        "Selected file must be a model GGUF"
    );
    let mut selected = vec![main];
    for (chosen, automatic, kind) in [
        (&request.mmproj_path, "mmproj", "projection"),
        (&request.tokenizer_path, "tokenizer", "tokenizer"),
    ] {
        let file = if chosen.is_empty() {
            if !request.gguf_path.is_empty() {
                None
            } else {
                files.iter().find(|file| {
                    if automatic == "mmproj" {
                        is_mmproj(file.path.name())
                    } else {
                        is_tokenizer(file.path.name())
                    }
                })
            }
        } else {
            Some(
                files
                    .iter()
                    .find(|file| &file.path.0 == chosen)
                    .with_context(|| format!("Selected {kind} file not found in repository"))?,
            )
        };
        if let Some(file) = file {
            ensure!(
                if kind == "projection" {
                    is_mmproj(file.path.name())
                } else {
                    is_tokenizer(file.path.name())
                },
                "Invalid selected {kind} file"
            );
            selected.push(file);
        }
    }
    let mut expanded = Vec::new();
    let mut paths = HashSet::new();
    let mut names = HashSet::new();
    for file in selected {
        let members = if let Some((prefix, _, total)) = split_gguf(&file.path.0) {
            (1..=total)
                .map(|part| {
                    let path = format!("{prefix}-{part:05}-of-{total:05}.gguf");
                    files
                        .iter()
                        .find(|file| file.path.0 == path)
                        .with_context(|| format!("Missing GGUF split {path}"))
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            vec![file]
        };
        for member in members {
            if paths.insert(member.path.0.clone()) {
                ensure!(
                    names.insert(member.path.name().to_owned()),
                    "Selected repository files have conflicting filenames"
                );
                expanded.push(member.clone());
            }
        }
    }
    Ok(expanded)
}

pub(super) async fn download_file(
    client: &Client,
    url: Url,
    directory: &Path,
    spec: &ModelFile,
    cancel: &CancellationToken,
    progress: impl Fn(u64),
) -> Result<u64> {
    let destination = directory.join(spec.path.name());
    match fs::symlink_metadata(&destination).await {
        Ok(metadata) => ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "Unsafe model file destination"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let temporary = directory.join(format!(
        ".{}.{}.part",
        spec.path.name(),
        uuid::Uuid::new_v4()
    ));
    let outcome = async {
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Download cancelled"),
            response = client.get(url).send() => response?.error_for_status()?,
        };
        let length = response.content_length();
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await?;
        let mut stream = response.bytes_stream();
        let mut hash = spec.sha256.as_ref().map(|_| Sha256::new());
        let mut bytes = 0_u64;
        let mut header = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Download cancelled"),
                chunk = stream.next() => match chunk { Some(chunk) => chunk?, None => break },
            };
            if header.len() < 64 {
                header.extend_from_slice(&chunk[..chunk.len().min(64 - header.len())]);
            }
            if let Some(hash) = &mut hash {
                hash.update(&chunk);
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Download cancelled"),
                result = output.write_all(&chunk) => result?,
            }
            bytes = bytes
                .checked_add(chunk.len() as u64)
                .context("Downloaded file is too large")?;
            if let Some(expected) = spec.size {
                ensure!(bytes <= expected, "Downloaded file exceeds expected size");
            }
            progress(bytes);
        }
        output.flush().await?;
        output.sync_all().await?;
        drop(output);
        ensure!(!cancel.is_cancelled(), "Download cancelled");
        ensure!(bytes > 0, "Downloaded file is empty");
        if let Some(expected) = spec.size.or(length) {
            ensure!(
                bytes == expected,
                "Downloaded file size does not match repository metadata"
            );
        }
        if let (Some(hash), Some(expected)) = (hash, &spec.sha256) {
            ensure!(
                hex::encode(hash.finalize()).eq_ignore_ascii_case(expected),
                "Downloaded file checksum mismatch"
            );
        }
        if is_gguf(spec.path.name()) {
            ensure!(
                header.starts_with(b"GGUF"),
                "Downloaded file is not a GGUF model"
            );
        }
        if is_tokenizer(spec.path.name()) {
            validate_tokenizer(&temporary, spec.path.name()).await?;
        }
        ensure!(!cancel.is_cancelled(), "Download cancelled");
        fs::rename(&temporary, &destination).await?;
        Ok(bytes)
    }
    .await;
    if outcome.is_err() {
        match fs::remove_file(&temporary).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, path = %temporary.display(), "Could not remove incomplete model download")
            }
        }
    }
    outcome
}

impl ModelManager {
    pub(super) async fn download_worker(
        &self,
        job: &DownloadJob,
        request: DownloadRequest,
    ) -> Result<()> {
        let info = self.model_info(&job.model_id, &job.cancel).await?;
        let repository = Repository::parse(&info)?;
        let files = select_files(&repository.files, &request)?;
        {
            let mut progress = lock(&job.progress);
            progress.total_files = files.len();
            progress.total_bytes = files
                .iter()
                .filter_map(|file| file.size)
                .try_fold(0_u64, |total, size| total.checked_add(size))
                .context("Model download size is too large")?;
            progress.sizes_known = files.iter().all(|file| file.size.is_some());
        }
        let directory = RelativePath::parse(&job.directory_name)?;
        let output = model_directory(&self.models_dir, &directory, true).await?;
        for file in files {
            ensure!(!job.cancel.is_cancelled(), "Download cancelled");
            let completed = {
                let mut progress = lock(&job.progress);
                progress.current_file = file.path.name().to_owned();
                progress.downloaded_bytes
            };
            let url = hub_url(
                &[],
                &job.model_id,
                &["resolve", &repository.revision, &file.path.0],
            )?;
            let bytes = download_file(&self.client, url, &output, &file, &job.cancel, |bytes| {
                lock(&job.progress).downloaded_bytes = completed.saturating_add(bytes);
            })
            .await?;
            let mut progress = lock(&job.progress);
            progress.downloaded_bytes = completed.saturating_add(bytes);
            progress.files_downloaded += 1;
        }
        // Tokenizer files may live in the base repository instead of the GGUF repository.
        if let Err(error) = self
            .install_tokenizers(&job.model_id, &output, &repository.base_models, &job.cancel)
            .await
        {
            ensure!(!job.cancel.is_cancelled(), "Download cancelled");
            tracing::warn!(%error, model = %job.model_id, "Could not install optional tokenizer files");
        }
        ensure!(!job.cancel.is_cancelled(), "Download cancelled");
        Ok(())
    }
}
