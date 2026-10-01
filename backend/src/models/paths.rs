use super::*;

#[derive(Clone, Debug)]
pub(super) struct RelativePath(pub(super) String);

impl RelativePath {
    pub(super) fn parse(value: &str) -> Result<Self> {
        ensure!(
            !value.is_empty() && value.len() <= 1024,
            "Invalid empty or oversized path"
        );
        ensure!(
            !value.contains('\\') && !value.chars().any(char::is_control),
            "Invalid path characters"
        );
        ensure!(
            value
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
                && Path::new(value)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "Path must remain inside the models directory"
        );
        Ok(Self(value.to_owned()))
    }

    pub(super) fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }
}

pub(super) async fn model_directory(
    root: &Path,
    directory: &RelativePath,
    create: bool,
) -> Result<PathBuf> {
    if create {
        fs::create_dir_all(root).await?;
    }
    let root = fs::canonicalize(root)
        .await
        .context("Models directory not found")?;
    let mut path = root.clone();
    for part in directory.0.split('/') {
        path.push(part);
        if create {
            match fs::create_dir(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        let metadata = fs::symlink_metadata(&path)
            .await
            .context("Model directory not found")?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "Model directory contains a symlink or non-directory"
        );
    }
    ensure!(
        fs::canonicalize(&path).await?.starts_with(root),
        "Model directory escapes models root"
    );
    Ok(path)
}
