use super::Inference;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufReader, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use walkdir::WalkDir;

#[derive(Clone, Debug)]
pub(super) struct LocalModel {
    pub(super) id: String,
    pub(super) path: PathBuf,
    pub(super) files: Vec<PathBuf>,
    pub(super) mmproj: Option<PathBuf>,
    pub(super) has_tokenizer: bool,
    pub(super) context_length: u64,
    pub(super) uses_mrope: bool,
}

impl LocalModel {
    fn as_json(&self, loaded: bool) -> Value {
        json!({"id": format!("llamacpp::{}", self.id), "name": self.id,
            "source": "llamacpp", "context_length": self.context_length,
            "max_tokens": 8192, "loaded": loaded, "has_tokenizer": self.has_tokenizer,
            "has_mmproj": self.mmproj.is_some(), "uses_mrope": self.uses_mrope})
    }
}

impl Inference {
    pub(super) async fn local_models(&self) -> Result<Vec<LocalModel>> {
        let root = self.paths.models_dir.clone();
        let context = self.config.get_i64("llamacppCtxSize").max(0) as u64;
        tokio::task::spawn_blocking(move || scan_models(&root, context)).await?
    }

    pub async fn lmstudio_models(&self) -> Result<Value> {
        let endpoint = self.lmstudio_endpoint()?;
        let result = self
            .request_json(
                &endpoint,
                self.client
                    .get(format!("{}/v1/models", endpoint.url))
                    .timeout(Duration::from_secs(5)),
            )
            .await?;
        let mut native = Value::Null;
        for path in ["/api/v1/models", "/api/v0/models"] {
            if let Ok(models) = self
                .request_json(
                    &endpoint,
                    self.client
                        .get(format!("{}{path}", endpoint.url))
                        .timeout(Duration::from_secs(3)),
                )
                .await
            {
                native = models;
                break;
            }
        }
        let source = result["data"]
            .as_array()
            .or_else(|| result.as_array())
            .context("LM Studio returned an invalid model list")?;
        let mut models = Vec::new();
        for model in source {
            let Some(id) = model["id"].as_str() else {
                continue;
            };
            let native_model = native_model(&native, id);
            let context_length = native_model
                .and_then(|model| effective_context_length(model, id))
                .or_else(|| context_length(model))
                .or_else(|| context_length(&model["architecture"]))
                .unwrap_or(65536);
            let max_tokens = [
                "max_tokens",
                "maxTokens",
                "max_completion_tokens",
                "maxCompletionTokens",
            ]
            .iter()
            .find_map(|key| positive_integer(&model[key]))
            .unwrap_or(8192);
            models.push(
                json!({"id":format!("lmstudio::{id}"),"name":native_model.and_then(|model| model["display_name"].as_str()).or_else(||model["name"].as_str()).unwrap_or(id),
                "source":"lmstudio","context_length":context_length,"max_tokens":max_tokens}),
            );
        }
        Ok(json!({"data":models}))
    }

    pub async fn models(&self) -> Result<Value> {
        let mut models = Vec::new();
        if let Ok(remote) = self.lmstudio_models().await
            && let Some(remote) = remote["data"].as_array()
        {
            models.extend(remote.iter().cloned());
        }
        let local = self.local_models().await?;
        let statuses = self.router_models().await.unwrap_or(Value::Null);
        for model in local {
            let loaded = statuses["data"].as_array().is_some_and(|statuses| {
                statuses.iter().any(|status| {
                    status["id"].as_str() == Some(&model.id)
                        && status.pointer("/status/value").and_then(Value::as_str) == Some("loaded")
                })
            });
            models.push(model.as_json(loaded));
        }
        Ok(json!({"data":models}))
    }

    pub(super) async fn router_models(&self) -> Result<Value> {
        let endpoint = self
            .running_endpoint()
            .await?
            .context("llama.cpp router is not running")?;
        self.request_json(
            &endpoint,
            self.client
                .get(format!("{}/models", endpoint.url))
                .timeout(Duration::from_secs(5)),
        )
        .await
    }
}

fn native_model<'a>(native: &'a Value, id: &str) -> Option<&'a Value> {
    native["models"]
        .as_array()
        .or_else(|| native["data"].as_array())?
        .iter()
        .find(|model| {
            model["key"].as_str() == Some(id)
                || model["id"].as_str() == Some(id)
                || model["loaded_instances"]
                    .as_array()
                    .is_some_and(|instances| {
                        instances
                            .iter()
                            .any(|instance| instance["id"].as_str() == Some(id))
                    })
        })
}

fn effective_context_length(model: &Value, id: &str) -> Option<u64> {
    let loaded = model["loaded_instances"].as_array();
    loaded
        .and_then(|instances| {
            instances
                .iter()
                .find(|instance| instance["id"].as_str() == Some(id))
                .or_else(|| instances.first())
        })
        .and_then(|instance| context_length(&instance["config"]))
        .or_else(|| context_length(model))
}

fn positive_integer(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        .filter(|value| *value > 0)
}

fn context_length(model: &Value) -> Option<u64> {
    [
        "max_context_length",
        "maxContextLength",
        "context_length",
        "contextLength",
        "context_window",
        "contextWindow",
        "max_position_embeddings",
        "maxPositionEmbeddings",
    ]
    .into_iter()
    .find_map(|key| positive_integer(&model[key]))
}

pub(super) fn router_preset(models: &[LocalModel]) -> Result<String> {
    let mut preset = String::from("version = 1\n\n");
    for model in models {
        ensure!(
            !model.id.contains(['\r', '\n', '[', ']']),
            "Model ID cannot be represented in a llama.cpp preset: {}",
            model.id
        );
        let path = model.path.to_string_lossy();
        ensure!(
            !path.contains(['\r', '\n']),
            "Model path contains a newline"
        );
        preset.push_str(&format!("[{}]\nmodel = {path}\n", model.id));
        if let Some(mmproj) = &model.mmproj {
            let mmproj = mmproj.to_string_lossy();
            ensure!(
                !mmproj.contains(['\r', '\n']),
                "Projector path contains a newline"
            );
            preset.push_str(&format!("mmproj = {mmproj}\n"));
        }
        preset.push('\n');
    }
    Ok(preset)
}

fn scan_models(root: &Path, fallback_context: u64) -> Result<Vec<LocalModel>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let root = fs::canonicalize(root)?;
    let mut directories: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for entry in WalkDir::new(&root).follow_links(true) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error,"Skipping inaccessible model path");
                continue;
            }
        };
        if entry.file_type().is_file()
            && entry.path().extension().is_some_and(|ext| ext == "gguf")
            && !entry.file_name().to_string_lossy().contains("mmproj")
        {
            directories
                .entry(
                    entry
                        .path()
                        .parent()
                        .context("Model has no parent directory")?
                        .to_owned(),
                )
                .or_default()
                .push(entry.into_path());
        }
    }
    let mut models = BTreeMap::new();
    for (directory, mut files) in directories {
        files.sort();
        let mmproj = fs::read_dir(&directory)?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "gguf")
                    && path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().contains("mmproj"))
            })
            .min();
        let has_tokenizer = [
            "tokenizer.json",
            "tokenizer_config.json",
            "vocab.json",
            "special_tokens_map.json",
        ]
        .iter()
        .any(|name| directory.join(name).is_file());
        let mut grouped = BTreeMap::<String, Vec<PathBuf>>::new();
        for path in files {
            let stem = path
                .file_stem()
                .context("Model filename has no stem")?
                .to_string_lossy();
            let (name, _) = shard_name(&stem);
            grouped.entry(name.to_owned()).or_default().push(path);
        }
        grouped.retain(|_, files| {
            files
                .first()
                .and_then(|path| path.file_stem())
                .is_some_and(|stem| shard_name(&stem.to_string_lossy()).1)
        });
        let directory_id = directory
            .strip_prefix(&root)?
            .to_string_lossy()
            .replace('\\', "/");
        let single = grouped.len() == 1;
        for (name, files) in grouped {
            let path = files[0].clone();
            let id = if directory == root {
                name
            } else if single {
                directory_id.clone()
            } else {
                format!("{directory_id}/{name}")
            };
            let metadata = read_gguf_metadata(&path).unwrap_or_default();
            let context_length = metadata.context_length.unwrap_or(if fallback_context > 0 {
                fallback_context
            } else {
                65536
            });
            models.insert(
                id.clone(),
                LocalModel {
                    id,
                    path,
                    files,
                    mmproj: mmproj.clone(),
                    has_tokenizer,
                    context_length,
                    uses_mrope: metadata.uses_mrope,
                },
            );
        }
    }
    Ok(models.into_values().collect())
}

fn shard_name(stem: &str) -> (&str, bool) {
    let Some((name, suffix)) = stem.rsplit_once('-') else {
        return (stem, true);
    };
    if suffix.len() != 5 || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return (stem, true);
    }
    let Some((name, part)) = name.rsplit_once("-of") else {
        return (stem, true);
    };
    let Some((base, index)) = name.rsplit_once('-') else {
        return (stem, true);
    };
    if !part.is_empty() || index.len() != 5 || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return (stem, true);
    };
    (base, index == "00001")
}

#[derive(Default)]
struct GgufMetadata {
    context_length: Option<u64>,
    uses_mrope: bool,
}

struct GgufReader {
    reader: BufReader<File>,
    remaining: u64,
}

impl GgufReader {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        ensure!(self.remaining >= N as u64, "Truncated GGUF metadata");
        let mut bytes = [0; N];
        self.reader.read_exact(&mut bytes)?;
        self.remaining -= N as u64;
        Ok(bytes)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    fn string(&mut self) -> Result<String> {
        let length = self.u64()?;
        ensure!(
            length <= self.remaining && length <= 1024 * 1024,
            "Invalid GGUF metadata string length"
        );
        let mut bytes = vec![0; usize::try_from(length)?];
        self.reader.read_exact(&mut bytes)?;
        self.remaining -= length;
        Ok(String::from_utf8(bytes)?)
    }
    fn skip(&mut self, length: u64) -> Result<()> {
        ensure!(length <= self.remaining, "Truncated GGUF metadata");
        self.reader.seek_relative(i64::try_from(length)?)?;
        self.remaining -= length;
        Ok(())
    }
    fn skip_value(&mut self, kind: u32) -> Result<()> {
        match kind {
            8 => {
                let length = self.u64()?;
                self.skip(length)
            }
            9 => {
                let element_kind = self.u32()?;
                let count = self.u64()?;
                if element_kind == 8 {
                    ensure!(count <= self.remaining / 8, "Invalid GGUF array length");
                    for _ in 0..count {
                        let length = self.u64()?;
                        self.skip(length)?;
                    }
                    Ok(())
                } else {
                    let size =
                        primitive_size(element_kind).context("Invalid GGUF array element type")?;
                    self.skip(
                        count
                            .checked_mul(size)
                            .context("GGUF array size overflow")?,
                    )
                }
            }
            _ => {
                let size = primitive_size(kind).context("Invalid GGUF metadata type")?;
                self.skip(size)
            }
        }
    }
    fn integer(&mut self, kind: u32) -> Result<Option<u64>> {
        let value = match kind {
            0 => Some(u8::from_le_bytes(self.bytes()?) as u64),
            1 => u64::try_from(i8::from_le_bytes(self.bytes()?)).ok(),
            2 => Some(u16::from_le_bytes(self.bytes()?) as u64),
            3 => u64::try_from(i16::from_le_bytes(self.bytes()?)).ok(),
            4 => Some(self.u32()? as u64),
            5 => u64::try_from(i32::from_le_bytes(self.bytes()?)).ok(),
            10 => Some(self.u64()?),
            11 => u64::try_from(i64::from_le_bytes(self.bytes()?)).ok(),
            8 => self.string()?.trim().parse::<u64>().ok(),
            _ => {
                self.skip_value(kind)?;
                None
            }
        };
        Ok(value.filter(|value| *value > 0))
    }
}

fn primitive_size(kind: u32) -> Option<u64> {
    match kind {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

fn read_gguf_metadata(path: &Path) -> Result<GgufMetadata> {
    let file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut reader = GgufReader {
        reader: BufReader::new(file),
        remaining: length,
    };
    ensure!(&reader.bytes::<4>()? == b"GGUF", "Invalid GGUF magic");
    ensure!(matches!(reader.u32()?, 2 | 3), "Unsupported GGUF version");
    reader.u64()?;
    let count = reader.u64()?;
    ensure!(
        count <= reader.remaining / 12,
        "Invalid GGUF metadata count"
    );
    let mut metadata = GgufMetadata::default();
    for _ in 0..count {
        let key = reader.string()?;
        let kind = reader.u32()?;
        if key.ends_with(".rope.dimension_sections") {
            metadata.uses_mrope = true;
        }
        if [
            "context_length",
            "context.window",
            "context_window",
            "max_context_length",
            "max_position_embeddings",
        ]
        .contains(&key.as_str())
            || [
                ".context_length",
                ".context_window",
                ".max_context_length",
                ".max_position_embeddings",
            ]
            .iter()
            .any(|suffix| key.ends_with(suffix))
        {
            if let Some(value) = reader.integer(kind)? {
                metadata.context_length = Some(value);
            }
        } else {
            reader.skip_value(kind)?;
        }
    }
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shards_only_list_first_file() {
        assert_eq!(shard_name("Qwen-Q8-00001-of-00003"), ("Qwen-Q8", true));
        assert_eq!(shard_name("Qwen-Q8-00003-of-00003"), ("Qwen-Q8", false));
        assert_eq!(shard_name("model-20260"), ("model-20260", true));
    }

    #[test]
    fn scanner_groups_all_shards_and_ignores_incomplete_models() {
        let directory = tempfile::tempdir().unwrap();
        for shard in [
            "model-00001-of-00003.gguf",
            "model-00002-of-00003.gguf",
            "model-00003-of-00003.gguf",
            "incomplete-00002-of-00002.gguf",
        ] {
            fs::write(directory.path().join(shard), b"invalid").unwrap();
        }
        let models = scan_models(directory.path(), 4096).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "model");
        assert_eq!(models[0].files.len(), 3);
        assert!(models[0].path.ends_with("model-00001-of-00003.gguf"));
    }

    #[test]
    fn malformed_gguf_lengths_fail_without_large_allocations() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bad.gguf");
        let mut bytes = b"GGUF".to_vec();
        bytes.extend(3u32.to_le_bytes());
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(1u64.to_le_bytes());
        bytes.extend(u64::MAX.to_le_bytes());
        bytes.extend([0; 4]);
        fs::write(&path, bytes).unwrap();
        assert!(read_gguf_metadata(&path).is_err());
    }

    #[test]
    fn lmstudio_native_metadata_matches_loaded_alias_and_actual_context() {
        let models = json!({"models":[{"key":"publisher/model","display_name":"Model",
            "max_context_length":131072,"loaded_instances":[
                {"id":"short-context","config":{"context_length":4096}},
                {"id":"long-context","config":{"context_length":8192}}]}]});
        let model = native_model(&models, "long-context").unwrap();
        assert_eq!(effective_context_length(model, "long-context"), Some(8192));
        let model = native_model(&models, "publisher/model").unwrap();
        assert_eq!(
            effective_context_length(model, "publisher/model"),
            Some(4096)
        );
        assert!(native_model(&models, "missing").is_none());
    }

    #[test]
    fn lmstudio_v0_metadata_preserves_model_context() {
        let models = json!({"data":[{"id":"model","max_context_length":32768}]});
        assert_eq!(
            effective_context_length(native_model(&models, "model").unwrap(), "model"),
            Some(32768)
        );
    }
}
