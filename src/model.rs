use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::Duration;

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
    model: Option<String>,
    finish: Option<String>,
    pub calls: BTreeMap<usize, ToolCall>,
    provider_state: Option<Value>,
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
        let mut url = self.endpoint.clone();
        let suffix = format!("/{}", self.protocol.route());
        let path = url
            .path()
            .strip_suffix(&suffix)
            .context("invalid model path")?
            .to_owned();
        url.set_path(&format!("{path}/models"));
        let request = self.auth(self.client.get(url).timeout(Duration::from_secs(8)));
        let response = checked_response(request.send().await.context("request model list")?)?;
        let body: Value = response.json().await?;
        let models = body["data"]
            .as_array()
            .context("response has no model list")?;
        Ok(models
            .iter()
            .filter_map(|item| item["id"].as_str().map(str::to_owned))
            .collect())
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
                for chunk in mapped.chunks {
                    if let Some(text) = chunk["choices"][0]["delta"]["content"].as_str() {
                        on_text(text);
                    }
                    let activity = turn.accept(chunk)?;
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
mod tests {
    use super::*;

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
}
