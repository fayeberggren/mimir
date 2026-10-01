use super::*;

pub(super) const TOKENIZERS: &[&str] = &[
    "tokenizer.json",
    "tokenizer_config.json",
    "special_tokens_map.json",
    "vocab.json",
    "merges.txt",
    "tokenizer.model",
    "added_tokens.json",
];

pub(super) fn is_tokenizer(name: &str) -> bool {
    TOKENIZERS.contains(&name) || name.ends_with(".tiktoken")
}

pub(super) fn tokenizer_repositories(repo: &str) -> Vec<String> {
    let mut candidates = vec![repo.to_owned()];
    let mut base = repo.to_owned();
    for quant in QUANTS {
        if base.to_ascii_uppercase().ends_with(&format!("-{quant}")) {
            base.truncate(base.len() - quant.len() - 1);
            candidates.push(base.clone());
            break;
        }
    }
    for suffix in ["-ggufs", "-gguf", "-4bit", "-8bit"] {
        if base.to_ascii_lowercase().ends_with(suffix) {
            base.truncate(base.len() - suffix.len());
            if repo_id(&base).is_ok() && !candidates.contains(&base) {
                candidates.push(base);
            }
            break;
        }
    }
    candidates
}

pub(super) async fn validate_tokenizer(path: &Path, name: &str) -> Result<()> {
    let bytes = fs::read(path).await?;
    ensure!(!bytes.is_empty(), "Empty tokenizer file");
    if name.ends_with(".json") {
        let value: Value = serde_json::from_slice(&bytes).context("Invalid tokenizer JSON")?;
        ensure!(value.is_object(), "Tokenizer JSON must contain an object");
        if name == "tokenizer.json" {
            ensure!(
                value["model"].is_object(),
                "tokenizer.json has no tokenizer model"
            );
        }
    } else {
        let header = String::from_utf8_lossy(&bytes[..bytes.len().min(64)]).to_ascii_lowercase();
        ensure!(
            !header.trim_start().starts_with("<!doctype")
                && !header.trim_start().starts_with("<html"),
            "Tokenizer response contains an HTML error page"
        );
    }
    Ok(())
}

impl ModelManager {
    pub(super) async fn install_tokenizers(
        &self,
        repo: &str,
        directory: &Path,
        base_models: &[String],
        cancel: &CancellationToken,
    ) -> Result<usize> {
        let mut repositories = vec![repo.to_owned()];
        for base in base_models {
            if let Ok(base) = repo_id(base)
                && !repositories.contains(&base)
            {
                repositories.push(base);
            }
        }
        for candidate in tokenizer_repositories(repo) {
            if !repositories.contains(&candidate) {
                repositories.push(candidate);
            }
        }
        let mut tried = HashSet::new();
        while !repositories.is_empty() && tried.len() < 32 {
            let repo = repositories.remove(0);
            if !tried.insert(repo.clone()) {
                continue;
            }
            ensure!(!cancel.is_cancelled(), "Download cancelled");
            let info = match self.model_info(&repo, cancel).await {
                Ok(info) => info,
                Err(error)
                    if error
                        .downcast_ref::<reqwest::Error>()
                        .and_then(reqwest::Error::status)
                        == Some(StatusCode::NOT_FOUND) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let repository = Repository::parse(&info)?;
            for base in repository.base_models.iter().rev() {
                if let Ok(base) = repo_id(base)
                    && !tried.contains(&base)
                    && !repositories.contains(&base)
                {
                    repositories.insert(0, base);
                }
            }
            let Some(files) = tokenizer_set(&repository.files) else {
                continue;
            };
            let staging = directory.join(format!(".tokenizer-{}.part", uuid::Uuid::new_v4()));
            fs::create_dir(&staging).await?;
            let outcome = async {
                for file in &files {
                    let url =
                        hub_url(&[], &repo, &["resolve", &repository.revision, &file.path.0])?;
                    download_file(&self.client, url, &staging, file, cancel, |_| {}).await?;
                }
                ensure!(!cancel.is_cancelled(), "Download cancelled");
                publish_tokenizers(
                    staging.clone(),
                    directory.to_owned(),
                    files
                        .iter()
                        .map(|file| file.path.name().to_owned())
                        .collect(),
                )
                .await?;
                Ok(files.len())
            }
            .await;
            // Preserve backup files if an I/O error prevented rollback.
            let backups_remain =
                if let Ok(mut backups) = fs::read_dir(staging.join(".previous")).await {
                    backups.next_entry().await?.is_some()
                } else {
                    false
                };
            if outcome.is_ok() || !backups_remain {
                let _ = fs::remove_dir_all(&staging).await;
            }
            return outcome;
        }
        Ok(0)
    }
}

pub(super) fn tokenizer_set(files: &[ModelFile]) -> Option<Vec<ModelFile>> {
    let mut directories: BTreeMap<&str, Vec<ModelFile>> = BTreeMap::new();
    for file in files.iter().filter(|file| is_tokenizer(file.path.name())) {
        let parent = file
            .path
            .0
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .unwrap_or("");
        directories.entry(parent).or_default().push(file.clone());
    }
    directories.into_values().find(|files| {
        let names: HashSet<_> = files.iter().map(|file| file.path.name()).collect();
        names.contains("tokenizer.json")
            || names.contains("tokenizer.model")
            || (names.contains("vocab.json") && names.contains("merges.txt"))
            || names.iter().any(|name| name.ends_with(".tiktoken"))
    })
}

pub(super) async fn publish_tokenizers(
    staging: PathBuf,
    directory: PathBuf,
    names: Vec<String>,
) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let backup = staging.join(".previous");
        std::fs::create_dir(&backup)?;
        let mut previous = Vec::new();
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_tokenizer(&name) {
                ensure!(entry.file_type()?.is_file(), "Unsafe tokenizer destination");
                previous.push(name);
            }
        }
        let mut backed_up = Vec::new();
        let mut published = Vec::new();
        let outcome = (|| -> Result<()> {
            for name in &previous {
                std::fs::rename(directory.join(name), backup.join(name))?;
                backed_up.push(name);
            }
            for name in &names {
                std::fs::rename(staging.join(name), directory.join(name))?;
                published.push(name);
            }
            #[cfg(unix)]
            std::fs::File::open(&directory)?.sync_all()?;
            Ok(())
        })();
        if let Err(error) = outcome {
            for name in published {
                std::fs::remove_file(directory.join(name))
                    .context("Could not roll back tokenizer installation")?;
            }
            for name in backed_up {
                std::fs::rename(backup.join(name), directory.join(name))
                    .context("Could not restore previous tokenizer files")?;
            }
            return Err(error);
        }
        Ok(())
    })
    .await?
}
