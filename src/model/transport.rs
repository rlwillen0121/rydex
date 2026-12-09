use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use serde_json::{Value, json};

use super::MAX_TOOL_CALLS;

pub(super) struct MappedEvent {
    pub chunks: Vec<Value>,
    pub terminal: bool,
    pub generation_delta: bool,
}

impl MappedEvent {
    fn ignore() -> Self {
        Self {
            chunks: Vec::new(),
            terminal: false,
            generation_delta: false,
        }
    }

    fn chunk(chunk: Value) -> Self {
        Self {
            chunks: vec![chunk],
            terminal: false,
            generation_delta: false,
        }
    }

    fn terminal(chunks: Vec<Value>) -> Self {
        Self {
            chunks,
            terminal: true,
            generation_delta: false,
        }
    }
}

#[derive(Default)]
pub(super) struct StreamMapper {
    protocol: super::Protocol,
    text_indexes: HashSet<(u64, u64)>,
    tool_indexes: HashMap<u64, usize>,
    tool_argument_deltas: HashSet<u64>,
    complete_tool_arguments: HashSet<u64>,
    next_tool_index: usize,
    anthropic_blocks: BTreeMap<u64, AnthropicBlock>,
    anthropic_state_bytes: usize,
    responses_output: Option<Value>,
}

#[derive(Default)]
struct AnthropicBlock {
    tool_index: Option<usize>,
    input: Option<Value>,
    argument_delta_seen: bool,
    argument_json: String,
    content: Option<Value>,
}

impl StreamMapper {
    pub fn new(protocol: super::Protocol) -> Self {
        Self {
            protocol,
            ..Self::default()
        }
    }

    pub fn map(&mut self, event: Value) -> Result<MappedEvent> {
        let generation_delta = has_generation_delta(self.protocol, &event);
        let metrics = if has_provider_metric_payload(&event) {
            normalize_provider_metrics(&event)
        } else {
            Value::Null
        };
        let mut mapped = match self.protocol {
            super::Protocol::ChatCompletions => Ok(MappedEvent::chunk(event)),
            super::Protocol::OpenAiResponses => self.map_responses(event),
            super::Protocol::AnthropicMessages => self.map_anthropic(event),
        }?;
        mapped.generation_delta = generation_delta;
        if metrics.as_object().is_some_and(|values| !values.is_empty()) {
            for chunk in &mut mapped.chunks {
                chunk["provider_metrics"] = metrics.clone();
            }
        }
        Ok(mapped)
    }

    pub fn provider_items(&self) -> Result<Option<Value>> {
        match self.protocol {
            super::Protocol::ChatCompletions => Ok(None),
            super::Protocol::OpenAiResponses => Ok(self.responses_output.clone()),
            super::Protocol::AnthropicMessages => {
                let items = self
                    .anthropic_blocks
                    .values()
                    .filter_map(|block| block.content.clone())
                    .collect::<Vec<_>>();
                if items.is_empty() {
                    Ok(None)
                } else {
                    let items = Value::Array(items);
                    ensure!(
                        serde_json::to_vec(&items)?.len() <= super::MAX_PROVIDER_STATE_BYTES,
                        "provider continuation state exceeds the size limit"
                    );
                    Ok(Some(items))
                }
            }
        }
    }

    fn account_anthropic_state(&mut self, bytes: usize) -> Result<()> {
        self.anthropic_state_bytes = self.anthropic_state_bytes.saturating_add(bytes);
        ensure!(
            self.anthropic_state_bytes <= super::MAX_PROVIDER_STATE_BYTES,
            "provider continuation state exceeds the size limit"
        );
        Ok(())
    }

    fn append_anthropic_field(
        &mut self,
        block_index: u64,
        block_type: &str,
        field: &str,
        delta: &str,
    ) -> Result<()> {
        self.account_anthropic_state(delta.len())?;
        let state = self.anthropic_blocks.entry(block_index).or_default();
        let content = state
            .content
            .get_or_insert_with(|| json!({"type":block_type,field:""}));
        let mut value = content[field].as_str().unwrap_or_default().to_owned();
        value.push_str(delta);
        content[field] = json!(value);
        Ok(())
    }

    fn next_tool_index(&mut self) -> Result<usize> {
        ensure!(
            self.next_tool_index < MAX_TOOL_CALLS,
            "too many streamed tool calls"
        );
        let index = self.next_tool_index;
        self.next_tool_index += 1;
        Ok(index)
    }

    fn responses_tool_index(&mut self, output_index: u64) -> Result<usize> {
        if let Some(index) = self.tool_indexes.get(&output_index) {
            return Ok(*index);
        }
        let index = self.next_tool_index()?;
        self.tool_indexes.insert(output_index, index);
        Ok(index)
    }

    fn anthropic_tool_index(&mut self, block_index: u64) -> Result<usize> {
        if let Some(index) = self
            .anthropic_blocks
            .get(&block_index)
            .and_then(|block| block.tool_index)
        {
            return Ok(index);
        }
        let index = self.next_tool_index()?;
        self.anthropic_blocks
            .entry(block_index)
            .or_default()
            .tool_index = Some(index);
        Ok(index)
    }

    fn map_responses(&mut self, event: Value) -> Result<MappedEvent> {
        let event_type = event["type"].as_str().unwrap_or_default();
        let output_index = event["output_index"].as_u64();
        match event_type {
            "error" => bail!("provider reported a streaming error"),
            "response.failed" => bail!("provider response failed"),
            "response.output_text.delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                if let (Some(index), Some(content_index)) =
                    (output_index, event["content_index"].as_u64())
                {
                    self.text_indexes.insert((index, content_index));
                }
                Ok(Self::text_chunk(delta))
            }
            "response.refusal.delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                Ok(Self::text_chunk(delta))
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                Ok(Self::reasoning_chunk(delta))
            }
            "response.output_text.done" => {
                let index = output_index.unwrap_or_default();
                let content_index = event["content_index"].as_u64().unwrap_or_default();
                if self.text_indexes.contains(&(index, content_index)) {
                    Ok(MappedEvent::ignore())
                } else {
                    self.text_indexes.insert((index, content_index));
                    Ok(Self::text_chunk(event["text"].as_str().unwrap_or_default()))
                }
            }
            "response.output_item.added" => {
                let item = &event["item"];
                if item["type"] != "function_call" {
                    return Ok(MappedEvent::ignore());
                }
                let output_index =
                    output_index.context("function call event has no output index")?;
                let index = self.responses_tool_index(output_index)?;
                Ok(Self::tool_chunk(
                    index,
                    item["call_id"].as_str(),
                    item["name"].as_str(),
                    Some(""),
                ))
            }
            "response.function_call_arguments.delta" => {
                let output_index =
                    output_index.context("function argument event has no output index")?;
                let index = self.responses_tool_index(output_index)?;
                self.tool_argument_deltas.insert(output_index);
                Ok(Self::tool_chunk(index, None, None, event["delta"].as_str()))
            }
            "response.function_call_arguments.done" => {
                let output_index =
                    output_index.context("function argument event has no output index")?;
                if self.tool_argument_deltas.contains(&output_index)
                    || self.complete_tool_arguments.contains(&output_index)
                {
                    return Ok(MappedEvent::ignore());
                }
                let index = self.responses_tool_index(output_index)?;
                self.complete_tool_arguments.insert(output_index);
                Ok(Self::tool_chunk(
                    index,
                    None,
                    event["name"].as_str(),
                    event["arguments"].as_str(),
                ))
            }
            "response.output_item.done" => {
                let item = &event["item"];
                if item["type"] != "function_call" {
                    return Ok(MappedEvent::ignore());
                }
                let output_index =
                    output_index.context("function call event has no output index")?;
                if self.tool_argument_deltas.contains(&output_index)
                    || self.complete_tool_arguments.contains(&output_index)
                {
                    return Ok(MappedEvent::ignore());
                }
                let index = self.responses_tool_index(output_index)?;
                self.complete_tool_arguments.insert(output_index);
                Ok(Self::tool_chunk(
                    index,
                    item["call_id"].as_str(),
                    item["name"].as_str(),
                    item["arguments"].as_str(),
                ))
            }
            "response.completed" => {
                let response = &event["response"];
                self.responses_output = response["output"].as_array().cloned().map(Value::Array);
                let mut chunks = self.responses_final_items(response)?;
                let model = response["model"].as_str();
                let usage = normalize_openai_usage(&response["usage"]);
                let finish = if self.next_tool_index > 0 {
                    "tool_calls"
                } else {
                    "stop"
                };
                chunks.push(json!({
                    "model": model,
                    "usage": usage,
                    "choices": [{"delta": {}, "finish_reason": finish}],
                }));
                Ok(MappedEvent::terminal(chunks))
            }
            "response.incomplete" => {
                let response = &event["response"];
                let mut chunks = self.responses_final_items(response)?;
                chunks.push(json!({
                    "model": response["model"],
                    "usage": normalize_openai_usage(&response["usage"]),
                    "choices": [{"delta": {}, "finish_reason": "length"}],
                }));
                Ok(MappedEvent::terminal(chunks))
            }
            _ => Ok(MappedEvent::ignore()),
        }
    }

    fn responses_final_items(&mut self, response: &Value) -> Result<Vec<Value>> {
        let mut chunks = Vec::new();
        let Some(items) = response["output"].as_array() else {
            return Ok(chunks);
        };
        for (output_index, item) in items.iter().enumerate() {
            match item["type"].as_str().unwrap_or_default() {
                "message" => {
                    if let Some(parts) = item["content"].as_array() {
                        for (content_index, part) in parts.iter().enumerate() {
                            if part["type"] == "output_text"
                                && !self
                                    .text_indexes
                                    .contains(&(output_index as u64, content_index as u64))
                            {
                                let text = part["text"].as_str().unwrap_or_default();
                                if !text.is_empty() {
                                    self.text_indexes
                                        .insert((output_index as u64, content_index as u64));
                                    chunks.push(Self::text_chunk(text).chunks.remove(0));
                                }
                            }
                        }
                    }
                }
                "function_call" => {
                    let output_index = output_index as u64;
                    let index = self.responses_tool_index(output_index)?;
                    chunks.push(
                        Self::tool_chunk(
                            index,
                            item["call_id"].as_str(),
                            item["name"].as_str(),
                            Some(""),
                        )
                        .chunks
                        .remove(0),
                    );
                    if !self.tool_argument_deltas.contains(&output_index)
                        && !self.complete_tool_arguments.contains(&output_index)
                    {
                        self.complete_tool_arguments.insert(output_index);
                        chunks.push(
                            Self::tool_chunk(index, None, None, item["arguments"].as_str())
                                .chunks
                                .remove(0),
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(chunks)
    }

    fn map_anthropic(&mut self, event: Value) -> Result<MappedEvent> {
        match event["type"].as_str().unwrap_or_default() {
            "error" => bail!("provider reported a streaming error"),
            "message_start" => {
                let message = &event["message"];
                Ok(MappedEvent::chunk(json!({
                    "model": message["model"],
                    "usage": normalize_anthropic_usage(&message["usage"], None),
                    "choices": [],
                })))
            }
            "content_block_start" => {
                let block_index = event["index"]
                    .as_u64()
                    .context("content block has no index")?;
                let block = &event["content_block"];
                self.account_anthropic_state(serde_json::to_vec(block)?.len())?;
                self.anthropic_blocks
                    .entry(block_index)
                    .or_default()
                    .content = Some(block.clone());
                match block["type"].as_str().unwrap_or_default() {
                    "text" => Ok(Self::text_chunk(block["text"].as_str().unwrap_or_default())),
                    "tool_use" => {
                        let tool_index = self.anthropic_tool_index(block_index)?;
                        let state = self.anthropic_blocks.entry(block_index).or_default();
                        state.input =
                            Some(block.get("input").cloned().unwrap_or_else(|| json!({})));
                        Ok(Self::tool_chunk(
                            tool_index,
                            block["id"].as_str(),
                            block["name"].as_str(),
                            Some(""),
                        ))
                    }
                    _ => Ok(MappedEvent::ignore()),
                }
            }
            "content_block_delta" => {
                let block_index = event["index"]
                    .as_u64()
                    .context("content block delta has no index")?;
                match event["delta"]["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        let text = event["delta"]["text"].as_str().unwrap_or_default();
                        self.append_anthropic_field(block_index, "text", "text", text)?;
                        Ok(Self::text_chunk(text))
                    }
                    "thinking_delta" => {
                        let thinking = event["delta"]["thinking"].as_str().unwrap_or_default();
                        self.append_anthropic_field(block_index, "thinking", "thinking", thinking)?;
                        Ok(Self::reasoning_chunk(thinking))
                    }
                    "signature_delta" => {
                        let signature = event["delta"]["signature"].as_str().unwrap_or_default();
                        self.append_anthropic_field(
                            block_index,
                            "thinking",
                            "signature",
                            signature,
                        )?;
                        Ok(MappedEvent::ignore())
                    }
                    "input_json_delta" => {
                        let partial = event["delta"]["partial_json"].as_str().unwrap_or_default();
                        self.account_anthropic_state(partial.len())?;
                        let tool_index = self.anthropic_tool_index(block_index)?;
                        if let Some(state) = self.anthropic_blocks.get_mut(&block_index) {
                            state.argument_delta_seen = true;
                            state.argument_json.push_str(partial);
                        }
                        Ok(Self::tool_chunk(tool_index, None, None, Some(partial)))
                    }
                    _ => Ok(MappedEvent::ignore()),
                }
            }
            "content_block_stop" => {
                let block_index = event["index"]
                    .as_u64()
                    .context("content block stop has no index")?;
                let Some(state) = self.anthropic_blocks.get(&block_index) else {
                    return Ok(MappedEvent::ignore());
                };
                let Some(tool_index) = state.tool_index else {
                    return Ok(MappedEvent::ignore());
                };
                let arguments_streamed = state.argument_delta_seen;
                let input = if arguments_streamed {
                    let input: Value = serde_json::from_str(&state.argument_json)
                        .context("incomplete Anthropic tool arguments")?;
                    ensure!(input.is_object(), "expected a tool arguments object");
                    input
                } else {
                    state.input.clone().unwrap_or_else(|| json!({}))
                };
                if let Some(state) = self.anthropic_blocks.get_mut(&block_index)
                    && let Some(content) = &mut state.content
                {
                    content["input"] = input.clone();
                }
                if arguments_streamed {
                    return Ok(MappedEvent::ignore());
                }
                let arguments = serde_json::to_string(&input)?;
                Ok(Self::tool_chunk(tool_index, None, None, Some(&arguments)))
            }
            "message_delta" => {
                let stop_reason = event["delta"]["stop_reason"].as_str();
                let finish = match stop_reason {
                    Some("tool_use") => "tool_calls",
                    Some("end_turn" | "stop_sequence" | "refusal") => "stop",
                    Some(other) => other,
                    None => "",
                };
                Ok(MappedEvent::chunk(json!({
                    "usage": normalize_anthropic_usage(&event["usage"], None),
                    "choices": [{"delta": {}, "finish_reason": finish}],
                })))
            }
            "message_stop" => Ok(MappedEvent::terminal(Vec::new())),
            _ => Ok(MappedEvent::ignore()),
        }
    }

    fn text_chunk(text: &str) -> MappedEvent {
        if text.is_empty() {
            MappedEvent::ignore()
        } else {
            MappedEvent::chunk(json!({"choices":[{"delta":{"content":text}}]}))
        }
    }

    fn reasoning_chunk(text: &str) -> MappedEvent {
        if text.is_empty() {
            MappedEvent::ignore()
        } else {
            MappedEvent::chunk(json!({"choices":[{"delta":{"reasoning_content":text}}]}))
        }
    }

    fn tool_chunk(
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
    ) -> MappedEvent {
        let mut call = json!({"index":index,"function":{}});
        if let Some(id) = id {
            call["id"] = json!(id);
        }
        if let Some(name) = name {
            call["function"]["name"] = json!(name);
        }
        if let Some(arguments) = arguments {
            call["function"]["arguments"] = json!(arguments);
        }
        MappedEvent::chunk(json!({"choices":[{"delta":{"tool_calls":[call]}}]}))
    }
}

fn has_generation_delta(protocol: super::Protocol, event: &Value) -> bool {
    match protocol {
        super::Protocol::ChatCompletions => {
            let delta = &event["choices"][0]["delta"];
            delta["content"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
                || delta["reasoning_content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                || delta["reasoning"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                || delta["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
        }
        super::Protocol::OpenAiResponses => {
            matches!(
                event["type"].as_str(),
                Some(
                    "response.output_text.delta"
                        | "response.refusal.delta"
                        | "response.reasoning_summary_text.delta"
                        | "response.reasoning_text.delta"
                        | "response.function_call_arguments.delta"
                )
            ) && event["delta"]
                .as_str()
                .is_some_and(|delta| !delta.is_empty())
        }
        super::Protocol::AnthropicMessages => match event["type"].as_str() {
            Some("content_block_delta") => [
                event["delta"]["text"].as_str(),
                event["delta"]["thinking"].as_str(),
                event["delta"]["partial_json"].as_str(),
            ]
            .into_iter()
            .flatten()
            .any(|delta| !delta.is_empty()),
            Some("content_block_start") => {
                event["content_block"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                    || event["content_block"]["input"]
                        .as_object()
                        .is_some_and(|input| !input.is_empty())
            }
            _ => false,
        },
    }
}

/// Normalize optional timing/rate extensions from common local and hosted providers.
/// Token usage itself remains sourced from the protocol-specific usage normalizers.
fn normalize_provider_metrics(event: &Value) -> Value {
    let candidates = [
        event,
        &event["metrics"],
        &event["timings"],
        &event["usage"],
        &event["response"],
        &event["response"]["metrics"],
        &event["response"]["timings"],
        &event["response"]["usage"],
        &event["message"],
        &event["message"]["metrics"],
        &event["message"]["timings"],
        &event["message"]["usage"],
    ];
    let rate = candidates.iter().find_map(|candidate| {
        [
            "generation_tokens_per_second",
            "completion_tokens_per_second",
            "eval_tokens_per_second",
            "tokens_per_second",
            "predicted_per_second",
            "eval_rate",
        ]
        .iter()
        .find_map(|key| positive_number(&candidate[key]))
    });
    let timing = candidates.iter().find_map(|candidate| {
        let tokens = [
            "predicted_n",
            "eval_count",
            "eval_tokens",
            "generated_tokens",
            "output_tokens",
            "completion_tokens",
        ]
        .iter()
        .find_map(|key| candidate[key].as_u64())
        .filter(|tokens| *tokens > 0)?;
        let milliseconds = positive_number(&candidate["generation_duration_ms"])
            .or_else(|| positive_number(&candidate["eval_duration_ms"]))
            .or_else(|| positive_number(&candidate["predicted_ms"]))
            .or_else(|| positive_number(&candidate["eval_time_ms"]))
            .or_else(|| {
                positive_number(&candidate["generation_duration_seconds"])
                    .map(|seconds| seconds * 1_000.0)
            })
            .or_else(|| {
                positive_number(&candidate["eval_duration_seconds"])
                    .map(|seconds| seconds * 1_000.0)
            })
            .or_else(|| {
                candidate["eval_duration_ns"]
                    .as_u64()
                    .map(|nanos| nanos as f64 / 1_000_000.0)
                    .filter(|milliseconds| milliseconds.is_finite() && *milliseconds > 0.0)
            })
            // Ollama-compatible local servers report eval_duration in nanoseconds.
            .or_else(|| {
                candidate["eval_duration"]
                    .as_u64()
                    .map(|nanos| nanos as f64 / 1_000_000.0)
                    .filter(|milliseconds| milliseconds.is_finite() && *milliseconds > 0.0)
            })?;
        Some((tokens, milliseconds))
    });
    let mut normalized = json!({});
    if let Some(rate) = rate {
        normalized["tokens_per_second"] = json!(rate);
    }
    if let Some((tokens, milliseconds)) = timing {
        normalized["eval_tokens"] = json!(tokens);
        normalized["eval_duration_ms"] = json!(milliseconds);
    }
    normalized
}

fn has_provider_metric_payload(event: &Value) -> bool {
    const RATE_KEYS: &[&str] = &[
        "generation_tokens_per_second",
        "completion_tokens_per_second",
        "tokens_per_second",
        "eval_tokens_per_second",
        "predicted_per_second",
        "eval_rate",
        "eval_count",
        "eval_tokens",
        "predicted_n",
        "eval_duration",
        "eval_duration_ns",
        "eval_duration_ms",
        "eval_duration_seconds",
        "eval_time_ms",
        "generation_duration_seconds",
        "predicted_ms",
        "generation_duration_ms",
    ];
    let root_fields = [
        event,
        &event["timings"],
        &event["metrics"],
        &event["response"]["timings"],
        &event["response"]["metrics"],
        &event["message"]["timings"],
        &event["message"]["metrics"],
    ];
    root_fields
        .iter()
        .any(|candidate| RATE_KEYS.iter().any(|key| candidate.get(key).is_some()))
        || [
            &event["usage"],
            &event["response"]["usage"],
            &event["message"]["usage"],
        ]
        .iter()
        .any(|usage| RATE_KEYS.iter().any(|key| usage.get(key).is_some()))
}

fn positive_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|number| number.is_finite() && *number > 0.0)
}

pub(super) fn request_payload(
    protocol: super::Protocol,
    endpoint: &str,
    model: &str,
    effort: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
) -> Result<Value> {
    match protocol {
        super::Protocol::ChatCompletions => {
            let messages = messages
                .iter()
                .map(|message| {
                    let mut message = message.clone();
                    if let Some(fields) = message.as_object_mut() {
                        fields.remove("_provider_state");
                    }
                    message
                })
                .collect::<Vec<_>>();
            let mut payload = json!({
                "model": model,
                "reasoning_effort": effort,
                "messages": messages,
                "stream": true,
                "stream_options": {"include_usage":true},
                "temperature": 0,
                "max_tokens": max_tokens,
            });
            if !tools.is_empty() {
                payload["tools"] = json!(tools);
            }
            Ok(payload)
        }
        super::Protocol::OpenAiResponses => {
            responses_payload(endpoint, model, effort, messages, tools, max_tokens)
        }
        super::Protocol::AnthropicMessages => {
            anthropic_payload(endpoint, model, effort, messages, tools, max_tokens)
        }
    }
}

fn responses_payload(
    endpoint: &str,
    model: &str,
    effort: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
) -> Result<Value> {
    let mut input = Vec::new();
    let mut instructions = Vec::new();
    for message in messages {
        match message["role"].as_str().unwrap_or_default() {
            "system" | "developer" => {
                let text = message_text(&message["content"]);
                if !text.is_empty() {
                    instructions.push(text);
                }
            }
            "tool" => {
                let call_id = message["tool_call_id"]
                    .as_str()
                    .context("tool result has no call ID")?;
                input.push(json!({
                    "type":"function_call_output",
                    "call_id":call_id,
                    "output":content_to_string(&message["content"]),
                }));
            }
            "assistant" => {
                if let Some(items) = matching_provider_items(
                    message,
                    super::Protocol::OpenAiResponses,
                    endpoint,
                    model,
                )? {
                    input.extend(items.iter().cloned());
                    continue;
                }
                let content = responses_content(&message["content"], false)?;
                if !content_is_empty(&message["content"]) {
                    input.push(json!({"role":"assistant","content":content}));
                }
                if let Some(calls) = message["tool_calls"].as_array() {
                    for call in calls {
                        input.push(json!({
                            "type":"function_call",
                            "call_id":call["id"],
                            "name":call["function"]["name"],
                            "arguments":call["function"]["arguments"],
                        }));
                    }
                }
            }
            role => {
                let content = responses_content(&message["content"], true)?;
                if content_is_empty(&message["content"]) {
                    continue;
                }
                input.push(json!({"role":role,"content":content}));
            }
        }
    }
    let mut payload = json!({
        "model":model,
        "input":input,
        "reasoning":{"effort":effort},
        "stream":true,
        "store":false,
        "max_output_tokens":max_tokens,
    });
    if !instructions.is_empty() {
        payload["instructions"] = json!(instructions.join("\n\n"));
    }
    if !tools.is_empty() {
        payload["tools"] = json!(responses_tools(tools)?);
    }
    Ok(payload)
}

fn responses_tools(tools: &[Value]) -> Result<Vec<Value>> {
    tools
        .iter()
        .map(|tool| {
            let function = if tool["type"] == "function" {
                &tool["function"]
            } else {
                tool
            };
            ensure!(function["name"].is_string(), "function tool has no name");
            ensure!(
                function["parameters"].is_object(),
                "function tool has no parameters"
            );
            let mut mapped = json!({
                "type":"function",
                "name":function["name"],
                "parameters":function["parameters"],
            });
            if function["description"].is_string() {
                mapped["description"] = function["description"].clone();
            }
            if function.get("strict").is_some() {
                mapped["strict"] = function["strict"].clone();
            }
            Ok(mapped)
        })
        .collect()
}

fn responses_content(content: &Value, user: bool) -> Result<Value> {
    match content {
        Value::String(_) => Ok(content.clone()),
        Value::Array(parts) => {
            let mapped = parts
                .iter()
                .map(|part| match part["type"].as_str().unwrap_or_default() {
                    "text" => Ok(json!({
                        "type": if user {"input_text"} else {"output_text"},
                        "text":part["text"],
                    })),
                    "image_url" => Ok(json!({
                        "type":"input_image",
                        "image_url":part["image_url"]["url"],
                    })),
                    "input_text" | "output_text" | "input_image" => Ok(part.clone()),
                    _ => bail!("unsupported content block for OpenAI Responses"),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(json!(mapped))
        }
        Value::Null => Ok(Value::String(String::new())),
        _ => Ok(Value::String(content_to_string(content))),
    }
}

fn anthropic_payload(
    endpoint: &str,
    model: &str,
    effort: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
) -> Result<Value> {
    let mut system = Vec::new();
    let mut conversation: Vec<Value> = Vec::new();
    for message in messages {
        match message["role"].as_str().unwrap_or_default() {
            "system" | "developer" => {
                let text = message_text(&message["content"]);
                if !text.is_empty() {
                    system.push(text);
                }
            }
            "tool" => {
                let call_id = message["tool_call_id"]
                    .as_str()
                    .context("tool result has no call ID")?;
                let result = json!({
                    "type":"tool_result",
                    "tool_use_id":call_id,
                    "content":anthropic_content(&message["content"])?
                });
                if conversation
                    .last()
                    .is_some_and(|previous| previous["role"] == "user")
                {
                    conversation.last_mut().unwrap()["content"]
                        .as_array_mut()
                        .context("invalid normalized user message")?
                        .push(result);
                } else {
                    conversation.push(json!({"role":"user","content":[result]}));
                }
            }
            "assistant" => {
                let content = if let Some(items) = matching_provider_items(
                    message,
                    super::Protocol::AnthropicMessages,
                    endpoint,
                    model,
                )? {
                    items.to_vec()
                } else {
                    let mut content = anthropic_content(&message["content"])?
                        .as_array()
                        .cloned()
                        .unwrap_or_else(|| {
                            if message["content"].is_string()
                                && !message["content"].as_str().unwrap().is_empty()
                            {
                                vec![json!({"type":"text","text":message["content"]})]
                            } else {
                                Vec::new()
                            }
                        });
                    if let Some(calls) = message["tool_calls"].as_array() {
                        for call in calls {
                            let input: Value = serde_json::from_str(
                                call["function"]["arguments"].as_str().unwrap_or("{}"),
                            )
                            .context("invalid assistant tool arguments in history")?;
                            ensure!(input.is_object(), "expected a tool arguments object");
                            content.push(json!({
                                "type":"tool_use",
                                "id":call["id"],
                                "name":call["function"]["name"],
                                "input":input,
                            }));
                        }
                    }
                    content
                };
                if !content.is_empty() {
                    push_anthropic_message(&mut conversation, "assistant", Value::Array(content));
                }
            }
            _ => {
                let content = anthropic_content(&message["content"])?;
                if !content_is_empty(&message["content"]) {
                    push_anthropic_message(&mut conversation, "user", content);
                }
            }
        }
    }
    let mut payload = json!({
        "model":model,
        "max_tokens":max_tokens,
        "messages":conversation,
        "stream":true,
        "output_config":{"effort":effort},
    });
    if !system.is_empty() {
        payload["system"] = json!(system.join("\n\n"));
    }
    if !tools.is_empty() {
        payload["tools"] = json!(anthropic_tools(tools)?);
    }
    Ok(payload)
}

fn matching_provider_items<'a>(
    message: &'a Value,
    protocol: super::Protocol,
    endpoint: &str,
    model: &str,
) -> Result<Option<&'a [Value]>> {
    let state = &message["_provider_state"];
    if state["protocol"].as_str() != Some(protocol.state_key())
        || state["endpoint"].as_str() != Some(endpoint)
        || state["model"].as_str() != Some(model)
    {
        return Ok(None);
    }
    let Some(items) = state["items"].as_array() else {
        return Ok(None);
    };
    ensure!(
        serde_json::to_vec(items)?.len() <= super::MAX_PROVIDER_STATE_BYTES,
        "provider continuation state exceeds the size limit"
    );
    Ok(Some(items))
}

fn push_anthropic_message(messages: &mut Vec<Value>, role: &str, content: Value) {
    if messages
        .last()
        .is_some_and(|previous| previous["role"] == role)
    {
        let previous = messages.last_mut().unwrap();
        let mut blocks = match std::mem::replace(&mut previous["content"], Value::Null) {
            Value::Array(blocks) => blocks,
            prior if !content_is_empty(&prior) => vec![anthropic_text_block(prior)],
            _ => Vec::new(),
        };
        match content {
            Value::Array(new_blocks) => blocks.extend(new_blocks),
            value if !content_is_empty(&value) => blocks.push(anthropic_text_block(value)),
            _ => {}
        }
        previous["content"] = json!(blocks);
    } else {
        messages.push(json!({"role":role,"content":content}));
    }
}

fn anthropic_text_block(content: Value) -> Value {
    json!({"type":"text","text":content_to_string(&content)})
}

fn anthropic_tools(tools: &[Value]) -> Result<Vec<Value>> {
    tools
        .iter()
        .map(|tool| {
            let function = if tool["type"] == "function" {
                &tool["function"]
            } else {
                tool
            };
            ensure!(function["name"].is_string(), "function tool has no name");
            ensure!(
                function["parameters"].is_object(),
                "function tool has no parameters"
            );
            let mut mapped = json!({
                "name":function["name"],
                "input_schema":function["parameters"],
            });
            if function["description"].is_string() {
                mapped["description"] = function["description"].clone();
            }
            Ok(mapped)
        })
        .collect()
}

fn anthropic_content(content: &Value) -> Result<Value> {
    match content {
        Value::String(_) => Ok(content.clone()),
        Value::Array(parts) => {
            let mapped = parts
                .iter()
                .map(|part| match part["type"].as_str().unwrap_or_default() {
                    "text" => Ok(json!({"type":"text","text":part["text"]})),
                    "image_url" => anthropic_image(&part["image_url"]["url"]),
                    "image" => {
                        if part["source"]["type"] == "base64" {
                            Ok(part.clone())
                        } else {
                            anthropic_image(&part["source"]["url"])
                        }
                    }
                    "tool_result" | "tool_use" => Ok(part.clone()),
                    _ => bail!("unsupported content block for Anthropic Messages"),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(json!(mapped))
        }
        Value::Null => Ok(Value::String(String::new())),
        _ => Ok(Value::String(content_to_string(content))),
    }
}

fn anthropic_image(url: &Value) -> Result<Value> {
    let url = url.as_str().context("image URL is missing")?;
    let data_url = url
        .strip_prefix("data:")
        .context("Anthropic Messages only accepts base64 image data")?;
    let (media_type, encoded) = data_url
        .split_once(";base64,")
        .context("invalid base64 image data URL")?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("invalid base64 image data")?;
    Ok(json!({
        "type":"image",
        "source":{"type":"base64","media_type":media_type,"data":base64::engine::general_purpose::STANDARD.encode(raw)},
    }))
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn content_is_empty(content: &Value) -> bool {
    match content {
        Value::Null => true,
        Value::String(value) => value.is_empty(),
        Value::Array(values) => values.is_empty(),
        _ => false,
    }
}

fn content_to_string(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        _ => serde_json::to_string(content).unwrap_or_default(),
    }
}

fn normalize_openai_usage(usage: &Value) -> Value {
    let input = usage["input_tokens"].as_u64();
    let output = usage["output_tokens"].as_u64();
    let total = usage["total_tokens"]
        .as_u64()
        .or_else(|| input.zip(output).map(|(i, o)| i.saturating_add(o)));
    let mut mapped = json!({});
    if let Some(input) = input {
        mapped["prompt_tokens"] = json!(input);
    }
    if let Some(output) = output {
        mapped["completion_tokens"] = json!(output);
    }
    if let Some(total) = total {
        mapped["total_tokens"] = json!(total);
    }
    let cached = usage["input_tokens_details"]["cached_tokens"].as_u64();
    let cache_write = usage["input_tokens_details"]["cache_write_tokens"].as_u64();
    if cached.is_some() || cache_write.is_some() {
        mapped["prompt_tokens_details"] = json!({
            "cached_tokens":cached.unwrap_or_default(),
            "cache_creation_tokens":cache_write.unwrap_or_default(),
        });
    }
    if let Some(reasoning) = usage["output_tokens_details"]["reasoning_tokens"].as_u64() {
        mapped["completion_tokens_details"] = json!({"reasoning_tokens":reasoning});
    }
    mapped
}

fn normalize_anthropic_usage(usage: &Value, output_tokens: Option<u64>) -> Value {
    let input = usage["input_tokens"].as_u64();
    let output = output_tokens.or_else(|| usage["output_tokens"].as_u64());
    let total = input.zip(output).map(|(i, o)| i.saturating_add(o));
    let mut mapped = json!({});
    if let Some(input) = input {
        mapped["prompt_tokens"] = json!(input);
    }
    if let Some(output) = output {
        mapped["completion_tokens"] = json!(output);
    }
    if let Some(total) = total {
        mapped["total_tokens"] = json!(total);
    }
    if let Some(cached) = usage["cache_read_input_tokens"].as_u64() {
        mapped["prompt_tokens_details"] = json!({"cached_tokens":cached});
    }
    if let Some(cache_write) = usage["cache_creation_input_tokens"].as_u64() {
        mapped["prompt_tokens_details"]["cache_creation_tokens"] = json!(cache_write);
    }
    mapped
}

pub(super) fn retry_after(value: Option<&reqwest::header::HeaderValue>) -> Option<Duration> {
    let value = value?.to_str().ok()?;
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    Some(
        when.duration_since(std::time::SystemTime::now())
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_request_preserves_tool_history_and_maps_tool_schemas() {
        let messages = vec![
            json!({"role":"system","content":"instructions"}),
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"}}]}),
            json!({"role":"tool","tool_call_id":"call_1","content":"source"}),
            json!({"role":"user","content":"continue"}),
        ];
        let tools = vec![
            json!({"type":"function","function":{"name":"read_file","description":"Read a file","parameters":{"type":"object"}}}),
        ];
        let request = request_payload(
            super::super::Protocol::OpenAiResponses,
            "https://api.openai.test/v1/responses",
            "model",
            "high",
            &messages,
            &tools,
            128,
        )
        .unwrap();
        assert_eq!(request["instructions"], "instructions");
        assert_eq!(request["max_output_tokens"], 128);
        assert_eq!(request["input"][0]["type"], "function_call");
        assert_eq!(request["input"][1]["type"], "function_call_output");
        assert_eq!(request["input"][1]["call_id"], "call_1");
        assert_eq!(request["tools"][0]["name"], "read_file");
        assert!(request["tools"][0].get("function").is_none());
    }

    #[test]
    fn responses_request_maps_cli_images_to_input_images() {
        let messages = vec![json!({
            "role":"user",
            "content":[
                {"type":"text","text":"describe"},
                {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,aGVsbG8="}}
            ]
        })];
        let request = request_payload(
            super::super::Protocol::OpenAiResponses,
            "https://api.openai.test/v1/responses",
            "model",
            "low",
            &messages,
            &[],
            64,
        )
        .unwrap();
        assert_eq!(request["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(request["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(
            request["input"][0]["content"][1]["image_url"],
            "data:image/jpeg;base64,aGVsbG8="
        );
    }

    #[test]
    fn responses_reuses_encrypted_items_only_for_the_same_route_and_model() {
        let endpoint = "https://api.openai.test/v1/responses";
        let prior_items = json!([
            {"type":"reasoning","encrypted_content":"sealed"},
            {"type":"function_call","call_id":"call_1","name":"read_file","arguments":"{}"}
        ]);
        let messages = vec![json!({
            "role":"assistant",
            "content":"chat fallback",
            "tool_calls":[{"id":"other","type":"function","function":{"name":"other","arguments":"{}"}}],
            "_provider_state":{"protocol":"openai_responses","endpoint":endpoint,"model":"model","items":prior_items.clone()}
        })];

        let matching = request_payload(
            super::super::Protocol::OpenAiResponses,
            endpoint,
            "model",
            "medium",
            &messages,
            &[],
            64,
        )
        .unwrap();
        assert_eq!(matching["input"], prior_items);

        for (different_endpoint, different_model) in [
            ("https://api.openai.test/v2/responses", "model"),
            (endpoint, "model-alias"),
        ] {
            let fallback = request_payload(
                super::super::Protocol::OpenAiResponses,
                different_endpoint,
                different_model,
                "medium",
                &messages,
                &[],
                64,
            )
            .unwrap();
            assert_eq!(fallback["input"][0]["content"], "chat fallback");
            assert_eq!(fallback["input"][1]["type"], "function_call");
        }
    }

    #[test]
    fn chat_completions_never_receives_private_provider_state() {
        let messages = vec![json!({
            "role":"assistant",
            "content":"visible",
            "_provider_state":{"protocol":"anthropic_messages","items":[{"signature":"private"}]}
        })];
        let request = request_payload(
            super::super::Protocol::ChatCompletions,
            "https://api.example.test/v1/chat/completions",
            "model",
            "low",
            &messages,
            &[],
            64,
        )
        .unwrap();
        assert_eq!(request["messages"][0]["content"], "visible");
        assert!(request["messages"][0].get("_provider_state").is_none());
    }

    #[test]
    fn anthropic_request_groups_tool_results_and_emits_native_tools() {
        let messages = vec![
            json!({"role":"system","content":"instructions"}),
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"}}]}),
            json!({"role":"tool","tool_call_id":"call_1","content":"source"}),
            json!({"role":"tool","tool_call_id":"call_2","content":"more"}),
            json!({"role":"user","content":"continue"}),
        ];
        let tools = vec![
            json!({"type":"function","function":{"name":"read_file","description":"Read a file","parameters":{"type":"object"}}}),
        ];
        let request = request_payload(
            super::super::Protocol::AnthropicMessages,
            "https://api.anthropic.test/v1/messages",
            "model",
            "xhigh",
            &messages,
            &tools,
            128,
        )
        .unwrap();
        assert_eq!(request["system"], "instructions");
        assert_eq!(request["max_tokens"], 128);
        assert_eq!(request["output_config"]["effort"], "xhigh");
        assert_eq!(request["messages"][0]["role"], "assistant");
        assert_eq!(request["messages"][0]["content"][0]["type"], "tool_use");
        assert_eq!(request["messages"][1]["role"], "user");
        assert_eq!(request["messages"][1]["content"][0]["type"], "tool_result");
        assert_eq!(request["messages"][1]["content"][1]["type"], "tool_result");
        assert_eq!(request["tools"][0]["input_schema"]["type"], "object");
    }

    #[test]
    fn anthropic_request_converts_cli_data_images_to_native_base64_blocks() {
        let messages = vec![json!({
            "role":"user",
            "content":[
                {"type":"text","text":"describe"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8="}}
            ]
        })];
        let request = request_payload(
            super::super::Protocol::AnthropicMessages,
            "https://api.anthropic.test/v1/messages",
            "model",
            "medium",
            &messages,
            &[],
            64,
        )
        .unwrap();
        assert_eq!(request["messages"][0]["content"][0]["type"], "text");
        assert_eq!(request["messages"][0]["content"][1]["type"], "image");
        assert_eq!(
            request["messages"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(
            request["messages"][0]["content"][1]["source"]["data"],
            "aGVsbG8="
        );
    }

    #[test]
    fn anthropic_reuses_signed_thinking_blocks_only_for_the_same_route_and_model() {
        let endpoint = "https://api.anthropic.test/v1/messages";
        let signed = json!([
            {"type":"thinking","thinking":"careful","signature":"signed"},
            {"type":"tool_use","id":"call_1","name":"read_file","input":{"path":"src/main.rs"}}
        ]);
        let messages = vec![
            json!({"role":"user","content":"inspect"}),
            json!({
                "role":"assistant",
                "content":"chat fallback",
                "tool_calls":[{"id":"other","type":"function","function":{"name":"other","arguments":"{}"}}],
                "_provider_state":{"protocol":"anthropic_messages","endpoint":endpoint,"model":"model","items":signed.clone()}
            }),
        ];
        let matching = request_payload(
            super::super::Protocol::AnthropicMessages,
            endpoint,
            "model",
            "high",
            &messages,
            &[],
            64,
        )
        .unwrap();
        assert_eq!(matching["messages"][1]["content"], signed);

        let switched = request_payload(
            super::super::Protocol::OpenAiResponses,
            "https://api.openai.test/v1/responses",
            "model",
            "high",
            &messages,
            &[],
            64,
        )
        .unwrap();
        assert_eq!(switched["input"][1]["content"], "chat fallback");
    }

    #[test]
    fn oversized_provider_continuation_state_is_rejected_before_reuse() {
        let endpoint = "https://api.openai.test/v1/responses";
        let messages = vec![json!({
            "role":"assistant",
            "content":"fallback",
            "_provider_state":{
                "protocol":"openai_responses",
                "endpoint":endpoint,
                "model":"model",
                "items":[{"type":"message","text":"x".repeat(super::super::MAX_PROVIDER_STATE_BYTES + 1)}]
            }
        })];
        assert!(
            request_payload(
                super::super::Protocol::OpenAiResponses,
                endpoint,
                "model",
                "medium",
                &messages,
                &[],
                64,
            )
            .is_err()
        );
    }

    #[test]
    fn responses_stream_maps_text_tool_arguments_and_usage_to_turn_shape() {
        let mut mapper = StreamMapper::new(super::super::Protocol::OpenAiResponses);
        let mut turn = super::super::Turn::default();
        let events = [
            json!({"type":"response.output_text.delta","output_index":0,"delta":"read"}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_1","name":"read_file"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"src/main.rs\"}"}),
            json!({"type":"response.completed","response":{"model":"model","status":"completed","usage":{"input_tokens":8,"output_tokens":5,"total_tokens":13,"input_tokens_details":{"cached_tokens":2}},"output":[]}}),
        ];
        let mut terminal = false;
        for event in events {
            let mapped = mapper.map(event).unwrap();
            for chunk in mapped.chunks {
                turn.accept(chunk).unwrap();
            }
            terminal |= mapped.terminal;
        }
        turn.validate(terminal).unwrap();
        turn.finalize_metrics(super::super::Protocol::OpenAiResponses, None, 0);
        assert_eq!(turn.text, "read");
        assert_eq!(
            turn.calls[&0].function.arguments,
            r#"{"path":"src/main.rs"}"#
        );
        assert_eq!(turn.usage["prompt_tokens"], 8);
        assert_eq!(turn.usage["completion_tokens"], 5);
        assert_eq!(turn.usage["prompt_tokens_details"]["cached_tokens"], 2);
        assert_eq!(turn.metrics.context_tokens, Some(13));
    }

    #[test]
    fn responses_stream_does_not_duplicate_final_tool_arguments() {
        let mut mapper = StreamMapper::new(super::super::Protocol::OpenAiResponses);
        let mut turn = super::super::Turn::default();
        let events = [
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"read_file"}}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"}}),
            json!({"type":"response.completed","response":{"model":"model","status":"completed","usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2},"output":[{"type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"}]}}),
        ];
        let mut terminal = false;
        for event in events {
            let mapped = mapper.map(event).unwrap();
            for chunk in mapped.chunks {
                turn.accept(chunk).unwrap();
            }
            terminal |= mapped.terminal;
        }
        turn.validate(terminal).unwrap();
        assert_eq!(
            turn.calls[&0].function.arguments,
            r#"{"path":"src/main.rs"}"#
        );
    }

    #[test]
    fn responses_completion_items_are_a_safe_fallback_when_deltas_are_absent() {
        let mut mapper = StreamMapper::new(super::super::Protocol::OpenAiResponses);
        let event = json!({
            "type":"response.completed",
            "response":{
                "model":"model",
                "status":"completed",
                "usage":{"input_tokens":4,"output_tokens":3,"total_tokens":7},
                "output":[
                    {"type":"message","content":[{"type":"output_text","text":"inspect"}]},
                    {"type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"}
                ]
            }
        });
        let mapped = mapper.map(event).unwrap();
        let mut turn = super::super::Turn::default();
        for chunk in mapped.chunks {
            turn.accept(chunk).unwrap();
        }
        turn.validate(mapped.terminal).unwrap();
        assert_eq!(turn.text, "inspect");
        assert_eq!(
            turn.calls[&0].function.arguments,
            r#"{"path":"src/main.rs"}"#
        );
    }

    #[test]
    fn anthropic_stream_maps_text_tool_use_and_cumulative_usage() {
        let mut mapper = StreamMapper::new(super::super::Protocol::AnthropicMessages);
        let mut turn = super::super::Turn::default();
        let events = [
            json!({"type":"message_start","message":{"model":"model","usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":7,"cache_creation_input_tokens":3}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"consider "}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"need "}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"file"}}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"call_1","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"src/main.rs\"}"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}),
            json!({"type":"message_stop"}),
        ];
        let mut terminal = false;
        let wire = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\r\n\r\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>();
        let mut sse = super::super::Sse::default();
        for fragment in wire.as_bytes().chunks(11) {
            for data in sse.push(fragment).unwrap() {
                let event = serde_json::from_slice(&data).unwrap();
                let mapped = mapper.map(event).unwrap();
                for chunk in mapped.chunks {
                    turn.accept(chunk).unwrap();
                }
                terminal |= mapped.terminal;
            }
        }
        turn.validate(terminal).unwrap();
        turn.finalize_metrics(super::super::Protocol::AnthropicMessages, None, 0);
        assert_eq!(turn.text, "need file");
        assert_eq!(
            turn.calls[&0].function.arguments,
            r#"{"path":"src/main.rs"}"#
        );
        assert_eq!(turn.usage["prompt_tokens"], 10);
        assert_eq!(turn.usage["completion_tokens"], 4);
        assert_eq!(turn.usage["total_tokens"], 14);
        assert_eq!(turn.usage["prompt_tokens_details"]["cached_tokens"], 7);
        assert_eq!(
            turn.usage["prompt_tokens_details"]["cache_creation_tokens"],
            3
        );
        assert_eq!(turn.metrics.input_tokens, Some(20));
        assert_eq!(turn.metrics.context_tokens, Some(24));
        let history = mapper.provider_items().unwrap().unwrap();
        assert_eq!(history[0]["type"], "thinking");
        assert_eq!(history[0]["thinking"], "consider ");
        assert_eq!(history[0]["signature"], "signed");
        assert_eq!(history[2]["input"]["path"], "src/main.rs");
    }

    #[test]
    fn anthropic_stream_bounds_accumulated_provider_state() {
        let mut mapper = StreamMapper::new(super::super::Protocol::AnthropicMessages);
        let event = json!({
            "type":"content_block_start",
            "index":0,
            "content_block":{"type":"thinking","thinking":"x".repeat(super::super::MAX_PROVIDER_STATE_BYTES + 1)}
        });
        assert!(mapper.map(event).is_err());
    }

    #[test]
    fn retry_after_accepts_delta_seconds_and_http_date() {
        use reqwest::header::HeaderValue;
        assert_eq!(
            retry_after(Some(&HeaderValue::from_static("17"))),
            Some(Duration::from_secs(17))
        );
        let future = std::time::SystemTime::now() + Duration::from_secs(45);
        let date = HeaderValue::from_str(&httpdate::fmt_http_date(future)).unwrap();
        let seconds = retry_after(Some(&date)).unwrap().as_secs();
        assert!((43..=45).contains(&seconds));
        assert_eq!(
            retry_after(Some(&HeaderValue::from_static("not a date"))),
            None
        );
    }

    #[tokio::test]
    async fn non_success_status_and_retry_after_are_typed_without_reading_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut required = None;
            loop {
                let size = stream.read(&mut buffer).unwrap();
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..size]);
                if required.is_none()
                    && let Some(headers_end) =
                        request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&request[..headers_end]);
                    let body_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or_default();
                    required = Some(headers_end + 4 + body_length);
                }
                if required.is_some_and(|required| request.len() >= required) {
                    break;
                }
            }
            stream
                .write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nRetry-After: 17\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });

        let model = super::super::Model::with_protocol(
            &format!("http://{address}/v1"),
            "test-model".into(),
            "low".into(),
            None,
            super::super::Protocol::ChatCompletions,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut trace = crate::trace::Trace::create(&directory.path().join("trace.jsonl")).unwrap();
        let error = model
            .complete(
                &[json!({"role":"user","content":"hello"})],
                &[],
                64,
                1,
                &mut trace,
                &mut |_| {},
            )
            .await
            .err()
            .unwrap();
        let provider = error.downcast_ref::<super::super::HttpError>().unwrap();
        assert_eq!(provider.status, reqwest::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(provider.retry_after, Some(Duration::from_secs(17)));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn generation_rejects_cross_origin_redirect_and_ignores_its_body() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        fn read_request(stream: &mut TcpStream) -> Vec<u8> {
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut required = None;
            loop {
                let size = stream.read(&mut buffer).unwrap();
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..size]);
                if required.is_none()
                    && let Some(headers_end) =
                        request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&request[..headers_end]);
                    let body_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or_default();
                    required = Some(headers_end + 4 + body_length);
                }
                if required.is_some_and(|required| request.len() >= required) {
                    break;
                }
            }
            request
        }

        let redirect_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"redirect body\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_address = target.local_addr().unwrap();
        let target_body = redirect_body.to_owned();
        let target_server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                match target.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            target_body.len(),
                            target_body
                        );
                        stream.write_all(response.as_bytes()).unwrap();
                        return Some(String::from_utf8_lossy(&request).into_owned());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("redirect target accept failed: {error}"),
                }
            }
        });

        let source = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_address = source.local_addr().unwrap();
        let source_body = redirect_body.to_owned();
        let source_server = std::thread::spawn(move || {
            let (mut stream, _) = source.accept().unwrap();
            let request = read_request(&mut stream);
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_address}/capture\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                source_body.len(),
                source_body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });

        let model = super::super::Model::with_protocol(
            &format!("http://{source_address}/v1"),
            "test-model".into(),
            "low".into(),
            Some("test-provider-key".into()),
            super::super::Protocol::ChatCompletions,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut trace = crate::trace::Trace::create(&directory.path().join("trace.jsonl")).unwrap();
        let error = model
            .complete(
                &[json!({"role":"user","content":"hello"})],
                &[],
                64,
                1,
                &mut trace,
                &mut |_| {},
            )
            .await
            .err()
            .unwrap();
        let provider = error.downcast_ref::<super::super::HttpError>().unwrap();
        assert_eq!(provider.status, reqwest::StatusCode::FOUND);
        let source_request = source_server.join().unwrap();
        assert!(source_request.starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(
            source_request
                .to_ascii_lowercase()
                .contains("authorization: bearer test-provider-key")
        );
        assert!(target_server.join().unwrap().is_none());
    }

    #[test]
    fn provider_timings_normalize_native_local_rates_and_nanosecond_eval_durations() {
        let llamacpp = normalize_provider_metrics(&json!({
            "timings":{
                "predicted_n":12,
                "predicted_ms":300.0,
                "predicted_per_second":40.0
            }
        }));
        assert_eq!(llamacpp["tokens_per_second"], 40.0);
        assert_eq!(llamacpp["eval_tokens"], 12);
        assert_eq!(llamacpp["eval_duration_ms"], 300.0);

        let ollama = normalize_provider_metrics(&json!({
            "eval_count":6,
            "eval_duration":300_000_000_u64
        }));
        assert_eq!(ollama["eval_tokens"], 6);
        assert_eq!(ollama["eval_duration_ms"], 300.0);
        let mut turn = super::super::Turn::default();
        turn.accept(json!({
            "usage":{"prompt_tokens":9,"completion_tokens":6,"total_tokens":15},
            "provider_metrics":ollama,
            "choices":[]
        }))
        .unwrap();
        turn.finalize_metrics(super::super::Protocol::ChatCompletions, None, 0);
        assert_eq!(turn.metrics.generation_tokens_per_second, Some(20.0));
        assert_eq!(
            turn.metrics.generation_speed_source,
            Some(super::super::GenerationSpeedSource::ProviderEvalTiming)
        );
    }

    #[test]
    fn chat_responses_and_anthropic_keep_native_timing_on_the_normalized_turn() {
        let mut chat = StreamMapper::new(super::super::Protocol::ChatCompletions);
        let mapped = chat
            .map(json!({
                "choices":[{"delta":{"content":"hello"}}],
                "timings":{"predicted_n":5,"predicted_ms":250.0,"predicted_per_second":20.0}
            }))
            .unwrap();
        assert!(mapped.generation_delta);
        assert_eq!(
            mapped.chunks[0]["provider_metrics"]["tokens_per_second"],
            20.0
        );

        let mut responses = StreamMapper::new(super::super::Protocol::OpenAiResponses);
        let mapped = responses
            .map(json!({
                "type":"response.completed",
                "response":{
                    "model":"model",
                    "usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10},
                    "timings":{"predicted_n":3,"predicted_ms":150.0,"predicted_per_second":20.0},
                    "output":[]
                }
            }))
            .unwrap();
        assert!(!mapped.generation_delta);
        let mut turn = super::super::Turn::default();
        for chunk in mapped.chunks {
            turn.accept(chunk).unwrap();
        }
        turn.finalize_metrics(super::super::Protocol::OpenAiResponses, None, 0);
        assert_eq!(turn.metrics.context_tokens, Some(10));
        assert_eq!(turn.metrics.generation_tokens_per_second, Some(20.0));
        assert_eq!(
            turn.metrics.generation_speed_source,
            Some(super::super::GenerationSpeedSource::ProviderNative)
        );

        let mut anthropic = StreamMapper::new(super::super::Protocol::AnthropicMessages);
        let mapped = anthropic
            .map(json!({
                "type":"message_start",
                "message":{
                    "model":"model",
                    "usage":{"input_tokens":11,"output_tokens":1,"cache_read_input_tokens":5,"cache_creation_input_tokens":4},
                    "timings":{"predicted_n":4,"predicted_ms":200.0,"predicted_per_second":20.0}
                }
            }))
            .unwrap();
        let mut turn = super::super::Turn::default();
        for chunk in mapped.chunks {
            turn.accept(chunk).unwrap();
        }
        turn.accept(json!({
            "usage":{"completion_tokens":4,"total_tokens":15},
            "choices":[]
        }))
        .unwrap();
        turn.finalize_metrics(super::super::Protocol::AnthropicMessages, None, 0);
        assert_eq!(turn.metrics.input_tokens, Some(20));
        assert_eq!(turn.metrics.context_tokens, Some(24));
        assert_eq!(turn.metrics.generation_tokens_per_second, Some(20.0));
    }

    #[tokio::test]
    async fn responses_http_stream_attaches_bounded_route_scoped_continuation_state() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stream_body = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"content_index\":0,\"delta\":\"ready\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"native-model\",\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2,\"total_tokens\":5},\"output\":[{\"type\":\"reasoning\",\"encrypted_content\":\"sealed\"},{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ready\"}]}]}}\n\n"
        );
        let stream_body = stream_body.to_owned();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut required = None;
            loop {
                let size = stream.read(&mut buffer).unwrap();
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..size]);
                if required.is_none()
                    && let Some(headers_end) =
                        request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&request[..headers_end]);
                    let body_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or_default();
                    required = Some(headers_end + 4 + body_length);
                }
                if required.is_some_and(|required| request.len() >= required) {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                stream_body.len(),
                stream_body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });

        let model = super::super::Model::with_protocol(
            &format!("http://{address}/v1"),
            "native-model".into(),
            "medium".into(),
            None,
            super::super::Protocol::OpenAiResponses,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut trace = crate::trace::Trace::create(&directory.path().join("trace.jsonl")).unwrap();
        let turn = model
            .complete(
                &[json!({"role":"user","content":"inspect"})],
                &[],
                64,
                1,
                &mut trace,
                &mut |_| {},
            )
            .await
            .unwrap();
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/responses HTTP/1.1"));
        assert!(request.contains("\"max_output_tokens\":64"));
        assert_eq!(turn.text, "ready");
        assert_eq!(turn.metrics.context_tokens, Some(5));
        assert_eq!(turn.metrics.generation_tokens_per_second, None);
        let rows = crate::trace::read(&directory.path().join("trace.jsonl")).unwrap();
        let persisted = rows
            .iter()
            .find(|row| row["event"] == "turn_metrics")
            .and_then(|row| {
                crate::trace::turn_metrics(row, super::super::Protocol::OpenAiResponses)
            })
            .unwrap();
        assert_eq!(persisted.context_tokens, Some(5));
        assert_eq!(persisted.generation_tokens_per_second, None);
        let assistant = turn.assistant();
        assert_eq!(assistant["_provider_state"]["protocol"], "openai_responses");
        assert_eq!(
            assistant["_provider_state"]["endpoint"],
            model.endpoint.as_str()
        );
        let resumed = request_payload(
            model.protocol,
            model.endpoint.as_str(),
            &model.name,
            &model.effort,
            &[assistant],
            &[],
            64,
        )
        .unwrap();
        assert_eq!(
            resumed["input"],
            json!([
                {"type":"reasoning","encrypted_content":"sealed"},
                {"type":"message","content":[{"type":"output_text","text":"ready"}]}
            ])
        );
    }
}
