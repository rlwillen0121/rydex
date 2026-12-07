use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use serde::Serialize;
use serde_json::{Value, json};

use crate::trace::Trace;

const MAX_EVENT_BYTES: usize = 512 * 1024;
const MAX_TOOL_CALLS: usize = 16;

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
        message
    }

    fn accept(&mut self, event: Value) -> Result<bool> {
        if event.get("error").is_some() {
            bail!("provider reported a streaming error");
        }
        if let Some(model) = event["model"].as_str() {
            self.model = Some(model.to_owned());
        }
        if event["usage"].is_object() {
            self.usage = event["usage"].clone();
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
    key: Option<String>,
}

impl Model {
    pub fn new(base: &str, name: String, effort: String, key: Option<String>) -> Result<Self> {
        Self::with_read_timeout(base, name, effort, key, Duration::from_secs(60))
    }

    pub fn with_read_timeout(
        base: &str,
        name: String,
        effort: String,
        key: Option<String>,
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
            "{}/chat/completions",
            endpoint.path().trim_end_matches('/')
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
            key,
        })
    }

    pub async fn available(&self) -> Result<Vec<String>> {
        let mut url = self.endpoint.clone();
        let path = url
            .path()
            .strip_suffix("/chat/completions")
            .context("invalid model path")?;
        url.set_path(&format!("{path}/models"));
        let mut request = self.client.get(url).timeout(Duration::from_secs(8));
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.context("request model list")?;
        ensure!(
            response.status().is_success(),
            "model endpoint returned HTTP {}",
            response.status()
        );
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
        let mut payload = json!({
            "model": self.name, "reasoning_effort": self.effort,
            "messages": messages, "stream": true,
            "stream_options": {"include_usage":true},
            "temperature": 0, "max_tokens": max_tokens,
        });
        if !tools.is_empty() {
            payload["tools"] = json!(tools);
        }
        let mut request = self.client.post(self.endpoint.clone()).json(&payload);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        trace.record(
            "request_start",
            json!({"turn":turn_id,"messages":messages.len()}),
        )?;
        let response = request.send().await.context("send model request")?;
        ensure!(
            response.status().is_success(),
            "model endpoint returned HTTP {}",
            response.status()
        );
        let mut incoming = response.bytes_stream();
        let mut sse = Sse::default();
        let mut turn = Turn::default();
        let mut first = true;
        let mut done = false;
        'stream: while let Some(chunk) = incoming.next().await {
            for event in sse.push(&chunk.context("read model stream")?)? {
                if event == b"[DONE]" {
                    done = true;
                    break 'stream;
                }
                let chunk: Value = serde_json::from_slice(&event).context("decode SSE event")?;
                if let Some(text) = chunk["choices"][0]["delta"]["content"].as_str() {
                    on_text(text);
                }
                let activity = turn.accept(chunk)?;
                if first && activity {
                    trace.record("first_delta", json!({"turn":turn_id}))?;
                    first = false;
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
        if let Some(returned) = &turn.model {
            ensure!(
                returned == &self.name,
                "model endpoint returned an unexpected model"
            );
        }
        Ok(turn)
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
