use crate::{backend_builder::LLAMA_VERSION, storage::write_json};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{fs, path::PathBuf, sync::RwLock};

pub const DEFAULT_SYSTEM_PROMPT: &str = "You are an AI assistant with access to MCP tools.\n\n- Use the tools provided for this request when they help answer factual questions, perform calculations, or retrieve data.\n- Report tool errors and uncertainty honestly. Say \"I don't know\" when the evidence is insufficient.\n- Be direct and concise.\n- Use current standards and best practices for technical work.\n- Cite only sources retrieved in this session.";
const LEGACY_SYSTEM_PROMPT: &str = "You are in an advanced AI harness with access to a deferred internal tool system.\n\nCore principles:\n- Search the internal tool catalog before loading or calling specialist tools\n- Load only the tool definitions you actually need for the current task\n- Rely on tools for factual queries, calculations, and data retrieval - never guess or hallucinate\n- Say \"I don't know\" or be honest when uncertain or when tools don't provide a clear answer\n- Be direct and concise; prioritize information density over verbosity\n- Use latest standards and best practices for technical work\n- Only cite sources you actually retrieved via tools in this session";

pub struct Config {
    path: PathBuf,
    value: RwLock<Value>,
}

fn defaults() -> Value {
    json!({
        "host":"0.0.0.0", "port":8080, "defaultModel":"", "fallbackMaxOutputTokens":8192,
        "temperature":0.7,
        "systemPrompt":DEFAULT_SYSTEM_PROMPT,
        "lmStudioUrl":"http://localhost:1234", "llamacppFlashAttn":true, "llamacppKvCacheReuse":true,
        "llamacppEvalBatchSize":2048, "llamacppCtxSize":0, "llamacppGpuLayers":0,
        "llamacppThreads":0, "llamacppThreadsBatch":0, "llamacppTopP":0.9, "llamacppMinP":0.05,
        "llamacppRepeatPenalty":1.15, "llamacppModelKeepAlive":5,
        "llamacppMaxConcurrentInstances":4, "llamacppMaxLoadedModels":2, "llamacppIdleTimeoutSeconds":300,
        "llamacppKvCacheType":"f16", "llamacppBackend":"auto", "llamacppTag":LLAMA_VERSION,
        "llamacppConcurrentGeneration":true, "backendSuggestionDismissed":false,
        "panelLoginRateLimitPerMinute":5, "logprobHighlightHigh":false,
        "logprobHighlightMedium":false, "logprobHighlightLow":true, "chatResponseMode":"fast",
        "logprobHistoryHigh":false, "logprobHistoryMedium":false, "logprobHistoryLow":false,
        "messageTimestamps24Hour":true, "aiTitleEnabled":true, "aiTitleModel":"",
        "aiTitleSystemPrompt":"Describe the chat in 1-3 words. Output only the title text. No quotes. No explanation.",
        "aiResearchPlannerSystemPrompt":"You generate a compact research preview for a pending chat research task.\n\nReturn JSON only with this shape:\n{\"query\":\"research topic\",\"title\":\"short header\",\"tasks\":[{\"id\":\"scope\",\"label\":\"specific task\"}],\"sourceClasses\":[\"web\",\"academic\"],\"deliverables\":[\"final_answer\",\"inline_citations\",\"source_list\",\"caveats\"]}\n\nRules:\n- The title must be a short human-readable header, not the user's exact text.\n- Generate 3 to 6 concrete tasks tailored to the user's request.\n- If prior research context is provided, treat the latest user message as a possible suggestion, edit, aside, or addition to the existing plan instead of starting over.\n- Preserve the original research topic unless the latest user message clearly replaces it.\n- Use query for the research topic the final run should answer, not for minor edit instructions.\n- Tasks should describe the work the assistant should do before writing the final answer.\n- Prefer sourceClasses that match the request. Use web, academic, official, primary, regulator, standards, original_dataset, or peer_reviewed when relevant.\n- Output only valid JSON. No markdown, code fences, commentary, or extra keys.",
        "aiToolsDefaultWorkingDirectory":home_path(), "weatherLocation":"", "weatherMeasurementSystem":"metric",
        "weatherCustomUnits":{"temperature":"celsius", "windSpeed":"kmh", "precipitation":"mm"}
    })
}

fn home_path() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| {
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
}

fn normalize(mut value: Value, migrate: bool) -> Result<Value> {
    let mut base = defaults();
    let object = value
        .as_object_mut()
        .context("Settings must be a JSON object")?;
    if !object.contains_key("fallbackMaxOutputTokens")
        && let Some(tokens) = object.remove("maxTokens")
    {
        object.insert("fallbackMaxOutputTokens".into(), tokens);
    }
    if !object.contains_key("llamacppConcurrentGeneration")
        && let Some(concurrent) = object.remove("llamacppTitleModelConcurrent")
    {
        object.insert("llamacppConcurrentGeneration".into(), concurrent);
    }
    if migrate && object.get("systemPrompt").and_then(Value::as_str) == Some(LEGACY_SYSTEM_PROMPT) {
        object.insert("systemPrompt".into(), json!(DEFAULT_SYSTEM_PROMPT));
    }
    for (key, val) in object.iter() {
        let Some(default) = base.get(key) else {
            bail!("Unknown setting: {key}")
        };
        let valid = match default {
            Value::Bool(_) => val.is_boolean(),
            Value::Number(n) if n.is_i64() => val.as_i64().is_some(),
            Value::Number(_) => val.as_f64().is_some(),
            Value::String(_) => val.is_string(),
            Value::Object(_) => val.is_object(),
            _ => false,
        };
        if !valid {
            bail!("Invalid value type for setting {key}");
        }
        base[key] = val.clone();
    }
    for (key, min, max) in [
        ("port", 1, 65535),
        ("fallbackMaxOutputTokens", 1, 1_000_000),
        ("llamacppEvalBatchSize", 1, 1_000_000),
        ("llamacppCtxSize", 0, 10_000_000),
        ("llamacppGpuLayers", -1, 1_000_000),
        ("llamacppThreads", 0, 10000),
        ("llamacppThreadsBatch", 0, 10000),
        ("llamacppMaxConcurrentInstances", 1, 100),
        ("llamacppMaxLoadedModels", 0, 100),
        ("llamacppIdleTimeoutSeconds", 30, 86400),
        ("panelLoginRateLimitPerMinute", 1, 1000),
    ] {
        let number = base[key].as_i64().unwrap();
        if number < min || number > max {
            bail!("{key} must be between {min} and {max}");
        }
    }
    for (key, min, max) in [
        ("temperature", 0.0, 10.0),
        ("llamacppTopP", 0.0, 1.0),
        ("llamacppMinP", 0.0, 1.0),
        ("llamacppRepeatPenalty", 0.0, 10.0),
    ] {
        let number = base[key].as_f64().unwrap();
        if !number.is_finite() || number < min || number > max {
            bail!("{key} must be between {min} and {max}");
        }
    }
    for (key, allowed) in [
        (
            "llamacppBackend",
            &["auto", "cpu", "cuda", "rocm", "vulkan"][..],
        ),
        ("chatResponseMode", &["fast", "live"][..]),
        (
            "weatherMeasurementSystem",
            &["imperial", "metric", "mixed", "custom"][..],
        ),
        (
            "llamacppKvCacheType",
            &[
                "f32", "f16", "bf16", "q8_0", "q4_0", "q4_1", "q5_0", "q5_1", "iq4_nl",
            ][..],
        ),
    ] {
        if !allowed.contains(&base[key].as_str().unwrap()) {
            bail!("Unsupported {key}");
        }
    }
    let tag = base["llamacppTag"].as_str().unwrap();
    if migrate && !crate::backend_builder::is_official_version(tag) {
        base["llamacppTag"] = json!(LLAMA_VERSION);
    } else if !crate::backend_builder::is_official_version(tag) {
        bail!("llamacppTag must name an official version, such as {LLAMA_VERSION}");
    }
    let url = reqwest::Url::parse(base["lmStudioUrl"].as_str().unwrap())
        .context("Invalid LM Studio URL")?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        bail!("LM Studio URL must use HTTP or HTTPS");
    }
    let directory = base["aiToolsDefaultWorkingDirectory"]
        .as_str()
        .unwrap()
        .trim();
    let directory = if directory.is_empty() || directory == "~" {
        PathBuf::from(home_path())
    } else if let Some(rest) = directory.strip_prefix("~/") {
        PathBuf::from(home_path()).join(rest)
    } else {
        PathBuf::from(directory)
    };
    let directory = if directory.is_relative() {
        std::env::current_dir()?.join(directory)
    } else {
        directory
    };
    if object.contains_key("aiToolsDefaultWorkingDirectory") && !directory.is_dir() {
        bail!("Default AI working directory must exist and be a directory");
    }
    base["aiToolsDefaultWorkingDirectory"] = json!(directory.to_string_lossy());
    base["weatherLocation"] = json!(base["weatherLocation"].as_str().unwrap().trim());
    let mut units = defaults()["weatherCustomUnits"].clone();
    for (key, allowed) in [
        ("temperature", &["celsius", "fahrenheit"][..]),
        ("windSpeed", &["kmh", "ms", "mph", "kn"][..]),
        ("precipitation", &["mm", "inch"][..]),
    ] {
        if let Some(value) = base["weatherCustomUnits"].get(key) {
            if !value.as_str().is_some_and(|value| allowed.contains(&value)) {
                bail!("Unsupported weather unit {key}");
            }
            units[key] = value.clone();
        }
    }
    base["weatherCustomUnits"] = units;
    Ok(base)
}

impl Config {
    pub fn new(path: PathBuf) -> Result<Self> {
        let exists = path.exists();
        let input = if exists {
            serde_json::from_slice(&fs::read(&path)?)
                .context("Invalid settings file; the original was preserved")?
        } else {
            json!({})
        };
        let value = normalize(input.clone(), true)?;
        if !exists
            || input.get("llamacppTag") != value.get("llamacppTag")
            || input.get("systemPrompt") != value.get("systemPrompt")
        {
            write_json(&path, &value)?;
        }
        Ok(Self {
            path,
            value: RwLock::new(value),
        })
    }
    pub fn snapshot(&self) -> Value {
        self.value.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn get(&self, key: &str) -> Value {
        self.snapshot()[key].clone()
    }
    pub fn get_string(&self, key: &str) -> String {
        self.get(key).as_str().unwrap_or_default().into()
    }
    pub fn get_i64(&self, key: &str) -> i64 {
        self.get(key).as_i64().unwrap_or_default()
    }
    pub fn get_bool(&self, key: &str) -> bool {
        self.get(key).as_bool().unwrap_or_default()
    }
    pub fn update(&self, patch: Value) -> Result<Value> {
        let patch = patch
            .as_object()
            .context("Settings must be a JSON object")?;
        let mut locked = self.value.write().unwrap_or_else(|e| e.into_inner());
        let mut value = locked.clone();
        for (key, val) in patch {
            value[key] = val.clone();
        }
        let value = normalize(value, false)?;
        write_json(&self.path, &value)?;
        *locked = value.clone();
        Ok(value)
    }
    pub fn reload(&self) -> Result<bool> {
        let mut locked = self.value.write().unwrap_or_else(|e| e.into_inner());
        let value = normalize(serde_json::from_slice(&fs::read(&self.path)?)?, true)?;
        let changed = *locked != value;
        *locked = value;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_patch_preserves_previous_value_and_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let config = Config::new(path.clone()).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(config.update(json!({"port":-1})).is_err());
        assert_eq!(config.get_i64("port"), 8080);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    #[test]
    fn default_prompt_migrates_without_overwriting_custom_prompts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        write_json(&path, &json!({"systemPrompt":LEGACY_SYSTEM_PROMPT})).unwrap();
        let config = Config::new(path.clone()).unwrap();
        assert_eq!(config.get_string("systemPrompt"), DEFAULT_SYSTEM_PROMPT);
        let persisted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted["systemPrompt"], DEFAULT_SYSTEM_PROMPT);
        let custom = "My own prompt mentioning search_tool_catalog";
        write_json(&path, &json!({"systemPrompt":custom})).unwrap();
        assert_eq!(
            Config::new(path).unwrap().get_string("systemPrompt"),
            custom
        );
    }

    #[test]
    fn nightly_setting_migrates_to_official_release() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        write_json(&path, &json!({"llamacppTag":"b10330"})).unwrap();
        let config = Config::new(path).unwrap();
        assert_eq!(config.get_string("llamacppTag"), LLAMA_VERSION);
        assert!(config.update(json!({"llamacppTag":"master"})).is_err());
    }
}
