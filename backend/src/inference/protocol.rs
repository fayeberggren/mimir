use super::{Endpoint, Inference};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::{Stream, StreamExt};
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use std::{pin::Pin, time::Duration};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const MAX_SSE_FRAME_BYTES: usize = 16 * 1024 * 1024;

impl Inference {
    pub(super) fn lmstudio_endpoint(&self) -> Result<Endpoint> {
        let url = self.config.get_string("lmStudioUrl");
        let url = if url.is_empty() {
            "http://localhost:1234"
        } else {
            url.as_str()
        };
        let parsed = reqwest::Url::parse(url).context("Invalid LM Studio URL")?;
        ensure!(
            matches!(parsed.scheme(), "http" | "https"),
            "LM Studio URL must use HTTP or HTTPS"
        );
        Ok(Endpoint {
            url: url.trim_end_matches('/').to_owned(),
            cancel: self.shutdown.child_token(),
        })
    }

    async fn endpoint(&self, model: &str) -> Result<Endpoint> {
        if model.starts_with("llamacpp::") {
            self.llama_endpoint().await
        } else {
            self.lmstudio_endpoint()
        }
    }

    pub(super) async fn request_json(
        &self,
        endpoint: &Endpoint,
        request: RequestBuilder,
    ) -> Result<Value> {
        tokio::select! { biased;
            _ = endpoint.cancel.cancelled() => bail!("Inference request cancelled"),
            result = async {
                let response = request.send().await?;
                let status = response.status();
                let text = response.text().await?;
                let body: Value = serde_json::from_str(&text).with_context(|| format!("Inference server returned invalid JSON (HTTP {status})"))?;
                if !status.is_success() || body.get("error").is_some() {
                    bail!("{}", upstream_error(&body, status.as_u16()));
                }
                Ok(body)
            } => result,
        }
    }

    fn prepare_request(&self, mut request: Value, stream: bool) -> Result<(String, Value)> {
        ensure!(request.is_object(), "Completion request must be an object");
        let model = request["model"]
            .as_str()
            .filter(|model| !model.is_empty())
            .context("Completion request requires a model")?
            .to_owned();
        ensure!(
            request["messages"].is_array(),
            "Completion request requires a messages array"
        );
        request["model"] = json!(raw_model_id(&model));
        request["stream"] = json!(stream);
        if model.starts_with("llamacpp::") {
            for (request_key, config_key) in [
                ("top_p", "llamacppTopP"),
                ("min_p", "llamacppMinP"),
                ("repeat_penalty", "llamacppRepeatPenalty"),
            ] {
                if request.get(request_key).is_none() {
                    request[request_key] = self.config.get(config_key);
                }
            }
        }
        Ok((model, request))
    }

    pub async fn completion(&self, request: Value) -> Result<Value> {
        let (model, request) = self.prepare_request(request, false)?;
        let endpoint = self.endpoint(&model).await?;
        self.request_json(
            &endpoint,
            self.client
                .post(format!("{}/v1/chat/completions", endpoint.url))
                .timeout(Duration::from_secs(120))
                .json(&request),
        )
        .await
    }

    pub async fn stream(
        &self,
        request: Value,
        cancel: CancellationToken,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<String>> + Send>>> {
        let (model, request) = self.prepare_request(request, true)?;
        let endpoint = self.endpoint(&model).await?;
        let response = tokio::select! { biased;
            _ = cancel.cancelled() => bail!("Generation cancelled"),
            _ = endpoint.cancel.cancelled() => bail!("Inference runtime stopped"),
            response = self.client.post(format!("{}/v1/chat/completions", endpoint.url))
                .header(reqwest::header::ACCEPT, "text/event-stream").json(&request).send() => response?,
        };
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let text = response.text().await?;
            bail!(
                "{}",
                upstream_error(
                    &serde_json::from_str(&text).unwrap_or(json!({"error":text})),
                    status
                )
            );
        }
        let stream = async_stream::try_stream! {
            let mut chunks = response.bytes_stream();
            let mut decoder = SseDecoder::default();
            let mut completion = SseCompletion::default();
            loop {
                let chunk = tokio::select! { biased;
                    _ = cancel.cancelled() => break,
                    _ = endpoint.cancel.cancelled() => Err(anyhow!("Inference runtime stopped")),
                    chunk = timeout(Duration::from_secs(180), chunks.next()) => chunk.context("Inference stream timed out"),
                };
                let Some(chunk) = chunk? else {break};
                for frame in decoder.push(&chunk?)? {
                    completion.observe(&frame);
                    yield frame;
                }
            }
            if !cancel.is_cancelled() {
                for frame in decoder.finish()? {
                    completion.observe(&frame);
                    yield frame;
                }
                completion.require_finished()?;
            }
        };
        Ok(Box::pin(stream))
    }

    pub async fn count_tokens(&self, model: &str, messages: Value) -> Result<Value> {
        ensure!(
            messages.is_array(),
            "Token counting requires a messages array"
        );
        let endpoint = self.endpoint(model).await?;
        if model.starts_with("llamacpp::") {
            let prepared = self
                .request_json(
                    &endpoint,
                    self.client
                        .post(format!("{}/apply-template", endpoint.url))
                        .timeout(Duration::from_secs(120))
                        .json(&json!({"model":raw_model_id(model),"messages":messages})),
                )
                .await?;
            let prompt = prepared["prompt"]
                .as_str()
                .context("llama.cpp did not return a formatted prompt")?;
            let tokens = self
                .request_json(
                    &endpoint,
                    self.client
                        .post(format!("{}/tokenize", endpoint.url))
                        .timeout(Duration::from_secs(120))
                        .json(&json!({"model":raw_model_id(model), "content":prompt,
                    "add_special":true,"parse_special":true})),
                )
                .await?;
            let tokens = tokens["tokens"]
                .as_array()
                .context("llama.cpp did not return token IDs")?;
            return Ok(json!({"prompt_tokens":tokens.len()}));
        }
        let mut last_error = anyhow!("LM Studio did not return prompt token usage");
        for path in ["/v1/chat/completions", "/api/v0/chat/completions"] {
            for max_tokens in [0, 1] {
                let request = json!({"model":raw_model_id(model), "messages":messages, "stream":false,
                    "max_tokens":max_tokens,"temperature":0,"reasoning_effort":"none","reasoning_tokens":0});
                match self
                    .request_json(
                        &endpoint,
                        self.client
                            .post(format!("{}{path}", endpoint.url))
                            .timeout(Duration::from_secs(120))
                            .json(&request),
                    )
                    .await
                {
                    Ok(result) => {
                        if let Some(count) = result
                            .pointer("/usage/prompt_tokens")
                            .or_else(|| result.pointer("/stats/prompt_tokens"))
                            .and_then(Value::as_u64)
                        {
                            return Ok(json!({"prompt_tokens":count}));
                        }
                    }
                    Err(error) => last_error = error,
                }
            }
        }
        Err(last_error)
    }
}

pub(super) fn raw_model_id(model: &str) -> &str {
    model
        .strip_prefix("llamacpp::")
        .or_else(|| model.strip_prefix("lmstudio::"))
        .unwrap_or(model)
}

fn upstream_error(body: &Value, status: u16) -> String {
    body.pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| body["error"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Inference server returned HTTP {status}"))
}

#[derive(Default)]
struct SseCompletion {
    finished: bool,
}

impl SseCompletion {
    fn observe(&mut self, frame: &str) {
        let payload = frame
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|data| data.strip_prefix(' ').unwrap_or(data))
            .collect::<Vec<_>>()
            .join("\n");
        if payload.trim() == "[DONE]" {
            self.finished = true;
        } else if let Ok(value) = serde_json::from_str::<Value>(&payload) {
            self.finished |= value["choices"].as_array().is_some_and(|choices| {
                choices.iter().any(|choice| {
                    choice["finish_reason"]
                        .as_str()
                        .is_some_and(|reason| !reason.is_empty())
                })
            });
        }
    }

    fn require_finished(&self) -> Result<()> {
        ensure!(self.finished, "Inference stream ended before completion");
        Ok(())
    }
}

#[derive(Default)]
struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();
        loop {
            let separator = self
                .buffer
                .windows(2)
                .position(|bytes| bytes == b"\n\n")
                .map(|position| (position, 2))
                .into_iter()
                .chain(
                    self.buffer
                        .windows(4)
                        .position(|bytes| bytes == b"\r\n\r\n")
                        .map(|position| (position, 4)),
                )
                .min_by_key(|(position, _)| *position);
            let Some((position, length)) = separator else {
                break;
            };
            ensure!(
                position <= MAX_SSE_FRAME_BYTES,
                "Inference SSE frame is too large"
            );
            let bytes: Vec<u8> = self.buffer.drain(..position + length).collect();
            frames.push(
                String::from_utf8(bytes).context("Inference stream contained invalid UTF-8")?,
            );
        }
        ensure!(
            self.buffer.len() <= MAX_SSE_FRAME_BYTES,
            "Inference SSE frame is too large"
        );
        Ok(frames)
    }
    fn finish(&mut self) -> Result<Vec<String>> {
        if self.buffer.iter().all(u8::is_ascii_whitespace) {
            self.buffer.clear();
            return Ok(Vec::new());
        }
        self.push(b"\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_decoder_preserves_unicode_and_mixed_delta_fields() {
        let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"æ\",\"reasoning_content\":\"thinking\",\"tool_calls\":[{\"index\":0}]},\"logprobs\":{\"content\":[]}}]}\r\n\r\n";
        let mut decoder = SseDecoder::default();
        let mut frames = Vec::new();
        for byte in frame.bytes() {
            frames.extend(decoder.push(&[byte]).unwrap());
        }
        assert_eq!(frames, vec![frame.to_owned()]);
        assert!(decoder.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_decoder_handles_multiple_and_final_frames() {
        let mut decoder = SseDecoder::default();
        assert_eq!(
            decoder
                .push(b"data: 1\n\ndata: 2\r\n\r\ndata: [DONE]")
                .unwrap(),
            vec!["data: 1\n\n", "data: 2\r\n\r\n"]
        );
        assert_eq!(decoder.finish().unwrap(), vec!["data: [DONE]\n\n"]);
    }

    #[test]
    fn unfinished_stream_is_rejected_instead_of_completing_partial_output() {
        let mut completion = SseCompletion::default();
        completion.observe("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n");
        assert!(completion.require_finished().is_err());
        completion.observe("data: [DONE]\r\n\r\n");
        assert!(completion.require_finished().is_ok());
    }

    #[test]
    fn upstream_finish_reason_completes_stream_without_done_marker() {
        let mut completion = SseCompletion::default();
        completion
            .observe("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
        completion.observe("data: {\"choices\":[],\"usage\":{\"completion_tokens\":3}}\n\n");
        assert!(completion.require_finished().is_ok());
    }
}
