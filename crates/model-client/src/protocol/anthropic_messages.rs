use std::collections::BTreeMap;

use reqwest::{
    header::{HeaderMap, HeaderValue},
    Method,
};
use serde_json::{json, Map, Value};

use super::openai_chat::parse_tool_arguments;
use crate::{
    dialect::{AnthropicEffortLocation, ReasoningDialect, SoftErrorRule},
    error::{Error, Result},
    event::ChatEvent,
    prepare::PreparedChat,
    protocol::{merge_url, ProtocolCodec, RequestSpec, StreamDecoder},
    request::{ContentPart, ImageSource, Message, NativeRequest, Role, ToolCall, ToolChoice},
    resolver::ResolvedModel,
    response::{
        ChatResponse, Finish, FinishReason, ToolCallDelta, ToolCallFinished, ToolCallStarted,
    },
    usage::{self, Usage},
};

const DEFAULT_MAX_TOKENS: u64 = 4096;
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub struct Codec;

impl ProtocolCodec for Codec {
    fn encode_request(&self, prepared: &PreparedChat, stream: bool) -> Result<RequestSpec> {
        let resolved = &prepared.resolved;
        let request = &prepared.request;
        let mut body = resolved
            .metadata
            .model
            .provider
            .as_ref()
            .map(|provider| provider.body.clone())
            .unwrap_or_default();
        body.extend(request.extensions.clone());
        body.insert(
            "model".into(),
            Value::String(resolved.upstream_model_id.clone()),
        );
        if stream {
            body.insert("stream".into(), Value::Bool(true));
        }
        let max_tokens = prepared
            .max_output_tokens
            .value()
            .copied()
            .or_else(|| body.get("max_tokens").and_then(Value::as_u64))
            .unwrap_or(DEFAULT_MAX_TOKENS);
        body.insert("max_tokens".into(), Value::from(max_tokens));

        let system_parts = request
            .messages
            .iter()
            .filter(|message| matches!(message.role, Role::System | Role::Developer))
            .map(Message::text_content)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>();
        if !system_parts.is_empty() {
            let blocks = system_parts
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    let mut block = json!({"type": "text", "text": text});
                    if index + 1 == system_parts.len() {
                        block
                            .as_object_mut()
                            .expect("system block")
                            .insert("cache_control".into(), json!({"type": "ephemeral"}));
                    }
                    block
                })
                .collect::<Vec<_>>();
            body.insert("system".into(), Value::Array(blocks));
        }

        let replay_reasoning = resolved.dialect_spec.replay.reasoning;
        let messages = request
            .messages
            .iter()
            .filter(|message| !matches!(message.role, Role::System | Role::Developer))
            .map(|message| encode_message(message, replay_reasoning))
            .collect::<Vec<_>>();
        body.insert("messages".into(), Value::Array(messages));

        if !request.tools.is_empty() {
            let mut tools = request
                .tools
                .iter()
                .map(|tool| {
                    let mut value = Map::new();
                    value.insert("name".into(), Value::String(tool.name.clone()));
                    if let Some(description) = &tool.description {
                        value.insert("description".into(), Value::String(description.clone()));
                    }
                    value.insert("input_schema".into(), tool.parameters.clone());
                    Value::Object(value)
                })
                .collect::<Vec<_>>();
            if let Some(last) = tools.last_mut().and_then(Value::as_object_mut) {
                last.insert("cache_control".into(), json!({"type": "ephemeral"}));
            }
            body.insert("tools".into(), Value::Array(tools));
        }
        if let Some(choice) = &request.tool_choice {
            let value = match choice {
                ToolChoice::Auto => json!({"type": "auto"}),
                ToolChoice::None => json!({"type": "none"}),
                ToolChoice::Required => json!({"type": "any"}),
                ToolChoice::Named(name) => json!({"type": "tool", "name": name}),
            };
            body.insert("tool_choice".into(), value);
        }

        insert_optional(
            &mut body,
            "temperature",
            request.temperature.map(Value::from),
        );
        insert_optional(&mut body, "top_p", request.top_p.map(Value::from));
        if let Some(stop) = &request.stop {
            body.insert(
                "stop_sequences".into(),
                Value::Array(stop.iter().cloned().map(Value::String).collect()),
            );
        }

        apply_reasoning(resolved, prepared.reasoning.effective.as_ref(), &mut body);
        for (key, value) in &resolved.dialect_spec.request.fixed_body {
            body.insert(key.clone(), value.clone());
        }
        if thinking_is_enabled(body.get("thinking")) {
            body.remove("temperature");
            body.remove("top_p");
        }

        request_spec(resolved, Value::Object(body), stream)
    }

    fn encode_native(
        &self,
        resolved: &ResolvedModel,
        request: &NativeRequest,
        stream: bool,
    ) -> Result<RequestSpec> {
        let mut body = request.body.as_object().cloned().ok_or_else(|| {
            Error::decode(
                "anthropic_messages",
                "native request body must be a JSON object",
            )
        })?;
        body.insert(
            "model".into(),
            Value::String(resolved.upstream_model_id.clone()),
        );
        if stream {
            body.insert("stream".into(), Value::Bool(true));
        }
        for (key, value) in &resolved.dialect_spec.request.fixed_body {
            body.insert(key.clone(), value.clone());
        }
        request_spec(resolved, Value::Object(body), stream)
    }

    fn decode_response(&self, resolved: &ResolvedModel, body: Value) -> Result<ChatResponse> {
        check_soft_error(resolved.dialect_spec.response.soft_error, &body)?;
        let mut response = ChatResponse {
            id: body.get("id").and_then(Value::as_str).map(str::to_string),
            model: body
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            usage: usage::anthropic(&body),
            raw: body.clone(),
            ..ChatResponse::default()
        };
        if let Some(content) = body.get("content").and_then(Value::as_array) {
            for block in content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            response.content.push_str(text);
                        }
                    }
                    Some("thinking") => {
                        if let Some(thinking) = block.get("thinking").and_then(Value::as_str) {
                            response.reasoning.push_str(thinking);
                        }
                        if let Some(signature) = block.get("signature").and_then(Value::as_str) {
                            response.reasoning_signature = Some(signature.to_string());
                        }
                    }
                    Some("redacted_thinking") => {
                        if let Some(data) = block.get("data").and_then(Value::as_str) {
                            response
                                .redacted_reasoning
                                .get_or_insert_with(String::new)
                                .push_str(data);
                        }
                    }
                    Some("tool_use") => {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        response
                            .tool_calls
                            .push(tool_call_from_value(id, name, input)?);
                    }
                    _ => {}
                }
            }
        }
        response.finish_reason = body
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(finish_reason);
        Ok(response)
    }

    fn stream_decoder(&self, resolved: &ResolvedModel) -> Box<dyn StreamDecoder> {
        Box::new(AnthropicStreamDecoder {
            soft_error: resolved.dialect_spec.response.soft_error,
            started: false,
            finished: false,
            blocks: BTreeMap::new(),
            usage: None,
        })
    }
}

fn request_spec(resolved: &ResolvedModel, body: Value, _stream: bool) -> Result<RequestSpec> {
    let url = merge_url(
        &resolved.endpoint.base_url,
        resolved.endpoint.path.as_deref().unwrap_or("/messages"),
    )?;
    let mut headers = HeaderMap::new();
    headers.insert(
        "anthropic-version",
        HeaderValue::from_static(ANTHROPIC_VERSION),
    );
    Ok(RequestSpec {
        method: Method::POST,
        url,
        headers,
        body,
    })
}

fn encode_message_content(message: &Message) -> Value {
    let text = message.text_content();
    let images = message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Image { image } => Some(image),
            ContentPart::Text { .. } => None,
        })
        .collect::<Vec<_>>();
    if images.is_empty() {
        return Value::String(text);
    }
    let mut blocks = vec![];
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for image in images {
        blocks.push(match image {
            ImageSource::Base64 { media_type, data } => json!({
                "type": "image",
                "source": {"type": "base64", "media_type": media_type, "data": data},
            }),
            ImageSource::Url { url } => json!({
                "type": "image",
                "source": {"type": "url", "url": url},
            }),
        });
    }
    if blocks.is_empty() {
        Value::String(text)
    } else {
        Value::Array(blocks)
    }
}

fn encode_message(message: &Message, replay_reasoning: bool) -> Value {
    let role = if message.role == Role::Assistant {
        "assistant"
    } else {
        "user"
    };
    if message.role == Role::Tool {
        let tool_use_id = message
            .tool_call_id
            .clone()
            .or_else(|| message.name.clone())
            .unwrap_or_default();
        return json!({
            "role": role,
            "content": [{
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": encode_message_content(message),
            }],
        });
    }
    let mut content = Vec::new();
    if replay_reasoning && message.role == Role::Assistant && !message.tool_calls.is_empty() {
        if let Some(reasoning) = &message.reasoning {
            if let (Some(text), Some(signature)) = (&reasoning.text, &reasoning.signature) {
                content.push(json!({
                    "type": "thinking",
                    "thinking": text,
                    "signature": signature,
                }));
            }
            if let Some(data) = &reasoning.redacted {
                content.push(json!({"type": "redacted_thinking", "data": data}));
            }
        }
    }
    if message.role == Role::Assistant && !message.tool_calls.is_empty() {
        let text = message.text_content();
        if !text.is_empty() {
            content.push(json!({"type": "text", "text": text}));
        }
        for call in &message.tool_calls {
            content.push(json!({
                "type": "tool_use",
                "id": call.id,
                "name": call.name,
                "input": call.arguments,
            }));
        }
        return json!({"role": role, "content": content});
    }
    json!({"role": role, "content": encode_message_content(message)})
}

fn insert_optional(body: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        body.insert(key.into(), value);
    }
}

fn apply_reasoning(
    resolved: &ResolvedModel,
    reasoning: Option<&crate::request::ReasoningConfig>,
    body: &mut Map<String, Value>,
) {
    if matches!(
        &resolved.dialect_spec.request.reasoning,
        ReasoningDialect::Disabled
    ) {
        body.remove("thinking");
        body.remove("effort");
        if let Some(output) = body.get_mut("output_config").and_then(Value::as_object_mut) {
            output.remove("effort");
        }
        return;
    }
    let Some(reasoning) = reasoning else {
        return;
    };
    let location = match &resolved.dialect_spec.request.reasoning {
        ReasoningDialect::AnthropicAdaptive { effort_location } => Some(*effort_location),
        ReasoningDialect::ProtocolDefault => Some(AnthropicEffortLocation::TopLevel),
        _ => Some(AnthropicEffortLocation::TopLevel),
    };
    let enabled = reasoning.enabled == Some(true);
    if !enabled {
        body.insert("thinking".into(), json!({"type": "disabled"}));
        body.remove("effort");
        if let Some(output) = body.get_mut("output_config").and_then(Value::as_object_mut) {
            output.remove("effort");
        }
        return;
    }

    let budget = reasoning.budget_tokens;
    if let Some(budget) = budget {
        body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": budget}),
        );
        let max_tokens = body
            .get("max_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_TOKENS);
        if max_tokens <= budget {
            body.insert(
                "max_tokens".into(),
                Value::from(budget.saturating_add(4096)),
            );
        }
    } else {
        body.insert("thinking".into(), json!({"type": "adaptive"}));
    }
    if let (Some(effort), Some(location)) = (reasoning.effort, location) {
        match location {
            AnthropicEffortLocation::TopLevel => {
                body.insert("effort".into(), Value::String(effort.as_str().into()));
            }
            AnthropicEffortLocation::OutputConfig => {
                let output = body.entry("output_config").or_insert_with(|| json!({}));
                if !output.is_object() {
                    *output = json!({});
                }
                output
                    .as_object_mut()
                    .expect("output_config was made an object")
                    .insert("effort".into(), Value::String(effort.as_str().into()));
            }
        }
    }
}

fn thinking_is_enabled(value: Option<&Value>) -> bool {
    matches!(
        value
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str),
        Some("adaptive" | "enabled")
    )
}

fn tool_call_from_value(id: &str, name: &str, input: Value) -> Result<ToolCall> {
    let raw = match input {
        Value::String(raw) => raw,
        object @ Value::Object(_) => object.to_string(),
        other => {
            return Err(Error::ToolArguments {
                message: format!(
                    "tool {name} arguments must be a JSON object or string, got {other}"
                ),
                raw: other.to_string(),
            });
        }
    };
    let (arguments, repaired_from) = parse_tool_arguments(&raw)?;
    Ok(ToolCall {
        id: id.into(),
        name: name.into(),
        raw_arguments: raw,
        arguments,
        repaired_from,
    })
}

fn finish_reason(reason: &str) -> FinishReason {
    match reason {
        "end_turn" | "stop_sequence" => FinishReason::Stop,
        "max_tokens" => FinishReason::Length,
        "tool_use" => FinishReason::ToolCalls,
        "refusal" => FinishReason::ContentFilter,
        "pause_turn" => FinishReason::Incomplete,
        other => FinishReason::Other(other.into()),
    }
}

fn check_soft_error(rule: SoftErrorRule, body: &Value) -> Result<()> {
    if rule != SoftErrorRule::MiniMaxBaseResp {
        return Ok(());
    }
    let base = body.get("base_resp").or_else(|| body.get("baseResp"));
    let Some(base) = base else {
        return Ok(());
    };
    let code = base
        .get("status_code")
        .or_else(|| base.get("statusCode"))
        .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
        .unwrap_or(0);
    if code == 0 {
        return Ok(());
    }
    let message = base
        .get("status_msg")
        .or_else(|| base.get("statusMsg"))
        .and_then(Value::as_str)
        .unwrap_or("unknown provider error")
        .to_string();
    Err(Error::SoftError {
        message,
        body: Box::new(body.clone()),
    })
}

enum BlockState {
    Other,
    Tool {
        id: String,
        name: String,
        raw: String,
        input: Option<Value>,
        saw_delta: bool,
    },
}

struct AnthropicStreamDecoder {
    soft_error: SoftErrorRule,
    started: bool,
    finished: bool,
    blocks: BTreeMap<u32, BlockState>,
    usage: Option<Usage>,
}

impl AnthropicStreamDecoder {
    fn merge_usage(&mut self, value: &Value) -> Option<Usage> {
        value.get("usage")?;
        usage::merge_anthropic(&mut self.usage, value);
        self.usage.clone()
    }

    fn flush_tools(&mut self, events: &mut Vec<ChatEvent>) {
        let indices = self
            .blocks
            .iter()
            .filter_map(|(index, block)| matches!(block, BlockState::Tool { .. }).then_some(*index))
            .collect::<Vec<_>>();
        for index in indices {
            let Some(BlockState::Tool {
                id,
                name,
                mut raw,
                input,
                saw_delta,
            }) = self.blocks.remove(&index)
            else {
                continue;
            };
            if !saw_delta {
                if let Some(input) = input {
                    raw = input.to_string();
                }
            }
            if raw.is_empty() {
                raw = "{}".into();
            }
            events.push(ChatEvent::ToolCallFinished(ToolCallFinished {
                index,
                id,
                name,
                raw_arguments: raw,
            }));
        }
    }

    fn finish_with(&mut self, reason: FinishReason, events: &mut Vec<ChatEvent>) {
        self.flush_tools(events);
        if !self.finished {
            self.finished = true;
            events.push(ChatEvent::Finished(Finish {
                reason,
                usage: self.usage.clone(),
            }));
        }
    }
}

impl StreamDecoder for AnthropicStreamDecoder {
    fn event(&mut self, _event: Option<&str>, data: &str) -> Result<Vec<ChatEvent>> {
        if self.finished || data.trim().is_empty() {
            return Ok(Vec::new());
        }
        if data.trim() == "[DONE]" {
            let mut events = Vec::new();
            self.finish_with(FinishReason::Stop, &mut events);
            return Ok(events);
        }
        let body: Value = serde_json::from_str(data)
            .map_err(|error| Error::decode("anthropic_messages", error))?;
        check_soft_error(self.soft_error, &body)?;
        let mut events = Vec::new();
        match body.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                let message = body.get("message").unwrap_or(&body);
                if !self.started {
                    self.started = true;
                    events.push(ChatEvent::Started {
                        id: message
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        model: message
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
                if let Some(usage) = self.merge_usage(message) {
                    events.push(ChatEvent::Usage(usage));
                }
            }
            Some("content_block_start") => {
                let index = body
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(u32::MAX as u64) as u32;
                let block = body
                    .get("content_block")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        self.blocks.insert(
                            index,
                            BlockState::Tool {
                                id: id.clone(),
                                name: name.clone(),
                                raw: String::new(),
                                input: block.get("input").cloned(),
                                saw_delta: false,
                            },
                        );
                        events.push(ChatEvent::ToolCallStarted(ToolCallStarted {
                            index,
                            id,
                            name,
                        }));
                    }
                    Some("text") => {
                        self.blocks.insert(index, BlockState::Other);
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            events.push(ChatEvent::TextDelta(text.into()));
                        }
                    }
                    Some("thinking") => {
                        self.blocks.insert(index, BlockState::Other);
                        if let Some(text) = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            events.push(ChatEvent::ReasoningDelta(text.into()));
                        }
                        if let Some(signature) = block.get("signature").and_then(Value::as_str) {
                            events.push(ChatEvent::ReasoningSignature(signature.into()));
                        }
                    }
                    Some("redacted_thinking") => {
                        self.blocks.insert(index, BlockState::Other);
                        if let Some(data) = block.get("data").and_then(Value::as_str) {
                            events.push(ChatEvent::RedactedReasoning(data.into()));
                        }
                    }
                    _ => {
                        self.blocks.insert(index, BlockState::Other);
                    }
                }
            }
            Some("content_block_delta") => {
                let index = body
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(u32::MAX as u64) as u32;
                let delta = body.get("delta").cloned().unwrap_or_else(|| json!({}));
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            events.push(ChatEvent::TextDelta(text.into()));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                            events.push(ChatEvent::ReasoningDelta(text.into()));
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(signature) = delta.get("signature").and_then(Value::as_str) {
                            events.push(ChatEvent::ReasoningSignature(signature.into()));
                        }
                    }
                    Some("redacted_thinking_delta") => {
                        if let Some(data) = delta.get("data").and_then(Value::as_str) {
                            events.push(ChatEvent::RedactedReasoning(data.into()));
                        }
                    }
                    Some("input_json_delta") => {
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(BlockState::Tool { raw, saw_delta, .. }) =
                            self.blocks.get_mut(&index)
                        {
                            raw.push_str(partial);
                            *saw_delta = true;
                            events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                                index,
                                arguments: partial.into(),
                            }));
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                let index = body
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(u32::MAX as u64) as u32;
                if matches!(self.blocks.get(&index), Some(BlockState::Tool { .. })) {
                    let mut finished = Vec::new();
                    if let Some(BlockState::Tool {
                        id,
                        name,
                        mut raw,
                        input,
                        saw_delta,
                    }) = self.blocks.remove(&index)
                    {
                        if !saw_delta {
                            if let Some(input) = input {
                                raw = input.to_string();
                            }
                        }
                        if raw.is_empty() {
                            raw = "{}".into();
                        }
                        finished.push(ChatEvent::ToolCallFinished(ToolCallFinished {
                            index,
                            id,
                            name,
                            raw_arguments: raw,
                        }));
                    }
                    events.extend(finished);
                } else {
                    self.blocks.remove(&index);
                }
            }
            Some("message_delta") => {
                if let Some(usage) = self.merge_usage(&body) {
                    events.push(ChatEvent::Usage(usage));
                }
                if let Some(reason) = body.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish_with(finish_reason(reason), &mut events);
                }
            }
            Some("message_stop") => self.finish_with(FinishReason::Stop, &mut events),
            Some("error") => {
                let message = body
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error");
                return Err(Error::Stream(message.into()));
            }
            _ => {}
        }
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<ChatEvent>> {
        let mut events = Vec::new();
        self.finish_with(FinishReason::Stop, &mut events);
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safely_parses_and_repairs_tool_json() {
        let raw = "{\"query\":\"rust\",}";
        let (value, repaired) = parse_tool_arguments(raw).unwrap();
        assert_eq!(value, json!({"query": "rust"}));
        assert_eq!(repaired.as_deref(), Some(raw));
        let (value, repaired) = parse_tool_arguments("{\"ok\":true}").unwrap();
        assert_eq!(value, json!({"ok": true}));
        assert_eq!(repaired, None);
        assert!(parse_tool_arguments("{\"query\":\"rust").is_err());
        assert!(parse_tool_arguments("not json").is_err());
    }

    #[test]
    fn replays_signed_and_redacted_thinking() {
        let mut message = Message::assistant("answer");
        message.reasoning = Some(crate::request::ReasoningReplay {
            text: Some("consider".into()),
            signature: Some("signed".into()),
            redacted: Some("opaque".into()),
        });
        message
            .tool_calls
            .push(ToolCall::new("call-1", "write", json!({"path": "a"})));
        let encoded = encode_message(&message, true);
        assert_eq!(
            encoded["content"][0],
            json!({"type": "thinking", "thinking": "consider", "signature": "signed"})
        );
        assert_eq!(
            encoded["content"][1],
            json!({"type": "redacted_thinking", "data": "opaque"})
        );
        assert_eq!(
            encoded["content"][2],
            json!({"type": "text", "text": "answer"})
        );
        assert_eq!(encoded["content"][3]["type"], json!("tool_use"));
    }

    #[test]
    fn stream_merges_usage_and_finishes_once() {
        let mut decoder = AnthropicStreamDecoder {
            soft_error: SoftErrorRule::None,
            started: false,
            finished: false,
            blocks: BTreeMap::new(),
            usage: None,
        };
        let events = decoder.event(None, r#"{"type":"message_start","message":{"id":"m","model":"claude","usage":{"input_tokens":3}}}"#).unwrap();
        assert!(matches!(events.first(), Some(ChatEvent::Started { .. })));
        let events = decoder.event(None, r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#).unwrap();
        assert!(events
            .iter()
            .any(|event| matches!(event, ChatEvent::Finished(_))));
        assert!(decoder.finish().unwrap().is_empty());
        let usage = decoder.usage.unwrap();
        assert_eq!(usage.input_tokens, 3);
        assert_eq!(usage.output_tokens, 2);
    }
}
