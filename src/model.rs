use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::trace::Trace;

mod transport;
use transport::StreamMapper;

const MAX_EVENT_BYTES: usize = 512 * 1024;
const MAX_TOOL_CALLS: usize = 16;
const MAX_PROVIDER_STATE_BYTES: usize = 4 * 1024 * 1024;
const MAX_MODEL_LIST_BYTES: usize = 256 * 1024;
const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_DISCOVERED_MODELS: usize = 4096;
const MAX_ADVERTISED_EFFORTS: usize = 32;
const MAX_CATALOG_IDENTIFIER_BYTES: usize = 256;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
/// Provider wire format used for model requests and streaming responses.
pub enum Protocol {
    #[default]
    #[value(name = "chat-completions")]
    ChatCompletions,
    #[value(name = "openai-responses")]
    OpenAiResponses,
    #[value(name = "anthropic-messages")]
    AnthropicMessages,
}

impl Protocol {
    fn route(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat/completions",
            Self::OpenAiResponses => "responses",
            Self::AnthropicMessages => "messages",
        }
    }

    fn state_key(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
        }
    }
}

/// Metrics for one provider response/turn. `context_tokens` is the provider's
/// input plus output token count for this response only, never an attempt total.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct TurnMetrics {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub context_tokens: Option<u64>,
    pub generation_tokens_per_second: Option<f64>,
    pub generation_duration_ms: Option<u64>,
    pub generation_speed_source: Option<GenerationSpeedSource>,
    pub generation_speed_approximate: bool,
}

impl TurnMetrics {
    /// Build token counts from one normalized provider usage object.
    pub(crate) fn from_usage(usage: &Value, protocol: Protocol) -> Self {
        let output_tokens = usage["completion_tokens"].as_u64();
        let reported_input = usage["prompt_tokens"].as_u64();
        let input_tokens = if protocol == Protocol::AnthropicMessages {
            reported_input.map(|input| {
                input
                    .saturating_add(
                        usage["prompt_tokens_details"]["cached_tokens"]
                            .as_u64()
                            .unwrap_or_default(),
                    )
                    .saturating_add(
                        usage["prompt_tokens_details"]["cache_creation_tokens"]
                            .as_u64()
                            .unwrap_or_default(),
                    )
            })
        } else {
            reported_input
        };
        let context_tokens = if protocol == Protocol::AnthropicMessages {
            input_tokens
                .zip(output_tokens)
                .map(|(input, output)| input.saturating_add(output))
        } else {
            usage["total_tokens"].as_u64().or_else(|| {
                input_tokens
                    .zip(output_tokens)
                    .map(|(input, output)| input.saturating_add(output))
            })
        };
        Self {
            input_tokens,
            output_tokens,
            context_tokens,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationSpeedSource {
    ProviderNative,
    ProviderEvalTiming,
    StreamEstimate,
}

#[derive(Debug)]
/// A sanitized provider HTTP failure with a parsed retry hint when supplied.
pub struct HttpError {
    pub status: StatusCode,
    pub retry_after: Option<Duration>,
}

impl fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "model endpoint returned HTTP {}", self.status)
    }
}

impl std::error::Error for HttpError {}

fn checked_response(response: Response) -> Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let retry_after = transport::retry_after(response.headers().get(reqwest::header::RETRY_AFTER));
    Err(HttpError {
        status,
        retry_after,
    }
    .into())
}

fn check_model_list_length(length: Option<u64>) -> Result<()> {
    ensure!(
        length.is_none_or(|length| length <= MAX_MODEL_LIST_BYTES as u64),
        "provider model list exceeds the size limit"
    );
    Ok(())
}

fn append_model_list_chunk(body: &mut Vec<u8>, chunk: &[u8]) -> Result<()> {
    ensure!(
        body.len().saturating_add(chunk.len()) <= MAX_MODEL_LIST_BYTES,
        "provider model list exceeds the size limit"
    );
    body.extend_from_slice(chunk);
    Ok(())
}

async fn read_model_list_body(response: Response) -> Result<Vec<u8>> {
    check_model_list_length(response.content_length())?;
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        append_model_list_chunk(&mut body, &chunk.context("read provider model list")?)?;
    }
    Ok(body)
}

#[derive(Default, Serialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    pub function: Function,
}

#[derive(Default, Serialize)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}

#[derive(Default)]
pub struct Turn {
    pub text: String,
    reasoning: String,
    pub usage: Value,
    pub metrics: TurnMetrics,
    provider_timing: ProviderTiming,
    model: Option<String>,
    finish: Option<String>,
    pub calls: BTreeMap<usize, ToolCall>,
    provider_state: Option<Value>,
}

#[derive(Default)]
struct ProviderTiming {
    native_tokens_per_second: Option<f64>,
    eval_tokens: Option<u64>,
    eval_duration_ms: Option<f64>,
}

impl Turn {
    pub fn assistant(&self) -> Value {
        let mut message = json!({
            "role":"assistant",
            "content": if self.text.is_empty() { Value::Null } else { json!(self.text) },
        });
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = json!(self.reasoning);
        }
        if !self.calls.is_empty() {
            message["tool_calls"] = json!(self.calls.values().collect::<Vec<_>>());
        }
        if let Some(provider_state) = &self.provider_state {
            message["_provider_state"] = provider_state.clone();
        }
        message
    }

    fn accept(&mut self, event: Value) -> Result<bool> {
        if event.get("error").is_some() {
            bail!("provider reported a streaming error");
        }
        if let Some(rate) = positive_number(&event["provider_metrics"]["tokens_per_second"]) {
            self.provider_timing.native_tokens_per_second = Some(rate);
        }
        if let Some(tokens) = event["provider_metrics"]["eval_tokens"]
            .as_u64()
            .filter(|tokens| *tokens > 0)
        {
            self.provider_timing.eval_tokens = Some(tokens);
        }
        if let Some(milliseconds) = positive_number(&event["provider_metrics"]["eval_duration_ms"])
        {
            self.provider_timing.eval_duration_ms = Some(milliseconds);
        }
        if let Some(model) = event["model"].as_str() {
            self.model = Some(model.to_owned());
        }
        if let Some(usage) = event["usage"].as_object() {
            let merged = self.usage.as_object_mut();
            if let Some(merged) = merged {
                for (key, value) in usage {
                    if let Some(incoming) = value.as_object()
                        && let Some(existing) = merged.get_mut(key).and_then(Value::as_object_mut)
                    {
                        for (nested_key, nested_value) in incoming {
                            existing.insert(nested_key.clone(), nested_value.clone());
                        }
                        continue;
                    }
                    merged.insert(key.clone(), value.clone());
                }
            } else {
                self.usage = Value::Object(usage.clone());
            }
            if let (Some(prompt), Some(completion)) = (
                self.usage["prompt_tokens"].as_u64(),
                self.usage["completion_tokens"].as_u64(),
            ) {
                self.usage["total_tokens"] = json!(prompt.saturating_add(completion));
            }
        }
        let Some(choice) = event["choices"].get(0) else {
            return Ok(false);
        };
        if let Some(finish) = choice["finish_reason"].as_str() {
            self.finish = Some(finish.to_owned());
        }
        let delta = &choice["delta"];
        let content = delta["content"].as_str().unwrap_or("");
        let reasoning = delta["reasoning_content"]
            .as_str()
            .or_else(|| delta["reasoning"].as_str())
            .unwrap_or("");
        self.text.push_str(content);
        self.reasoning.push_str(reasoning);
        let Some(calls) = delta["tool_calls"].as_array() else {
            return Ok(!content.is_empty() || !reasoning.is_empty());
        };
        for chunk in calls {
            let index = chunk["index"]
                .as_u64()
                .filter(|index| *index < MAX_TOOL_CALLS as u64)
                .context("missing or invalid streamed tool-call index")?;
            let call = self
                .calls
                .entry(index as usize)
                .or_insert_with(|| ToolCall {
                    kind: "function",
                    ..ToolCall::default()
                });
            if let Some(id) = chunk["id"].as_str() {
                ensure!(call.id.is_empty() || call.id == id, "tool call ID changed");
                call.id = id.to_owned();
            }
            for (field, output) in [
                ("name", &mut call.function.name),
                ("arguments", &mut call.function.arguments),
            ] {
                output.push_str(chunk["function"][field].as_str().unwrap_or(""));
            }
            ensure!(
                call.function.arguments.len() <= MAX_EVENT_BYTES,
                "tool arguments too large"
            );
        }
        Ok(!content.is_empty() || !reasoning.is_empty() || !calls.is_empty())
    }

    fn finalize_metrics(
        &mut self,
        protocol: Protocol,
        stream_duration: Option<Duration>,
        stream_samples: usize,
    ) {
        self.metrics = TurnMetrics::from_usage(&self.usage, protocol);
        let output_tokens = self.metrics.output_tokens;

        let eval_duration_ms = self
            .provider_timing
            .eval_duration_ms
            .filter(|milliseconds| milliseconds.is_finite() && *milliseconds > 0.0);
        if let Some(rate) = self
            .provider_timing
            .native_tokens_per_second
            .filter(|rate| rate.is_finite() && *rate > 0.0)
        {
            self.metrics.generation_tokens_per_second = Some(rate);
            self.metrics.generation_speed_source = Some(GenerationSpeedSource::ProviderNative);
            self.metrics.generation_duration_ms = eval_duration_ms.and_then(duration_ms_value);
            return;
        }
        if let (Some(tokens), Some(milliseconds)) =
            (self.provider_timing.eval_tokens, eval_duration_ms)
        {
            let rate = tokens as f64 * 1_000.0 / milliseconds;
            if rate.is_finite() && rate > 0.0 {
                self.metrics.generation_tokens_per_second = Some(rate);
                self.metrics.generation_duration_ms = duration_ms_value(milliseconds);
                self.metrics.generation_speed_source =
                    Some(GenerationSpeedSource::ProviderEvalTiming);
                return;
            }
        }
        let (Some(tokens), Some(duration)) =
            (output_tokens.filter(|tokens| *tokens > 0), stream_duration)
        else {
            return;
        };
        if stream_samples < 2 || duration < Duration::from_millis(10) {
            return;
        }
        let seconds = duration.as_secs_f64();
        let rate = tokens as f64 / seconds;
        if rate.is_finite() && rate > 0.0 {
            self.metrics.generation_tokens_per_second = Some(rate);
            self.metrics.generation_duration_ms =
                Some(duration.as_millis().min(u64::MAX as u128) as u64);
            self.metrics.generation_speed_source = Some(GenerationSpeedSource::StreamEstimate);
            self.metrics.generation_speed_approximate = true;
        }
    }

    fn validate(&self, done: bool) -> Result<()> {
        ensure!(done, "model stream ended without a terminal event");
        let finish = self.finish.as_deref().unwrap_or("");
        if self.calls.is_empty() {
            ensure!(finish == "stop", "model turn ended with {finish:?}");
        } else {
            ensure!(finish == "tool_calls", "incomplete tool turn ({finish:?})");
            let mut ids = HashSet::new();
            for call in self.calls.values() {
                ensure!(
                    !call.id.is_empty() && !call.function.name.is_empty() && ids.insert(&call.id),
                    "invalid or duplicate tool call identity"
                );
                let arguments: Value = serde_json::from_str(&call.function.arguments)
                    .context("incomplete tool arguments")?;
                ensure!(arguments.is_object(), "expected a tool arguments object");
            }
        }
        Ok(())
    }
}

fn positive_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|number| number.is_finite() && *number > 0.0)
}

fn duration_ms_value(milliseconds: f64) -> Option<u64> {
    if !milliseconds.is_finite() || milliseconds <= 0.0 || milliseconds > u64::MAX as f64 {
        return None;
    }
    let duration = milliseconds.round() as u64;
    (duration > 0).then_some(duration)
}

#[derive(Default)]
struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
}

impl Sse {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut events = Vec::new();
        for segment in chunk.split_inclusive(|byte| *byte == b'\n') {
            ensure!(
                self.line.len() + segment.len() <= MAX_EVENT_BYTES,
                "SSE line too large"
            );
            self.line.extend_from_slice(segment);
            if !self.line.ends_with(b"\n") {
                continue;
            }
            let line = self.line.strip_suffix(b"\n").unwrap();
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                if !self.data.is_empty() {
                    self.data.pop();
                    events.push(std::mem::take(&mut self.data));
                }
            } else if let Some(data) = line.strip_prefix(b"data:") {
                let data = data.strip_prefix(b" ").unwrap_or(data);
                ensure!(
                    self.data.len() + data.len() < MAX_EVENT_BYTES,
                    "SSE event too large"
                );
                self.data.extend_from_slice(data);
                self.data.push(b'\n');
            }
            self.line.clear();
        }
        Ok(events)
    }
}

pub struct Model {
    client: Client,
    pub endpoint: Url,
    pub name: String,
    pub effort: String,
    pub protocol: Protocol,
    key: Option<String>,
}

/// A provider-advertised model and its optional selection metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredModel {
    pub id: String,
    pub effort_levels: Option<Vec<String>>,
    pub context_tokens: Option<u64>,
}

impl Model {
    pub fn with_protocol(
        base: &str,
        name: String,
        effort: String,
        key: Option<String>,
        protocol: Protocol,
    ) -> Result<Self> {
        Self::with_protocol_and_read_timeout(
            base,
            name,
            effort,
            key,
            protocol,
            Duration::from_secs(60),
        )
    }

    pub fn with_protocol_and_read_timeout(
        base: &str,
        name: String,
        effort: String,
        key: Option<String>,
        protocol: Protocol,
        idle: Duration,
    ) -> Result<Self> {
        let mut endpoint = Url::parse(base).context("parse model endpoint")?;
        ensure!(
            endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none(),
            "model endpoint must not contain credentials, a query, or a fragment"
        );
        let loopback = matches!(
            endpoint.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]")
        );
        ensure!(
            endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback),
            "use HTTPS or a loopback HTTP endpoint"
        );
        endpoint.set_path(&format!(
            "{}/{}",
            endpoint.path().trim_end_matches('/'),
            protocol.route()
        ));
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(idle)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            endpoint,
            name,
            effort,
            protocol,
            key,
        })
    }

    pub async fn available(&self) -> Result<Vec<String>> {
        Ok(self
            .discover_models()
            .await?
            .into_iter()
            .map(|model| model.id)
            .collect())
    }

    /// Discover models and optional provider metadata through this model's exact route.
    pub(crate) async fn discover_models(&self) -> Result<Vec<DiscoveredModel>> {
        let request = self.auth(
            self.client
                .get(self.models_url()?)
                .timeout(MODEL_DISCOVERY_TIMEOUT),
        );
        let response = checked_response(request.send().await.context("request model list")?)?;
        let body = read_model_list_body(response).await?;
        parse_discovered_models(&body)
    }

    fn models_url(&self) -> Result<Url> {
        let mut url = self.endpoint.clone();
        let suffix = format!("/{}", self.protocol.route());
        let path = url
            .path()
            .strip_suffix(&suffix)
            .context("invalid model path")?
            .to_owned();
        url.set_path(&format!("{path}/models"));
        Ok(url)
    }

    pub async fn complete(
        &self,
        messages: &[Value],
        tools: &[Value],
        max_tokens: u32,
        turn_id: usize,
        trace: &mut Trace,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<Turn> {
        let payload = transport::request_payload(
            self.protocol,
            self.endpoint.as_str(),
            &self.name,
            &self.effort,
            messages,
            tools,
            max_tokens,
        )?;
        let request = self.auth(self.client.post(self.endpoint.clone()).json(&payload));
        trace.record(
            "request_start",
            json!({"turn":turn_id,"messages":messages.len()}),
        )?;
        let response = checked_response(request.send().await.context("send model request")?)?;
        let mut incoming = response.bytes_stream();
        let mut sse = Sse::default();
        let mut mapper = StreamMapper::new(self.protocol);
        let mut turn = Turn::default();
        let mut first = true;
        let mut generation_started = None;
        let mut generation_delta_count = 0;
        let mut done = false;
        'stream: while let Some(chunk) = incoming.next().await {
            for event in sse.push(&chunk.context("read model stream")?)? {
                if event == b"[DONE]" {
                    done = self.protocol == Protocol::ChatCompletions;
                    break 'stream;
                }
                let provider_event: Value =
                    serde_json::from_slice(&event).context("decode SSE event")?;
                let mapped = mapper.map(provider_event)?;
                let generation_delta = mapped.generation_delta;
                for chunk in mapped.chunks {
                    if let Some(text) = chunk["choices"][0]["delta"]["content"].as_str() {
                        on_text(text);
                    }
                    let activity = turn.accept(chunk)?;
                    if generation_delta && activity {
                        generation_delta_count += 1;
                        if generation_started.is_none() {
                            generation_started = Some(Instant::now());
                        }
                    }
                    if first && activity {
                        trace.record("first_delta", json!({"turn":turn_id}))?;
                        first = false;
                    }
                }
                if mapped.terminal {
                    done = true;
                    break 'stream;
                }
            }
        }
        trace.record(
            "request_end",
            json!({
                "turn":turn_id, "returned_model":turn.model, "usage":turn.usage,
                "finish":turn.finish, "terminal_event":done,
            }),
        )?;
        turn.validate(done)?;
        if self.protocol == Protocol::ChatCompletions
            && let Some(returned) = &turn.model
        {
            ensure!(
                returned == &self.name,
                "model endpoint returned an unexpected model"
            );
        }
        turn.finalize_metrics(
            self.protocol,
            generation_started.map(|started: Instant| started.elapsed()),
            generation_delta_count,
        );
        let mut metrics = serde_json::to_value(&turn.metrics)?;
        metrics["turn"] = json!(turn_id);
        trace.record("turn_metrics", metrics)?;
        if let Some(items) = mapper.provider_items()? {
            ensure!(
                serde_json::to_vec(&items)?.len() <= MAX_PROVIDER_STATE_BYTES,
                "provider continuation state exceeds the size limit"
            );
            turn.provider_state = Some(json!({
                "protocol": self.protocol.state_key(),
                "endpoint": self.endpoint.as_str(),
                "model": self.name,
                "items": items,
            }));
        }
        Ok(turn)
    }

    fn auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match (self.protocol, self.key.as_deref()) {
            (Protocol::AnthropicMessages, Some(key)) => request
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01"),
            (Protocol::AnthropicMessages, None) => {
                request.header("anthropic-version", "2023-06-01")
            }
            (_, Some(key)) => request.bearer_auth(key),
            (_, None) => request,
        }
    }
}

#[cfg(test)]
fn parse_context_capacity(body: &[u8], model: &str) -> Option<u64> {
    let body: Value = serde_json::from_slice(body).ok()?;
    model_list_entries(&body)?
        .iter()
        .find(|entry| model_identifier(entry) == Some(model))
        .and_then(context_capacity_from_entry)
}

fn parse_discovered_models(body: &[u8]) -> Result<Vec<DiscoveredModel>> {
    let body: Value = serde_json::from_slice(body).context("decode provider model list")?;
    let entries = model_list_entries(&body).context("response has no model list")?;
    ensure!(
        entries.len() <= MAX_DISCOVERED_MODELS,
        "provider model list has too many entries"
    );

    let mut models = Vec::<DiscoveredModel>::new();
    let mut indexes = BTreeMap::<String, usize>::new();
    for entry in entries {
        let Some(id) = model_identifier(entry).filter(|id| is_safe_model_identifier(id)) else {
            continue;
        };
        let effort_levels = advertised_effort_levels(entry);
        let context_tokens = context_capacity_from_entry(entry);
        if let Some(index) = indexes.get(id).copied() {
            let existing = &mut models[index];
            if existing.context_tokens.is_none() {
                existing.context_tokens = context_tokens;
            }
            if let Some(efforts) = effort_levels {
                let merged = existing.effort_levels.get_or_insert_with(Vec::new);
                for effort in efforts {
                    if merged.len() < MAX_ADVERTISED_EFFORTS && !merged.contains(&effort) {
                        merged.push(effort);
                    }
                }
            }
            continue;
        }
        let id = id.to_owned();
        indexes.insert(id.clone(), models.len());
        models.push(DiscoveredModel {
            id,
            effort_levels,
            context_tokens,
        });
    }
    Ok(models)
}

fn model_list_entries(body: &Value) -> Option<&[Value]> {
    body.as_array()
        .or_else(|| body["data"].as_array())
        .or_else(|| body["models"].as_array())
        .map(Vec::as_slice)
}

fn model_identifier(entry: &Value) -> Option<&str> {
    entry
        .as_str()
        .or_else(|| entry["id"].as_str().or_else(|| entry["name"].as_str()))
}

fn is_safe_model_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CATALOG_IDENTIFIER_BYTES
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/' | b'+')
        })
}

fn advertised_effort_levels(entry: &Value) -> Option<Vec<String>> {
    let levels = entry["supported_reasoning_efforts"]
        .as_array()
        .or_else(|| entry["reasoning_efforts"].as_array())
        .or_else(|| entry["effort_levels"].as_array())
        .or_else(|| entry["reasoning"]["effort_levels"].as_array())?;
    let mut parsed = Vec::new();
    for value in levels {
        let Some(effort) = value
            .as_str()
            .filter(|effort| is_safe_effort_identifier(effort))
        else {
            continue;
        };
        if parsed.len() >= MAX_ADVERTISED_EFFORTS {
            break;
        }
        if !parsed.iter().any(|candidate| candidate == effort) {
            parsed.push(effort.to_owned());
        }
    }
    (!parsed.is_empty()).then_some(parsed)
}

fn is_safe_effort_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn context_capacity_from_entry(entry: &Value) -> Option<u64> {
    ["max_model_len", "context_length", "context_window"]
        .iter()
        .find_map(|field| {
            entry
                .get(*field)
                .and_then(Value::as_u64)
                .filter(|capacity| *capacity > 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_list_body_limit_accepts_the_boundary_and_rejects_overflow() {
        assert!(check_model_list_length(None).is_ok());
        assert!(check_model_list_length(Some(MAX_MODEL_LIST_BYTES as u64)).is_ok());
        assert!(check_model_list_length(Some(MAX_MODEL_LIST_BYTES as u64 + 1)).is_err());

        let mut body = vec![0; MAX_MODEL_LIST_BYTES - 1];
        assert!(append_model_list_chunk(&mut body, &[0]).is_ok());
        assert_eq!(body.len(), MAX_MODEL_LIST_BYTES);
        assert!(append_model_list_chunk(&mut body, &[0]).is_err());
        assert_eq!(body.len(), MAX_MODEL_LIST_BYTES);
    }

    #[test]
    fn model_catalog_accepts_local_ids_and_sanitizes_optional_metadata() {
        let catalog = br#"{
            "data":[
                {
                    "id":"qwen3:8b",
                    "supported_reasoning_efforts":["low","medium","xhigh","bad effort","../unsafe",7],
                    "context_length":32768
                },
                {"id":"openai/gpt-4.1", "reasoning_efforts":["low","high"]},
                {"id":"bad model id", "context_window":999999},
                {"id":"qwen3:8b", "effort_levels":["max"], "max_model_len":65536}
            ]
        }"#;
        assert_eq!(
            parse_discovered_models(catalog).unwrap(),
            vec![
                DiscoveredModel {
                    id: "qwen3:8b".into(),
                    effort_levels: Some(vec![
                        "low".into(),
                        "medium".into(),
                        "xhigh".into(),
                        "max".into()
                    ]),
                    context_tokens: Some(32768),
                },
                DiscoveredModel {
                    id: "openai/gpt-4.1".into(),
                    effort_levels: Some(vec!["low".into(), "high".into()]),
                    context_tokens: None,
                },
            ]
        );
    }

    #[test]
    fn model_catalog_accepts_local_models_shape_and_string_ids() {
        assert_eq!(
            parse_discovered_models(
                br#"{"models":["llama3.1:8b",{"name":"mistral-small","context_window":8192}]}"#
            )
            .unwrap(),
            vec![
                DiscoveredModel {
                    id: "llama3.1:8b".into(),
                    effort_levels: None,
                    context_tokens: None,
                },
                DiscoveredModel {
                    id: "mistral-small".into(),
                    effort_levels: None,
                    context_tokens: Some(8192),
                },
            ]
        );
        assert!(parse_discovered_models(br#"{"data":{}}"#).is_err());
    }

    #[tokio::test]
    async fn model_discovery_uses_the_current_route_auth_and_models_endpoint() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 2048];
            loop {
                let size = stream.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..size]);
                if size == 0 || request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    break;
                }
            }
            let body =
                br#"{"data":[{"id":"local-model","supported_reasoning_efforts":["low","xhigh"]}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
            String::from_utf8(request).unwrap()
        });

        let model = Model::with_protocol(
            &format!("http://{address}/v1"),
            "local-model".into(),
            "low".into(),
            Some("test-provider-key".into()),
            Protocol::ChatCompletions,
        )
        .unwrap();
        let discovered = model.discover_models().await.unwrap();
        let request = server.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /v1/models http/1.1\r\n"));
        assert!(request.contains("authorization: bearer test-provider-key\r\n"));
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].id, "local-model");
        assert_eq!(
            discovered[0].effort_levels,
            Some(vec!["low".to_owned(), "xhigh".to_owned()])
        );
    }

    #[tokio::test]
    async fn model_discovery_does_not_follow_redirects() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_address = target.local_addr().unwrap();
        let source = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_address = source.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = source.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 2048];
            loop {
                let size = stream.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..size]);
                if size == 0 || request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: http://{target_address}/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let model = Model::with_protocol(
            &format!("http://{source_address}/v1"),
            "local-model".into(),
            "low".into(),
            None,
            Protocol::ChatCompletions,
        )
        .unwrap();
        let error = model.discover_models().await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<HttpError>().map(|error| error.status),
            Some(StatusCode::FOUND)
        );
        server.join().unwrap();
        let mut accepted = match target.accept() {
            Ok((stream, _)) => Some(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(error) => panic!("redirect target accept failed: {error}"),
        };
        if let Some(stream) = accepted.as_mut() {
            let mut request = String::new();
            let _ = stream.read_to_string(&mut request);
            assert!(request.is_empty(), "unexpected redirected request");
        }
        assert!(accepted.is_none(), "model discovery followed a redirect");
        drop(TcpStream::connect(target_address).ok());
    }

    fn usage_turn(input: Option<u64>, output: Option<u64>) -> Turn {
        let mut turn = Turn::default();
        let mut usage = json!({});
        if let Some(input) = input {
            usage["prompt_tokens"] = json!(input);
        }
        if let Some(output) = output {
            usage["completion_tokens"] = json!(output);
        }
        turn.accept(json!({"usage":usage,"choices":[]})).unwrap();
        turn
    }

    #[test]
    fn turn_metrics_use_only_current_provider_usage_and_native_rate() {
        let mut turn = usage_turn(Some(12), Some(7));
        turn.accept(json!({
            "provider_metrics":{
                "tokens_per_second":35.0,
                "eval_tokens":7,
                "eval_duration_ms":200.0
            },
            "choices":[]
        }))
        .unwrap();

        turn.finalize_metrics(Protocol::ChatCompletions, Some(Duration::from_secs(3)), 1);

        assert_eq!(turn.metrics.input_tokens, Some(12));
        assert_eq!(turn.metrics.output_tokens, Some(7));
        assert_eq!(turn.metrics.context_tokens, Some(19));
        assert_eq!(turn.metrics.generation_tokens_per_second, Some(35.0));
        assert_eq!(turn.metrics.generation_duration_ms, Some(200));
        assert_eq!(
            turn.metrics.generation_speed_source,
            Some(GenerationSpeedSource::ProviderNative)
        );
        assert!(!turn.metrics.generation_speed_approximate);

        let mut next = usage_turn(Some(2), Some(3));
        next.finalize_metrics(Protocol::ChatCompletions, None, 0);
        assert_eq!(next.metrics.context_tokens, Some(5));
    }

    #[test]
    fn context_usage_adds_anthropic_cache_once_without_changing_openai_semantics() {
        let usage = json!({
            "prompt_tokens":10,
            "completion_tokens":4,
            "total_tokens":14,
            "prompt_tokens_details":{"cached_tokens":7,"cache_creation_tokens":3}
        });
        let anthropic = TurnMetrics::from_usage(&usage, Protocol::AnthropicMessages);
        assert_eq!(anthropic.input_tokens, Some(20));
        assert_eq!(anthropic.context_tokens, Some(24));

        let openai = TurnMetrics::from_usage(&usage, Protocol::OpenAiResponses);
        assert_eq!(openai.input_tokens, Some(10));
        assert_eq!(openai.context_tokens, Some(14));
    }

    #[test]
    fn turn_metrics_fall_back_to_eval_timing_then_stream_estimate() {
        let mut eval = usage_turn(Some(10), Some(8));
        eval.accept(json!({
            "provider_metrics":{"eval_tokens":8,"eval_duration_ms":400.0},
            "choices":[]
        }))
        .unwrap();
        eval.finalize_metrics(
            Protocol::ChatCompletions,
            Some(Duration::from_millis(50)),
            1,
        );
        assert_eq!(eval.metrics.generation_tokens_per_second, Some(20.0));
        assert_eq!(eval.metrics.generation_duration_ms, Some(400));
        assert_eq!(
            eval.metrics.generation_speed_source,
            Some(GenerationSpeedSource::ProviderEvalTiming)
        );
        assert!(!eval.metrics.generation_speed_approximate);

        let mut estimate = usage_turn(Some(10), Some(10));
        estimate.finalize_metrics(Protocol::ChatCompletions, Some(Duration::from_secs(2)), 2);
        assert_eq!(estimate.metrics.generation_tokens_per_second, Some(5.0));
        assert_eq!(estimate.metrics.generation_duration_ms, Some(2_000));
        assert_eq!(
            estimate.metrics.generation_speed_source,
            Some(GenerationSpeedSource::StreamEstimate)
        );
        assert!(estimate.metrics.generation_speed_approximate);

        let mut one_delta = usage_turn(Some(10), Some(10));
        one_delta.finalize_metrics(Protocol::ChatCompletions, Some(Duration::from_secs(2)), 1);
        assert_eq!(one_delta.metrics.generation_tokens_per_second, None);
        assert_eq!(one_delta.metrics.generation_speed_source, None);
    }

    #[test]
    fn missing_zero_and_unmeasurable_rates_remain_unavailable() {
        let mut zero_native = usage_turn(Some(4), Some(2));
        zero_native
            .accept(json!({
                "provider_metrics":{"tokens_per_second":0.0,"eval_tokens":0,"eval_duration_ms":0.0},
                "choices":[]
            }))
            .unwrap();
        zero_native.finalize_metrics(Protocol::ChatCompletions, Some(Duration::from_millis(5)), 2);
        assert_eq!(zero_native.metrics.generation_tokens_per_second, None);
        assert_eq!(zero_native.metrics.generation_speed_source, None);
        assert!(!zero_native.metrics.generation_speed_approximate);

        let mut partial_usage = usage_turn(Some(4), None);
        partial_usage.finalize_metrics(Protocol::ChatCompletions, Some(Duration::from_secs(1)), 2);
        assert_eq!(partial_usage.metrics.input_tokens, Some(4));
        assert_eq!(partial_usage.metrics.context_tokens, None);
        assert_eq!(partial_usage.metrics.generation_tokens_per_second, None);
    }

    #[test]
    fn turn_metrics_serde_defaults_legacy_fields_and_ignores_unknown_fields() {
        let empty: TurnMetrics = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty, TurnMetrics::default());
        let restored: TurnMetrics = serde_json::from_value(json!({
            "context_tokens":17,
            "future_metric":99
        }))
        .unwrap();
        assert_eq!(restored.context_tokens, Some(17));
    }

    #[test]
    fn tool_arguments_survive_split_sse_frames() {
        let mut sse = Sse::default();
        let mut turn = Turn::default();
        let data = [
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"source.rs\"}"}}]},"finish_reason":"tool_calls"}]}),
        ];
        let stream = data
            .iter()
            .map(|event| format!("data: {event}\r\n\r\n"))
            .collect::<String>();
        for chunk in stream.as_bytes().chunks(7) {
            for event in sse.push(chunk).unwrap() {
                turn.accept(serde_json::from_slice(&event).unwrap())
                    .unwrap();
            }
        }
        turn.validate(true).unwrap();
        assert_eq!(turn.calls[&0].function.arguments, r#"{"path":"source.rs"}"#);
        assert!(turn.validate(false).is_err());
    }

    #[test]
    fn malformed_or_unfinished_tool_turn_cannot_dispatch() {
        let mut turn = Turn::default();
        turn.accept(json!({
            "choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"edit_file","arguments":"{"}}]},"finish_reason":"tool_calls"}]
        })).unwrap();
        assert!(turn.validate(true).is_err());
    }

    #[test]
    fn model_capacity_requires_an_exact_advertised_model_match() {
        let catalog = br#"{"data":[{"id":"qwen4-35b-a3b","max_model_len":409600},{"id":"qwen4-other","max_model_len":8192}]}"#;
        assert_eq!(
            parse_context_capacity(catalog, "qwen4-35b-a3b"),
            Some(409600)
        );
        assert_eq!(parse_context_capacity(catalog, "qwen4-35b"), None);
    }

    #[test]
    fn model_capacity_uses_explicit_context_fallbacks_only() {
        assert_eq!(
            parse_context_capacity(
                br#"{"data":[{"id":"model-a","max_output_tokens":16384,"context_length":8192}]}"#,
                "model-a"
            ),
            Some(8192)
        );
        assert_eq!(
            parse_context_capacity(
                br#"{"data":[{"id":"model-a","max_output_tokens":16384,"context_window":32768}]}"#,
                "model-a"
            ),
            Some(32768)
        );
        assert_eq!(
            parse_context_capacity(
                br#"{"data":[{"id":"model-a","max_output_tokens":8192}]}"#,
                "model-a"
            ),
            None
        );
        assert_eq!(
            parse_context_capacity(
                br#"{"data":[{"id":"other-model","context_window":32768}]}"#,
                "model-a"
            ),
            None
        );
        assert_eq!(
            parse_context_capacity(
                br#"{"data":[{"id":"model-a","max_model_len":0}]}"#,
                "model-a"
            ),
            None
        );
    }
}
