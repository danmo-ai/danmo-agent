use std::collections::BTreeMap;

use reqwest::{header::HeaderMap, Method};
use serde_json::{json, Map, Value};

use crate::{
    dialect::{DialectSpec, MaxTokensField, ReasoningDialect, SoftErrorRule, ThinkingStyle},
    error::{Error, Result},
    event::ChatEvent,
    prepare::PreparedChat,
    protocol::{merge_url, ProtocolCodec, RequestSpec, StreamDecoder},
    request::{
        ChatRequest, ContentPart, ImageSource, Message, NativeRequest, ReasoningConfig, Role,
        ToolCall, ToolChoice,
    },
    resolver::ResolvedModel,
    response::{
        ChatResponse, Finish, FinishReason, ToolCallDelta, ToolCallFinished, ToolCallStarted,
    },
    usage::{self, Usage},
};

const PROTOCOL: &str = "openai_chat";

pub struct Codec;

impl ProtocolCodec for Codec {
    fn encode_request(&self, prepared: &PreparedChat, stream: bool) -> Result<RequestSpec> {
        let resolved = &prepared.resolved;
        let request = &prepared.request;
        let mut body = Map::new();
        body.insert(
            "messages".into(),
            Value::Array(encode_messages(request, &resolved.dialect_spec)),
        );
        if !request.tools.is_empty() {
            body.insert(
                "tools".into(),
                Value::Array(
                    request
                        .tools
                        .iter()
                        .map(|tool| {
                            let mut function = Map::new();
                            function.insert("name".into(), json!(tool.name));
                            if let Some(description) = &tool.description {
                                function.insert("description".into(), json!(description));
                            }
                            function.insert("parameters".into(), tool.parameters.clone());
                            json!({ "type": "function", "function": Value::Object(function) })
                        })
                        .collect(),
                ),
            );
        }
        if let Some(choice) = &request.tool_choice {
            body.insert("tool_choice".into(), encode_tool_choice(choice));
        } else if !request.tools.is_empty() {
            body.insert("tool_choice".into(), json!("auto"));
        }
        insert_number(&mut body, "temperature", request.temperature);
        insert_number(&mut body, "top_p", request.top_p);
        insert_number(&mut body, "frequency_penalty", request.frequency_penalty);
        insert_number(&mut body, "presence_penalty", request.presence_penalty);
        if let Some(stop) = &request.stop {
            body.insert("stop".into(), json!(stop));
        }
        if let Some(provider) = &resolved.metadata.model.provider {
            body.extend(provider.body.clone());
        }
        body.extend(request.extensions.clone());

        body.insert("model".into(), json!(resolved.upstream_model_id));
        if stream {
            body.insert("stream".into(), json!(true));
        }
        if let Some(max_tokens) = prepared.max_output_tokens.value().copied() {
            let field = match resolved
                .dialect_spec
                .request
                .max_tokens_field
                .unwrap_or(MaxTokensField::MaxCompletionTokens)
            {
                MaxTokensField::MaxTokens => "max_tokens",
                MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
            };
            body.insert(field.into(), json!(max_tokens));
        }
        apply_reasoning(
            &mut body,
            &resolved.dialect_spec,
            prepared.reasoning.effective.as_ref(),
        );
        if stream && resolved.dialect_spec.stream.include_usage {
            let options = body.entry("stream_options").or_insert_with(|| json!({}));
            if !options.is_object() {
                *options = json!({});
            }
            options
                .as_object_mut()
                .expect("object inserted above")
                .insert("include_usage".into(), json!(true));
        }
        body.extend(resolved.dialect_spec.request.fixed_body.clone());
        request_spec(resolved, Value::Object(body), "/chat/completions")
    }

    fn encode_native(
        &self,
        resolved: &ResolvedModel,
        request: &NativeRequest,
        stream: bool,
    ) -> Result<RequestSpec> {
        let mut body =
            request.body.as_object().cloned().ok_or_else(|| {
                Error::decode(PROTOCOL, "native request body must be a JSON object")
            })?;
        body.insert("model".into(), json!(resolved.upstream_model_id));
        if stream {
            body.insert("stream".into(), json!(true));
        }
        request_spec(resolved, Value::Object(body), "/chat/completions")
    }

    fn decode_response(&self, resolved: &ResolvedModel, body: Value) -> Result<ChatResponse> {
        check_soft_error(&resolved.dialect_spec, &body)?;
        let choice = body
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .ok_or_else(|| Error::decode(PROTOCOL, "response has no first choice"))?;
        let message = choice.get("message").unwrap_or(choice);
        let mut content = text_content(message.get("content"));
        let mut reasoning = reasoning_content(
            message,
            resolved.dialect_spec.response.reasoning_field.as_deref(),
        );
        if resolved.dialect_spec.response.parse_think_tags {
            let (plain, thought) = split_think_tags(&content);
            content = plain;
            if !thought.is_empty() {
                if !reasoning.is_empty() && !thought.is_empty() {
                    reasoning.push_str(&thought);
                } else {
                    reasoning = thought;
                }
            }
        }
        let tool_calls = match message.get("tool_calls").and_then(Value::as_array) {
            Some(calls) => calls
                .iter()
                .map(parse_tool_call)
                .collect::<Result<Vec<_>>>()?,
            None => vec![],
        };
        if !tool_calls.is_empty() {
            content.clear();
        }
        Ok(ChatResponse {
            id: body.get("id").and_then(Value::as_str).map(str::to_string),
            model: body
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            content,
            reasoning,
            reasoning_signature: message
                .get("reasoning_signature")
                .or_else(|| message.get("signature"))
                .and_then(Value::as_str)
                .map(str::to_string),
            redacted_reasoning: message
                .get("redacted_reasoning")
                .and_then(Value::as_str)
                .map(str::to_string),
            tool_calls,
            usage: usage::chat(&body),
            finish_reason: choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .map(parse_finish_reason),
            effective: None,
            raw: body,
        })
    }

    fn stream_decoder(&self, resolved: &ResolvedModel) -> Box<dyn StreamDecoder> {
        Box::new(ChatStreamDecoder {
            dialect: resolved.dialect_spec.clone(),
            started: false,
            saw_any: false,
            finished: false,
            tools: BTreeMap::new(),
            pending_finish: None,
            usage: None,
            usage_emitted: false,
            think: ThinkParser::default(),
        })
    }
}

fn request_spec(resolved: &ResolvedModel, body: Value, default_path: &str) -> Result<RequestSpec> {
    Ok(RequestSpec {
        method: Method::POST,
        url: merge_url(
            &resolved.endpoint.base_url,
            resolved.endpoint.path.as_deref().unwrap_or(default_path),
        )?,
        headers: HeaderMap::new(),
        body,
    })
}

fn insert_number(body: &mut Map<String, Value>, field: &str, value: Option<f64>) {
    if let Some(value) = value {
        if let Some(value) = serde_json::Number::from_f64(value) {
            body.insert(field.into(), Value::Number(value));
        }
    }
}

fn encode_messages(request: &ChatRequest, dialect: &DialectSpec) -> Vec<Value> {
    let mut output = Vec::new();
    let mut deferred_images = Vec::new();
    for message in &request.messages {
        // Tool results answering one assistant tool_calls message must stay
        // contiguous. Image-bearing tool results are split into a text tool
        // message followed by a user image message, so emit those image
        // messages only after the whole run of tool messages.
        if message.role != Role::Tool {
            output.append(&mut deferred_images);
        }
        let has_images = message
            .content
            .iter()
            .any(|part| matches!(part, ContentPart::Image { .. }));
        if message.role == Role::Tool && has_images {
            let mut text_message = message.clone();
            text_message
                .content
                .retain(|part| matches!(part, ContentPart::Text { .. }));
            output.push(encode_message(&text_message, dialect));
            let mut label = String::from("[Image output of tool");
            if let Some(name) = &message.name {
                if !name.is_empty() {
                    label.push(' ');
                    label.push_str(name);
                }
            }
            label.push(']');
            let mut image_parts = vec![ContentPart::Text { text: label }];
            image_parts.extend(
                message
                    .content
                    .iter()
                    .filter(|part| matches!(part, ContentPart::Image { .. }))
                    .cloned(),
            );
            let image_message = Message::new(Role::User, image_parts);
            deferred_images.push(encode_message(&image_message, dialect));
        } else {
            output.push(encode_message(message, dialect));
        }
    }
    output.append(&mut deferred_images);
    output
}

fn encode_message(message: &Message, dialect: &DialectSpec) -> Value {
    let role = match message.role {
        Role::System => "system",
        Role::Developer => "developer",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut output = Map::new();
    output.insert("role".into(), json!(role));
    let has_images = message
        .content
        .iter()
        .any(|part| matches!(part, ContentPart::Image { .. }));
    if has_images {
        output.insert(
            "content".into(),
            Value::Array(
                message
                    .content
                    .iter()
                    .map(|part| match part {
                        ContentPart::Text { text } => json!({ "type": "text", "text": text }),
                        ContentPart::Image { image } => {
                            json!({ "type": "image_url", "image_url": { "url": image_url(image) } })
                        }
                    })
                    .collect(),
            ),
        );
    } else {
        output.insert("content".into(), json!(message.text_content()));
    }
    if !message.tool_calls.is_empty() {
        output.insert("tool_calls".into(), Value::Array(message.tool_calls.iter().map(|call| {
            let arguments = crate::protocol::compact_json_string(&call.arguments);
            json!({ "id": call.id, "type": "function", "function": { "name": call.name, "arguments": arguments } })
        }).collect()));
    }
    if let Some(id) = &message.tool_call_id {
        output.insert("tool_call_id".into(), json!(id));
    }
    if let Some(name) = &message.name {
        output.insert("name".into(), json!(name));
    }
    if message.role == Role::Assistant
        && !message.tool_calls.is_empty()
        && !has_images
        && message.text_content().is_empty()
    {
        output.remove("content");
    }
    if dialect.replay.reasoning {
        if let Some(reasoning) = &message.reasoning {
            if let Some(text) = &reasoning.text {
                output.insert("reasoning_content".into(), json!(text));
            }
            if let Some(signature) = &reasoning.signature {
                output.insert("reasoning_signature".into(), json!(signature));
            }
            if let Some(redacted) = &reasoning.redacted {
                output.insert("redacted_reasoning".into(), json!(redacted));
            }
        }
    }
    Value::Object(output)
}

fn image_url(image: &ImageSource) -> String {
    match image {
        ImageSource::Url { url } => url.clone(),
        ImageSource::Base64 { media_type, data } => format!("data:{media_type};base64,{data}"),
    }
}

fn encode_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Named(name) => json!({ "type": "function", "function": { "name": name } }),
    }
}

fn apply_reasoning(
    body: &mut Map<String, Value>,
    dialect: &DialectSpec,
    reasoning: Option<&ReasoningConfig>,
) {
    match &dialect.request.reasoning {
        ReasoningDialect::Disabled => {
            for field in [
                "reasoning_effort",
                "thinking",
                "enable_thinking",
                "thinking_budget",
                "thinking_strategy",
            ] {
                body.remove(field);
            }
        }
        ReasoningDialect::ProtocolDefault | ReasoningDialect::EffortOnly { .. } => {
            let Some(config) = reasoning else {
                return;
            };
            if config.enabled == Some(false) {
                body.remove("reasoning_effort");
            } else if let Some(effort) = config.effort {
                body.insert("reasoning_effort".into(), json!(effort.as_str()));
            }
        }
        ReasoningDialect::Thinking {
            style,
            keep_all,
            clear_thinking,
            budget_field,
            ..
        } => {
            let Some(config) = reasoning else {
                return;
            };
            let enabled = config.enabled == Some(true);
            let kind = if !enabled {
                "disabled"
            } else if *style == ThinkingStyle::AdaptiveDisabled {
                "adaptive"
            } else {
                "enabled"
            };
            let mut thinking = json!({ "type": kind });
            if *keep_all && enabled {
                thinking
                    .as_object_mut()
                    .expect("thinking object")
                    .insert("keep".into(), json!("all"));
            }
            body.insert("thinking".into(), thinking);
            if *clear_thinking && enabled {
                body.insert("clear_thinking".into(), json!(false));
            } else if *clear_thinking {
                body.remove("clear_thinking");
            }
            if enabled {
                if let Some(effort) = config.effort {
                    body.insert("reasoning_effort".into(), json!(effort.as_str()));
                }
                if let (Some(field), Some(budget)) = (budget_field, config.budget_tokens) {
                    body.insert((*field).into(), json!(budget));
                }
            } else {
                body.remove("reasoning_effort");
                if let Some(field) = budget_field {
                    body.remove(*field);
                }
            }
        }
        ReasoningDialect::EnableThinking {
            budget_field,
            thinking_strategy,
        } => {
            let Some(config) = reasoning else {
                return;
            };
            let enabled = config.enabled == Some(true);
            body.insert("enable_thinking".into(), json!(enabled));
            if *thinking_strategy {
                body.insert(
                    "thinking_strategy".into(),
                    json!(if enabled { "enabled" } else { "disabled" }),
                );
            }
            if enabled {
                if let (Some(field), Some(budget)) = (budget_field, config.budget_tokens) {
                    body.insert((*field).into(), json!(budget));
                }
            } else if let Some(field) = budget_field {
                body.remove(*field);
            }
        }
        ReasoningDialect::AnthropicAdaptive { .. } => {}
    }
}
pub(crate) fn check_soft_error(dialect: &DialectSpec, body: &Value) -> Result<()> {
    if dialect.response.soft_error != SoftErrorRule::MiniMaxBaseResp {
        return Ok(());
    }
    let code = body
        .pointer("/base_resp/status_code")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if code == 0 {
        return Ok(());
    }
    let message = body
        .pointer("/base_resp/status_msg")
        .or_else(|| body.pointer("/base_resp/status_message"))
        .and_then(Value::as_str)
        .unwrap_or("unknown provider error")
        .to_string();
    Err(Error::SoftError {
        message,
        body: Box::new(body.clone()),
    })
}

fn text_content(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| {
                if let Some(text) = part.as_str() {
                    text.to_string()
                } else {
                    part.get("text")
                        .or_else(|| part.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                }
            })
            .collect(),
        _ => String::new(),
    }
}

fn reasoning_content(message: &Value, field: Option<&str>) -> String {
    if let Some(field) = field {
        return message.get(field).map(reasoning_text).unwrap_or_default();
    }
    for field in ["reasoning_content", "reasoning", "reasoning_details"] {
        if let Some(value) = message.get(field) {
            let text = reasoning_text(value);
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

pub(crate) fn reasoning_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(reasoning_text).collect(),
        Value::Object(object) => {
            for field in ["text", "content", "summary", "reasoning"] {
                if let Some(value) = object.get(field) {
                    let text = reasoning_text(value);
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub(crate) fn parse_tool_call(value: &Value) -> Result<ToolCall> {
    let function = value.get("function").unwrap_or(value);
    let id = value
        .get("call_id")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let arguments = function.get("arguments").unwrap_or(&Value::Null);
    let raw = match arguments {
        Value::String(raw) => raw.clone(),
        Value::Object(_) => arguments.to_string(),
        other => {
            return Err(Error::ToolArguments {
                message: format!(
                    "tool {name} arguments must be a JSON object or string, got {other}"
                ),
                raw: other.to_string(),
            })
        }
    };
    let (arguments, repaired_from) = parse_tool_arguments(&raw)?;
    Ok(ToolCall {
        id,
        name,
        arguments,
        raw_arguments: raw,
        repaired_from,
    })
}

pub(crate) fn parse_tool_arguments(raw: &str) -> Result<(Value, Option<String>)> {
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        if value.is_object() {
            return Ok((value, None));
        }
        return Err(Error::ToolArguments {
            message: "tool arguments must decode to a JSON object".into(),
            raw: raw.into(),
        });
    }
    let controlled = escape_raw_controls(raw);
    let without_trailing = remove_trailing_commas(&controlled);
    if let Ok(value) = serde_json::from_str::<Value>(&without_trailing) {
        if value.is_object() {
            return Ok((value, Some(raw.into())));
        }
    }
    let mut nodes = 16_384usize;
    let mut candidate = Vec::with_capacity(without_trailing.len() + 16);
    if let Some(value) = repair_quotes(
        without_trailing.as_bytes(),
        0,
        false,
        &mut candidate,
        &mut nodes,
    ) {
        return Ok((value, Some(raw.into())));
    }
    Err(Error::ToolArguments {
        message: "tool arguments are not a complete JSON object and could not be safely repaired"
            .into(),
        raw: raw.into(),
    })
}

fn escape_raw_controls(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    for character in input.chars() {
        if in_string && !escaped && character <= '\u{1f}' {
            match character {
                '\n' => output.push_str("\\n"),
                '\r' => output.push_str("\\r"),
                '\t' => output.push_str("\\t"),
                '\u{08}' => output.push_str("\\b"),
                '\u{0c}' => output.push_str("\\f"),
                other => output.push_str(&format!("\\u{:04x}", other as u32)),
            }
            continue;
        }
        output.push(character);
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
        } else if character == '"' {
            in_string = true;
        }
    }
    output
}

fn remove_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in chars.iter().copied().enumerate() {
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                output.push(character);
            }
            ',' => {
                let next = chars[index + 1..]
                    .iter()
                    .find(|character| !character.is_whitespace());
                if !matches!(next, Some('}' | ']')) {
                    output.push(character);
                }
            }
            _ => output.push(character),
        }
    }
    output
}

// Backtrack only over quote classification. No delimiters or closing quotes are
// synthesized, so truncated JSON can never be "repaired" into a valid value.
fn repair_quotes(
    input: &[u8],
    mut position: usize,
    mut in_string: bool,
    output: &mut Vec<u8>,
    nodes: &mut usize,
) -> Option<Value> {
    if *nodes == 0 {
        return None;
    }
    *nodes -= 1;
    while position < input.len() {
        if !in_string {
            let relative = input[position..].iter().position(|byte| *byte == b'"');
            let Some(relative) = relative else {
                output.extend_from_slice(&input[position..]);
                return parse_repaired_object(output);
            };
            let end = position + relative + 1;
            output.extend_from_slice(&input[position..end]);
            position = end;
            in_string = true;
            continue;
        }

        let mut cursor = position;
        let mut quote = None;
        while cursor < input.len() {
            match input[cursor] {
                b'\\' => {
                    cursor = cursor.saturating_add(2);
                }
                b'"' => {
                    quote = Some(cursor);
                    break;
                }
                _ => cursor += 1,
            }
        }
        let quote = quote?;
        output.extend_from_slice(&input[position..quote]);
        let next = input[quote + 1..]
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace());
        let close_first = matches!(next, Some(b',' | b'}' | b']' | b':'));
        let branches = if close_first {
            [true, false]
        } else {
            [false, true]
        };
        for close in branches {
            let checkpoint = output.len();
            if close {
                output.push(b'"');
                if let Some(value) = repair_quotes(input, quote + 1, false, output, nodes) {
                    return Some(value);
                }
            } else {
                output.extend_from_slice(b"\\\"");
                if let Some(value) = repair_quotes(input, quote + 1, true, output, nodes) {
                    return Some(value);
                }
            }
            output.truncate(checkpoint);
        }
        return None;
    }
    if in_string {
        None
    } else {
        parse_repaired_object(output)
    }
}

fn parse_repaired_object(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(Value::is_object)
}

pub(crate) fn parse_finish_reason(reason: &str) -> FinishReason {
    match reason {
        "stop" | "completed" | "end_turn" => FinishReason::Stop,
        "length" | "max_tokens" | "max_output_tokens" => FinishReason::Length,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        "incomplete" => FinishReason::Incomplete,
        "error" | "failed" => FinishReason::Error,
        other => FinishReason::Other(other.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThinkKind {
    Text,
    Reasoning,
}

#[derive(Debug, Default)]
struct ThinkParser {
    in_think: bool,
    pending: String,
}

impl ThinkParser {
    fn push(&mut self, input: &str) -> Vec<(ThinkKind, String)> {
        if input.is_empty() {
            return vec![];
        }
        self.pending.push_str(input);
        let mut events = vec![];
        loop {
            let tag = if self.in_think { "</think>" } else { "<think>" };
            let kind = if self.in_think {
                ThinkKind::Reasoning
            } else {
                ThinkKind::Text
            };
            if let Some(index) = self.pending.find(tag) {
                if index > 0 {
                    events.push((kind, self.pending[..index].to_string()));
                }
                self.pending.drain(..index + tag.len());
                self.in_think = !self.in_think;
                continue;
            }
            let keep = partial_tag_suffix(&self.pending, tag);
            let end = self.pending.len() - keep;
            if end > 0 {
                let text = self.pending[..end].to_string();
                self.pending.drain(..end);
                events.push((kind, text));
            }
            break;
        }
        events
    }

    fn finish(&mut self) -> Vec<(ThinkKind, String)> {
        if self.pending.is_empty() {
            return vec![];
        }
        let kind = if self.in_think {
            ThinkKind::Reasoning
        } else {
            ThinkKind::Text
        };
        vec![(kind, std::mem::take(&mut self.pending))]
    }
}

fn partial_tag_suffix(text: &str, tag: &str) -> usize {
    let max = text.len().min(tag.len() - 1);
    (1..=max)
        .rev()
        .find(|length| text.as_bytes().ends_with(&tag.as_bytes()[..*length]))
        .unwrap_or(0)
}

fn split_think_tags(input: &str) -> (String, String) {
    let mut parser = ThinkParser::default();
    let mut content = String::new();
    let mut reasoning = String::new();
    for (kind, text) in parser.push(input).into_iter().chain(parser.finish()) {
        match kind {
            ThinkKind::Text => content.push_str(&text),
            ThinkKind::Reasoning => reasoning.push_str(&text),
        }
    }
    (content, reasoning)
}

#[derive(Debug, Default)]
struct StreamTool {
    id: String,
    name: String,
    arguments: String,
    started: bool,
    finished: bool,
}

struct ChatStreamDecoder {
    dialect: DialectSpec,
    started: bool,
    saw_any: bool,
    finished: bool,
    tools: BTreeMap<u32, StreamTool>,
    pending_finish: Option<FinishReason>,
    usage: Option<Usage>,
    usage_emitted: bool,
    think: ThinkParser,
}

impl ChatStreamDecoder {
    fn start(&mut self, value: &Value, events: &mut Vec<ChatEvent>) {
        if self.started {
            return;
        }
        self.started = true;
        events.push(ChatEvent::Started {
            id: value.get("id").and_then(Value::as_str).map(str::to_string),
            model: value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }

    fn finish_tools(&mut self, events: &mut Vec<ChatEvent>) {
        for (index, tool) in std::mem::take(&mut self.tools) {
            if tool.finished {
                continue;
            }
            if !tool.started {
                events.push(ChatEvent::ToolCallStarted(ToolCallStarted {
                    index,
                    id: tool.id.clone(),
                    name: tool.name.clone(),
                }));
            }
            events.push(ChatEvent::ToolCallFinished(ToolCallFinished {
                index,
                id: tool.id,
                name: tool.name,
                raw_arguments: tool.arguments,
            }));
        }
    }

    fn emit_usage(&mut self, events: &mut Vec<ChatEvent>) {
        if !self.usage_emitted {
            if let Some(usage) = self.usage.clone() {
                events.push(ChatEvent::Usage(usage));
                self.usage_emitted = true;
            }
        }
    }

    fn finalize(&mut self, events: &mut Vec<ChatEvent>) {
        if self.finished {
            return;
        }
        for (kind, text) in self.think.finish() {
            events.push(match kind {
                ThinkKind::Text => ChatEvent::TextDelta(text),
                ThinkKind::Reasoning => ChatEvent::ReasoningDelta(text),
            });
        }
        self.finish_tools(events);
        self.emit_usage(events);
        if self.saw_any {
            self.finished = true;
            events.push(ChatEvent::Finished(Finish {
                reason: self.pending_finish.take().unwrap_or(FinishReason::Stop),
                usage: self.usage.clone(),
            }));
        }
    }
}

impl StreamDecoder for ChatStreamDecoder {
    fn event(&mut self, _event: Option<&str>, data: &str) -> Result<Vec<ChatEvent>> {
        if self.finished || data.trim().is_empty() {
            return Ok(vec![]);
        }
        if data.trim() == "[DONE]" {
            let mut events = vec![];
            self.finalize(&mut events);
            return Ok(events);
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| Error::Stream(format!("invalid OpenAI chat SSE JSON: {error}")))?;
        check_soft_error(&self.dialect, &value)?;
        let mut events = vec![];
        self.saw_any = true;
        self.start(&value, &mut events);
        if let Some(usage) = usage::chat(&value) {
            self.usage = Some(usage);
        }

        let choice = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first());
        let delta = choice.and_then(|choice| choice.get("delta"));
        if let Some(delta) = delta {
            if let Some(content) = delta.get("content").and_then(Value::as_str) {
                if self.dialect.response.parse_think_tags {
                    for (kind, text) in self.think.push(content) {
                        events.push(match kind {
                            ThinkKind::Text => ChatEvent::TextDelta(text),
                            ThinkKind::Reasoning => ChatEvent::ReasoningDelta(text),
                        });
                    }
                } else if !content.is_empty() {
                    events.push(ChatEvent::TextDelta(content.into()));
                }
            }
            let reasoning =
                reasoning_content(delta, self.dialect.response.reasoning_field.as_deref());
            if !reasoning.is_empty() {
                events.push(ChatEvent::ReasoningDelta(reasoning));
            }
            if let Some(signature) = delta
                .get("reasoning_signature")
                .or_else(|| delta.get("signature"))
                .and_then(Value::as_str)
            {
                events.push(ChatEvent::ReasoningSignature(signature.into()));
            }
            if let Some(redacted) = delta.get("redacted_reasoning").and_then(Value::as_str) {
                events.push(ChatEvent::RedactedReasoning(redacted.into()));
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (position, call) in calls.iter().enumerate() {
                    let index = call
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or(position as u64) as u32;
                    let function = call.get("function").unwrap_or(call);
                    let id = call.get("id").and_then(Value::as_str);
                    let name = function.get("name").and_then(Value::as_str);
                    let tool = self.tools.entry(index).or_default();
                    if let Some(id) = id {
                        tool.id = id.into();
                    }
                    if let Some(name) = name {
                        tool.name = name.into();
                    }
                    if !tool.started && (id.is_some() || name.is_some()) {
                        tool.started = true;
                        events.push(ChatEvent::ToolCallStarted(ToolCallStarted {
                            index,
                            id: tool.id.clone(),
                            name: tool.name.clone(),
                        }));
                    }
                    if let Some(arguments) = function.get("arguments") {
                        let arguments = match arguments {
                            Value::String(value) => value.clone(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        };
                        if !arguments.is_empty() {
                            tool.arguments.push_str(&arguments);
                            events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                                index,
                                arguments,
                            }));
                        }
                    }
                }
            }
        }
        if let Some(reason) = choice
            .and_then(|choice| choice.get("finish_reason"))
            .and_then(Value::as_str)
        {
            self.pending_finish = Some(parse_finish_reason(reason));
            self.finish_tools(&mut events);
        }
        self.emit_usage(&mut events);
        if self.pending_finish.is_some()
            && (self.usage_emitted || !self.dialect.stream.include_usage)
        {
            self.finalize(&mut events);
        }
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<ChatEvent>> {
        let mut events = vec![];
        self.finalize(&mut events);
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_only_complete_json_objects() {
        let raw = "{\"text\":\"He said \"hello\" to me\",\"n\":1,}";
        let (value, repaired) = parse_tool_arguments(raw).unwrap();
        assert_eq!(value["text"], "He said \"hello\" to me");
        assert_eq!(value["n"], 1);
        assert_eq!(repaired.as_deref(), Some(raw));

        let raw = "{\"text\":\"first line\nsecond\tline\"}";
        let (value, _) = parse_tool_arguments(raw).unwrap();
        assert_eq!(value["text"], "first line\nsecond\tline");

        for invalid in ["null", "[]", "{\"a\":1", "{\"a\":\"unterminated}"] {
            assert!(parse_tool_arguments(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn think_tags_can_cross_sse_boundaries() {
        let mut parser = ThinkParser::default();
        assert_eq!(
            parser.push("before<th"),
            vec![(ThinkKind::Text, "before".into())]
        );
        assert_eq!(
            parser.push("ink>inside</th"),
            vec![(ThinkKind::Reasoning, "inside".into())]
        );
        assert_eq!(
            parser.push("ink>after"),
            vec![(ThinkKind::Text, "after".into())]
        );
    }
}
