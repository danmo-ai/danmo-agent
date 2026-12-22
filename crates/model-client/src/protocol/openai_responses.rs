use std::collections::{BTreeMap, HashMap};

use reqwest::{header::HeaderMap, Method};
use serde_json::{json, Map, Value};

use crate::{
    dialect::{DialectSpec, ReasoningDialect},
    error::{Error, Result},
    event::ChatEvent,
    prepare::PreparedChat,
    protocol::{merge_url, ProtocolCodec, RequestSpec, StreamDecoder},
    request::{
        ContentPart, ImageSource, Message, NativeRequest, ReasoningConfig, Role, ToolChoice,
    },
    resolver::ResolvedModel,
    response::{
        ChatResponse, Finish, FinishReason, ToolCallDelta, ToolCallFinished, ToolCallStarted,
    },
    usage::{self, Usage},
};

use super::openai_chat::{check_soft_error, parse_finish_reason, parse_tool_call, reasoning_text};

const PROTOCOL: &str = "openai_responses";

pub struct Codec;

impl ProtocolCodec for Codec {
    fn encode_request(&self, prepared: &PreparedChat, stream: bool) -> Result<RequestSpec> {
        let resolved = &prepared.resolved;
        let request = &prepared.request;
        let mut body = Map::new();
        let instructions = request
            .messages
            .iter()
            .filter(|message| matches!(message.role, Role::System | Role::Developer))
            .map(Message::text_content)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !instructions.is_empty() {
            body.insert("instructions".into(), json!(instructions));
        }

        let mut input = vec![];
        for message in &request.messages {
            encode_message(message, &resolved.dialect_spec, &mut input);
        }
        body.insert("input".into(), Value::Array(input));
        if !request.tools.is_empty() {
            body.insert(
                "tools".into(),
                Value::Array(
                    request
                        .tools
                        .iter()
                        .map(|tool| {
                            let mut value = Map::new();
                            value.insert("type".into(), json!("function"));
                            value.insert("name".into(), json!(tool.name));
                            if let Some(description) = &tool.description {
                                value.insert("description".into(), json!(description));
                            }
                            value.insert("parameters".into(), tool.parameters.clone());
                            Value::Object(value)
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
        if let Some(provider) = &resolved.metadata.model.provider {
            body.extend(provider.body.clone());
        }
        if let Some(value) = request.temperature.and_then(serde_json::Number::from_f64) {
            body.insert("temperature".into(), Value::Number(value));
        }
        if let Some(value) = request.top_p.and_then(serde_json::Number::from_f64) {
            body.insert("top_p".into(), Value::Number(value));
        }
        body.extend(request.extensions.clone());
        body.insert("model".into(), json!(resolved.upstream_model_id));
        if stream {
            body.insert("stream".into(), json!(true));
        }
        body.insert("store".into(), json!(false));
        if let Some(max_tokens) = prepared.max_output_tokens.value().copied() {
            body.insert("max_output_tokens".into(), json!(max_tokens));
        }
        apply_reasoning(
            &mut body,
            &resolved.dialect_spec,
            prepared.reasoning.effective.as_ref(),
        );
        body.extend(resolved.dialect_spec.request.fixed_body.clone());
        request_spec(resolved, Value::Object(body))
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
        request_spec(resolved, Value::Object(body))
    }

    fn decode_response(&self, resolved: &ResolvedModel, body: Value) -> Result<ChatResponse> {
        check_soft_error(&resolved.dialect_spec, &body)?;
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut reasoning_signature = None;
        let mut redacted_reasoning = None;
        let mut tool_calls = vec![];
        if let Some(output) = body.get("output").and_then(Value::as_array) {
            for item in output {
                match item.get("type").and_then(Value::as_str) {
                    Some("message") => {
                        if let Some(parts) = item.get("content").and_then(Value::as_array) {
                            for part in parts {
                                if part.get("type").and_then(Value::as_str) == Some("output_text") {
                                    content.push_str(
                                        part.get("text").and_then(Value::as_str).unwrap_or(""),
                                    );
                                }
                            }
                        }
                        if reasoning.is_empty() {
                            reasoning = reasoning_text(
                                item.get("reasoning_content").unwrap_or(&Value::Null),
                            );
                        }
                    }
                    Some("reasoning") => {
                        for field in ["summary", "content", "reasoning_content"] {
                            if let Some(value) = item.get(field) {
                                reasoning.push_str(&reasoning_text(value));
                            }
                        }
                        if reasoning_signature.is_none() {
                            reasoning_signature = item
                                .get("signature")
                                .or_else(|| item.get("reasoning_signature"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                        }
                        if redacted_reasoning.is_none() {
                            redacted_reasoning = item
                                .get("redacted_reasoning")
                                .or_else(|| item.get("redacted"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                        }
                    }
                    Some("function_call") => tool_calls.push(parse_tool_call(item)?),
                    _ => {}
                }
            }
        }
        let finish_reason = response_finish_reason(&body, !tool_calls.is_empty());
        Ok(ChatResponse {
            id: body.get("id").and_then(Value::as_str).map(str::to_string),
            model: body
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            content,
            reasoning,
            reasoning_signature,
            redacted_reasoning,
            tool_calls,
            usage: usage::responses(&body),
            finish_reason: Some(finish_reason),
            effective: None,
            raw: body,
        })
    }

    fn stream_decoder(&self, resolved: &ResolvedModel) -> Box<dyn StreamDecoder> {
        Box::new(ResponsesStreamDecoder {
            dialect: resolved.dialect_spec.clone(),
            started: false,
            saw_any: false,
            finished: false,
            tools: BTreeMap::new(),
            item_indices: HashMap::new(),
            usage: None,
            usage_emitted: false,
        })
    }
}

fn request_spec(resolved: &ResolvedModel, body: Value) -> Result<RequestSpec> {
    Ok(RequestSpec {
        method: Method::POST,
        url: merge_url(
            &resolved.endpoint.base_url,
            resolved.endpoint.path.as_deref().unwrap_or("/responses"),
        )?,
        headers: HeaderMap::new(),
        body,
    })
}

fn responses_message_content(message: &Message) -> Value {
    let has_images = message
        .content
        .iter()
        .any(|part| matches!(part, ContentPart::Image { .. }));
    if !has_images {
        return Value::String(message.text_content());
    }
    let parts = message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Image { image } => {
                Some(json!({ "type": "input_image", "image_url": image_url(image) }))
            }
            ContentPart::Text { .. } => None,
        })
        .collect::<Vec<_>>();
    if parts.is_empty() {
        Value::String(message.text_content())
    } else {
        Value::Array(parts)
    }
}

fn encode_message(message: &Message, _dialect: &DialectSpec, input: &mut Vec<Value>) {
    match message.role {
        Role::System | Role::Developer => {}
        Role::User => {
            let mut item = json!({
                "type": "message",
                "role": "user",
                "content": responses_message_content(message),
            });
            if let Some(name) = &message.name {
                item.as_object_mut()
                    .expect("message object")
                    .insert("name".into(), json!(name));
            }
            input.push(item);
        }
        Role::Assistant => {
            if message.tool_calls.is_empty() {
                input.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": responses_message_content(message),
                }));
            } else {
                let text = message.text_content();
                if !text.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": text,
                    }));
                }
                for call in &message.tool_calls {
                    let arguments = crate::protocol::compact_json_string(&call.arguments);
                    input.push(json!({ "type": "function_call", "call_id": call.id, "name": call.name, "arguments": arguments }));
                }
            }
        }
        Role::Tool => {
            let has_images = message
                .content
                .iter()
                .any(|part| matches!(part, ContentPart::Image { .. }));
            let output = if has_images {
                let mut parts = vec![];
                let text = message.text_content();
                if !text.is_empty() {
                    parts.push(json!({ "type": "input_text", "text": text }));
                }
                for part in &message.content {
                    if let ContentPart::Image { image } = part {
                        parts.push(json!({
                            "type": "input_image",
                            "image_url": { "url": image_url(image) },
                        }));
                    }
                }
                if parts.is_empty() {
                    Value::String(text)
                } else {
                    Value::Array(parts)
                }
            } else {
                Value::String(message.text_content())
            };
            input.push(json!({
                "type": "function_call_output",
                "call_id": message.tool_call_id.clone().unwrap_or_default(),
                "output": output,
            }));
        }
    }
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
        ToolChoice::Named(name) => json!({ "type": "function", "name": name }),
    }
}

fn apply_reasoning(
    body: &mut Map<String, Value>,
    dialect: &DialectSpec,
    reasoning: Option<&ReasoningConfig>,
) {
    match &dialect.request.reasoning {
        ReasoningDialect::Disabled => {
            body.remove("reasoning");
        }
        ReasoningDialect::ProtocolDefault | ReasoningDialect::EffortOnly { .. } => {
            let Some(config) = reasoning else {
                return;
            };
            let mut value = body
                .remove("reasoning")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            if config.enabled == Some(false) {
                value.insert("effort".into(), json!("none"));
            } else {
                if let Some(effort) = config.effort {
                    value.insert("effort".into(), json!(effort.as_str()));
                }
                if config.enabled == Some(true) {
                    value.entry("summary").or_insert_with(|| json!("auto"));
                }
            }
            body.insert("reasoning".into(), Value::Object(value));
        }
        _ => {}
    }
}
fn response_finish_reason(response: &Value, has_tools: bool) -> FinishReason {
    match response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed")
    {
        "completed" if has_tools => FinishReason::ToolCalls,
        "completed" => FinishReason::Stop,
        "incomplete" => {
            let reason = response
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
                .unwrap_or("incomplete");
            parse_finish_reason(reason)
        }
        "failed" | "cancelled" => FinishReason::Error,
        other => FinishReason::Other(other.into()),
    }
}

#[derive(Debug, Default)]
struct StreamTool {
    id: String,
    name: String,
    arguments: String,
    started: bool,
    finished: bool,
}

struct ResponsesStreamDecoder {
    dialect: DialectSpec,
    started: bool,
    saw_any: bool,
    finished: bool,
    tools: BTreeMap<u32, StreamTool>,
    item_indices: HashMap<String, u32>,
    usage: Option<Usage>,
    usage_emitted: bool,
}

impl ResponsesStreamDecoder {
    fn start(&mut self, response: &Value, events: &mut Vec<ChatEvent>) {
        if self.started {
            return;
        }
        self.started = true;
        events.push(ChatEvent::Started {
            id: response
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string),
            model: response
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }

    fn next_index(&self) -> u32 {
        self.tools
            .keys()
            .next_back()
            .copied()
            .map_or(0, |index| index.saturating_add(1))
    }

    fn index_for(&mut self, value: &Value, item: Option<&Value>) -> u32 {
        if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
            return index as u32;
        }
        if let Some(id) = value
            .get("item_id")
            .and_then(Value::as_str)
            .and_then(|id| self.item_indices.get(id))
        {
            return *id;
        }
        if let Some(item) = item {
            for field in ["id", "call_id"] {
                if let Some(index) = item
                    .get(field)
                    .and_then(Value::as_str)
                    .and_then(|id| self.item_indices.get(id))
                {
                    return *index;
                }
            }
        }
        self.next_index()
    }

    fn remember_item_ids(&mut self, index: u32, item: &Value) {
        for field in ["id", "call_id"] {
            if let Some(id) = item.get(field).and_then(Value::as_str) {
                self.item_indices.insert(id.into(), index);
            }
        }
    }

    fn start_tool(&mut self, index: u32, item: &Value, events: &mut Vec<ChatEvent>) {
        self.remember_item_ids(index, item);
        let id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let tool = self.tools.entry(index).or_default();
        if !id.is_empty() {
            tool.id = id.into();
        }
        if !name.is_empty() {
            tool.name = name.into();
        }
        if !tool.started {
            tool.started = true;
            events.push(ChatEvent::ToolCallStarted(ToolCallStarted {
                index,
                id: tool.id.clone(),
                name: tool.name.clone(),
            }));
        }
        if let Some(arguments) = item
            .get("arguments")
            .and_then(Value::as_str)
            .filter(|arguments| !arguments.is_empty())
        {
            if tool.arguments.is_empty() {
                tool.arguments.push_str(arguments);
                events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                    index,
                    arguments: arguments.into(),
                }));
            }
        }
    }

    fn finish_tool(&mut self, index: u32, events: &mut Vec<ChatEvent>) {
        let Some(tool) = self.tools.get_mut(&index) else {
            return;
        };
        if tool.finished {
            return;
        }
        tool.finished = true;
        if !tool.started {
            tool.started = true;
            events.push(ChatEvent::ToolCallStarted(ToolCallStarted {
                index,
                id: tool.id.clone(),
                name: tool.name.clone(),
            }));
        }
        events.push(ChatEvent::ToolCallFinished(ToolCallFinished {
            index,
            id: tool.id.clone(),
            name: tool.name.clone(),
            raw_arguments: tool.arguments.clone(),
        }));
    }

    fn absorb_final_tools(&mut self, response: &Value, events: &mut Vec<ChatEvent>) {
        let Some(output) = response.get("output").and_then(Value::as_array) else {
            return;
        };
        for (position, item) in output.iter().enumerate() {
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                continue;
            }
            let index = item
                .get("output_index")
                .and_then(Value::as_u64)
                .unwrap_or(position as u64) as u32;
            let index = if self.tools.contains_key(&index) {
                index
            } else {
                self.index_for(item, Some(item))
                    .max(index.min(self.next_index()))
            };
            self.start_tool(index, item, events);
            if let Some(arguments) = item
                .get("arguments")
                .and_then(Value::as_str)
                .filter(|arguments| !arguments.is_empty())
            {
                let tool = self.tools.entry(index).or_default();
                if tool.arguments.is_empty() {
                    tool.arguments = arguments.into();
                    events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                        index,
                        arguments: arguments.into(),
                    }));
                } else if tool.arguments != arguments {
                    tool.arguments = arguments.into();
                }
            }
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

    fn finalize(&mut self, reason: FinishReason, events: &mut Vec<ChatEvent>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let indices = self.tools.keys().copied().collect::<Vec<_>>();
        for index in indices {
            self.finish_tool(index, events);
        }
        self.emit_usage(events);
        events.push(ChatEvent::Finished(Finish {
            reason,
            usage: self.usage.clone(),
        }));
    }
}

impl StreamDecoder for ResponsesStreamDecoder {
    fn event(&mut self, event: Option<&str>, data: &str) -> Result<Vec<ChatEvent>> {
        if self.finished || data.trim().is_empty() {
            return Ok(vec![]);
        }
        if data.trim() == "[DONE]" {
            let mut events = vec![];
            if self.saw_any {
                let reason = if self.tools.is_empty() {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolCalls
                };
                self.finalize(reason, &mut events);
            }
            return Ok(events);
        }
        let value: Value = serde_json::from_str(data).map_err(|error| {
            Error::Stream(format!("invalid OpenAI responses SSE JSON: {error}"))
        })?;
        check_soft_error(&self.dialect, &value)?;
        let kind = event
            .or_else(|| value.get("type").and_then(Value::as_str))
            .unwrap_or("");
        let response = value.get("response").unwrap_or(&value);
        let mut events = vec![];
        self.saw_any = true;
        self.start(response, &mut events);
        if let Some(usage) = usage::responses(response) {
            self.usage = Some(usage);
        }

        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    events.push(ChatEvent::TextDelta(delta.into()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    events.push(ChatEvent::ReasoningDelta(delta.into()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = value.get("item").filter(|item| {
                    item.get("type").and_then(Value::as_str) == Some("function_call")
                }) {
                    let index = self.index_for(&value, Some(item));
                    self.start_tool(index, item, &mut events);
                }
            }
            "response.function_call_arguments.delta" => {
                let index = self.index_for(&value, None);
                let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
                let tool = self.tools.entry(index).or_default();
                if !tool.started {
                    tool.started = true;
                    events.push(ChatEvent::ToolCallStarted(ToolCallStarted {
                        index,
                        id: tool.id.clone(),
                        name: tool.name.clone(),
                    }));
                }
                if !delta.is_empty() {
                    tool.arguments.push_str(delta);
                    events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                        index,
                        arguments: delta.into(),
                    }));
                }
            }
            "response.function_call_arguments.done" => {
                let index = self.index_for(&value, None);
                if let Some(arguments) = value.get("arguments").and_then(Value::as_str) {
                    let tool = self.tools.entry(index).or_default();
                    if tool.arguments.is_empty() && !arguments.is_empty() {
                        tool.arguments = arguments.into();
                        events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                            index,
                            arguments: arguments.into(),
                        }));
                    } else if !arguments.is_empty() {
                        tool.arguments = arguments.into();
                    }
                }
                self.finish_tool(index, &mut events);
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item").filter(|item| {
                    item.get("type").and_then(Value::as_str) == Some("function_call")
                }) {
                    let index = self.index_for(&value, Some(item));
                    self.start_tool(index, item, &mut events);
                    if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                        let tool = self.tools.entry(index).or_default();
                        if tool.arguments.is_empty() && !arguments.is_empty() {
                            tool.arguments = arguments.into();
                            events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                                index,
                                arguments: arguments.into(),
                            }));
                        } else if !arguments.is_empty() {
                            tool.arguments = arguments.into();
                        }
                    }
                    self.finish_tool(index, &mut events);
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                self.absorb_final_tools(response, &mut events);
                if let Some(usage) = usage::responses(response) {
                    self.usage = Some(usage);
                }
                let reason = response_finish_reason(response, !self.tools.is_empty());
                self.finalize(reason, &mut events);
            }
            "response.error" => self.finalize(FinishReason::Error, &mut events),
            _ => {}
        }
        self.emit_usage(&mut events);
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<ChatEvent>> {
        let mut events = vec![];
        if self.saw_any && !self.finished {
            let reason = if self.tools.is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            };
            self.finalize(reason, &mut events);
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dialect::ReasoningDialect, protocol::Protocol};

    #[test]
    fn function_call_stream_has_one_complete_lifecycle() {
        let dialect = DialectSpec::new(
            Protocol::OpenAiResponses,
            "test",
            ReasoningDialect::ProtocolDefault,
        );
        let mut decoder = ResponsesStreamDecoder {
            dialect,
            started: false,
            saw_any: false,
            finished: false,
            tools: BTreeMap::new(),
            item_indices: HashMap::new(),
            usage: None,
            usage_emitted: false,
        };
        let added = r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"item_1","type":"function_call","call_id":"call_1","name":"weather","arguments":""}}"#;
        let delta = r#"{"type":"response.function_call_arguments.delta","item_id":"item_1","delta":"{\"city\":\"Paris\"}"}"#;
        let completed =
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#;
        decoder.event(None, added).unwrap();
        decoder.event(None, delta).unwrap();
        let events = decoder.event(None, completed).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ChatEvent::ToolCallFinished(_)))
                .count(),
            1
        );
        assert!(matches!(
            events.last(),
            Some(ChatEvent::Finished(Finish {
                reason: FinishReason::ToolCalls,
                ..
            }))
        ));
        assert!(decoder.finish().unwrap().is_empty());
    }
}
