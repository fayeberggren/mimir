use super::*;

pub(super) const HUB: &str = "https://huggingface.co";

pub(super) fn repo_id(value: &str) -> Result<String> {
    let value = value.strip_prefix("llamacpp::").unwrap_or(value);
    let parts: Vec<_> = value.split('/').collect();
    ensure!(
        (1..=2).contains(&parts.len())
            && parts.iter().all(|part| {
                !part.is_empty()
                    && part.len() <= 128
                    && *part != "."
                    && *part != ".."
                    && !part.contains("..")
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            }),
        "Invalid Hugging Face model_id"
    );
    Ok(value.to_owned())
}

#[derive(Clone, Debug)]
pub(super) struct ModelFile {
    pub(super) path: RelativePath,
    pub(super) size: Option<u64>,
    pub(super) sha256: Option<String>,
}

pub(super) struct Repository {
    pub(super) revision: String,
    pub(super) files: Vec<ModelFile>,
    pub(super) base_models: Vec<String>,
}

impl Repository {
    pub(super) fn parse(info: &Value) -> Result<Self> {
        let siblings = info["siblings"]
            .as_array()
            .context("Hugging Face returned no file listing")?;
        let files = siblings
            .iter()
            .map(|item| {
                let path = RelativePath::parse(
                    item["rfilename"]
                        .as_str()
                        .context("Invalid repository filename")?,
                )?;
                let sha256 = item["lfs"]["sha256"].as_str().map(str::to_owned);
                if let Some(hash) = &sha256 {
                    ensure!(
                        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                        "Invalid file checksum"
                    );
                }
                Ok(ModelFile {
                    path,
                    size: item["size"]
                        .as_u64()
                        .or_else(|| item["lfs"]["size"].as_u64()),
                    sha256,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let base = &info["cardData"]["base_model"];
        let base_models = if let Some(base) = base.as_str() {
            vec![base.to_owned()]
        } else {
            base.as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok(Self {
            revision: info["sha"]
                .as_str()
                .filter(|sha| !sha.is_empty())
                .unwrap_or("main")
                .to_owned(),
            files,
            base_models,
        })
    }
}

pub(super) fn hub_url(prefix: &[&str], model: &str, suffix: &[&str]) -> Result<Url> {
    let mut url = Url::parse(HUB)?;
    let mut segments = url
        .path_segments_mut()
        .map_err(|_| anyhow!("Invalid Hugging Face URL"))?;
    segments.clear();
    segments.extend(prefix.iter().copied());
    segments.extend(model.split('/'));
    for segment in suffix {
        segments.extend(segment.split('/'));
    }
    drop(segments);
    Ok(url)
}

impl ModelManager {
    pub(super) async fn model_info(
        &self,
        model: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let url = hub_url(&["api", "models"], model, &[])?;
        let request = self
            .client
            .get(url)
            .query(&[("blobs", "true")])
            .timeout(Duration::from_secs(30));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Download cancelled"),
            result = async { request.send().await?.error_for_status()?.json::<Value>().await } => Ok(result?),
        }
    }
}
