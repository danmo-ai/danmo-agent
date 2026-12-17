use reqwest::{header::HeaderMap, Method};
use serde_json::{json, Map, Value};

use super::openai_chat::parse_tool_arguments;
use crate::{
    dialect::{ReasoningDialect, SoftErrorRule},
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

pub struct Codec;

impl ProtocolCodec for Codec {
    fn encode_request(&self, prepared: &PreparedChat, _stream: bool) -> Result<RequestSpec> {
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
        let system = request
            .messages
            .iter()
            .filter(|message| matches!(message.role, Role::System | Role::Developer))
            .flat_map(|message| message.content.iter())
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(json!({"text": text})),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !system.is_empty() {
            body.insert("systemInstruction".into(), json!({"parts": system}));
        }
        body.insert(
            "contents".into(),
            Value::Array(encode_contents(
                &request.messages,
                resolved.dialect_spec.replay.reasoning,
            )),
        );

        if !request.tools.is_empty() {
            body.insert("tools".into(), json!([{
                "functionDeclarations": request.tools.iter().map(|tool| {
                    let mut declaration = Map::new();
                    declaration.insert("name".into(), Value::String(tool.name.clone()));
                    if let Some(description) = &tool.description {
                        declaration.insert("description".into(), Value::String(description.clone()));
                    }
                    declaration.insert("parametersJsonSchema".into(), tool.parameters.clone());
                    Value::Object(declaration)
                }).collect::<Vec<_>>()
            }]));
        }
        if let Some(choice) = &request.tool_choice {
            let config = match choice {
                ToolChoice::Auto => json!({"mode": "AUTO"}),
                ToolChoice::None => json!({"mode": "NONE"}),
                ToolChoice::Required => json!({"mode": "ANY"}),
                ToolChoice::Named(name) => json!({"mode": "ANY", "allowedFunctionNames": [name]}),
            };
            body.insert(
                "toolConfig".into(),
                json!({"functionCallingConfig": config}),
            );
        }

        let mut generation = body
            .get("generationConfig")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(max_tokens) = prepared.max_output_tokens.value().copied() {
            generation.insert("maxOutputTokens".into(), Value::from(max_tokens));
        }
        if let Some(temperature) = request.temperature {
            generation.insert("temperature".into(), Value::from(temperature));
        }
        if let Some(top_p) = request.top_p {
            generation.insert("topP".into(), Value::from(top_p));
        }
        if let Some(stop) = &request.stop {
            generation.insert(
                "stopSequences".into(),
                Value::Array(stop.iter().cloned().map(Value::String).collect()),
            );
        }
        apply_thinking(
            resolved,
            prepared.reasoning.effective.as_ref(),
            &mut generation,
        );
        if !generation.is_empty() {
            body.insert("generationConfig".into(), Value::Object(generation));
        }

        for (key, value) in &resolved.dialect_spec.request.fixed_body {
            body.insert(key.clone(), value.clone());
        }
        request_spec(resolved, Value::Object(body), _stream)
    }

    fn encode_native(
        &self,
        resolved: &ResolvedModel,
        request: &NativeRequest,
        stream: bool,
    ) -> Result<RequestSpec> {
        let mut body =
            request.body.as_object().cloned().ok_or_else(|| {
                Error::decode("gemini", "native request body must be a JSON object")
            })?;
        for (key, value) in &resolved.dialect_spec.request.fixed_body {
            body.insert(key.clone(), value.clone());
        }
        request_spec(resolved, Value::Object(body), stream)
    }

    fn decode_response(&self, resolved: &ResolvedModel, body: Value) -> Result<ChatResponse> {
        check_soft_error(resolved.dialect_spec.response.soft_error, &body)?;
        let mut response = ChatResponse {
            id: body
                .get("responseId")
                .or_else(|| body.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string),
            model: body
                .get("modelVersion")
                .or_else(|| body.get("model"))
                .and_then(Value::as_str)
                .map(str::to_string),
            usage: usage::gemini(&body),
            raw: body.clone(),
            ..ChatResponse::default()
        };
        if let Some(candidate) = first_candidate(&body) {
            decode_candidate(candidate, &mut response)?;
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                response.finish_reason =
                    Some(finish_reason(reason, !response.tool_calls.is_empty()));
            }
        }
        Ok(response)
    }

    fn stream_decoder(&self, resolved: &ResolvedModel) -> Box<dyn StreamDecoder> {
        Box::new(GeminiStreamDecoder {
            soft_error: resolved.dialect_spec.response.soft_error,
            started: false,
            finished: false,
            next_call: 0,
            calls: Vec::new(),
            usage: None,
        })
    }
}

fn request_spec(resolved: &ResolvedModel, body: Value, stream: bool) -> Result<RequestSpec> {
    let custom_path = resolved.endpoint.path.as_deref();
    let path = custom_path.map(str::to_string).unwrap_or_else(|| {
        let model: String =
            url::form_urlencoded::byte_serialize(resolved.upstream_model_id.as_bytes()).collect();
        format!(
            "models/{model}:{}",
            if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            }
        )
    });
    let mut url = merge_url(&resolved.endpoint.base_url, &path)?;
    if stream && custom_path.is_none() {
        url.set_query(Some("alt=sse"));
    }
    Ok(RequestSpec {
        method: Method::POST,
        url,
        headers: HeaderMap::new(),
        body,
    })
}

#[derive(Default)]
struct PendingCall {
    id: String,
    name: String,
    completed: bool,
}

fn encode_contents(messages: &[Message], replay_reasoning: bool) -> Vec<Value> {
    let mut contents = Vec::new();
    let mut pending: Vec<PendingCall> = Vec::new();
    let mut call_position = 0usize;

    for message in messages {
        if matches!(message.role, Role::System | Role::Developer) {
            continue;
        }
        let role = if message.role == Role::Assistant {
            "model"
        } else {
            "user"
        };
        let mut parts = Vec::new();
        if message.role == Role::Tool {
            let requested_id = message.tool_call_id.as_deref().filter(|id| !id.is_empty());
            let requested_name = message.name.as_deref().filter(|name| !name.is_empty());
            let matched = pending.iter_mut().find(|call| {
                !call.completed
                    && match requested_id {
                        Some(id) => call.id == id,
                        None => requested_name.is_none_or(|name| call.name == name),
                    }
            });
            let id = requested_id
                .map(str::to_string)
                .or_else(|| matched.as_ref().map(|call| call.id.clone()));
            let name = requested_name
                .map(str::to_string)
                .or_else(|| matched.as_ref().map(|call| call.name.clone()))
                .or_else(|| message.tool_call_id.clone())
                .unwrap_or_default();
            if let Some(matched) = matched {
                matched.completed = true;
            }
            let text = message.text_content();
            let mut response = serde_json::from_str::<Value>(&text)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({"result": text}));
            let mut function_response = Map::new();
            function_response.insert("name".into(), Value::String(name));
            if let Some(id) = id.filter(|id| !id.is_empty()) {
                function_response.insert("id".into(), Value::String(id));
            }
            let media = encode_media_parts(&message.content);
            if !media.is_empty() {
                function_response.insert("parts".into(), Value::Array(media));
            }
            if !response.is_object() {
                response = json!({"result": response});
            }
            function_response.insert("response".into(), response);
            parts.push(json!({"functionResponse": Value::Object(function_response)}));
        } else {
            if replay_reasoning && message.role == Role::Assistant {
                if let Some(reasoning) = &message.reasoning {
                    if let Some(text) = &reasoning.text {
                        let mut part = json!({"text": text, "thought": true});
                        if let Some(signature) = &reasoning.signature {
                            part["thoughtSignature"] = Value::String(signature.clone());
                        }
                        parts.push(part);
                    }
                }
            }
            parts.extend(message.content.iter().map(encode_part));
            if message.role == Role::Assistant {
                for call in &message.tool_calls {
                    let id = if call.id.is_empty() {
                        synthetic_tool_id(call_position)
                    } else {
                        call.id.clone()
                    };
                    let mut function_call = Map::new();
                    function_call.insert("name".into(), Value::String(call.name.clone()));
                    function_call.insert("args".into(), call.arguments.clone());
                    if !id.is_empty() {
                        function_call.insert("id".into(), Value::String(id.clone()));
                    }
                    parts.push(json!({"functionCall": Value::Object(function_call)}));
                    pending.push(PendingCall {
                        id,
                        name: call.name.clone(),
                        completed: false,
                    });
                    call_position += 1;
                }
            }
        }
        contents.push(json!({"role": role, "parts": parts}));
    }
    contents
}

fn encode_part(part: &ContentPart) -> Value {
    match part {
        ContentPart::Text { text } => json!({"text": text}),
        ContentPart::Image {
            image: ImageSource::Base64 { media_type, data },
        } => json!({
            "inlineData": {"mimeType": media_type, "data": data},
        }),
        ContentPart::Image {
            image: ImageSource::Url { url },
        } => json!({
            "fileData": {"fileUri": url},
        }),
    }
}

fn encode_media_parts(parts: &[ContentPart]) -> Vec<Value> {
    parts
        .iter()
        .filter(|part| matches!(part, ContentPart::Image { .. }))
        .map(encode_part)
        .collect()
}

fn apply_thinking(
    resolved: &ResolvedModel,
    reasoning: Option<&crate::request::ReasoningConfig>,
    generation: &mut Map<String, Value>,
) {
    if matches!(
        &resolved.dialect_spec.request.reasoning,
        ReasoningDialect::Disabled
    ) {
        generation.remove("thinkingConfig");
        return;
    }
    let Some(reasoning) = reasoning else {
        return;
    };
    if reasoning.enabled.is_none()
        && reasoning.effort.is_none()
        && reasoning.budget_tokens.is_none()
    {
        return;
    }
    let thinking = generation
        .entry("thinkingConfig")
        .or_insert_with(|| json!({}));
    if !thinking.is_object() {
        *thinking = json!({});
    }
    let thinking = thinking
        .as_object_mut()
        .expect("thinkingConfig was made an object");
    if reasoning.enabled == Some(false) {
        thinking.insert("includeThoughts".into(), Value::Bool(false));
        thinking.insert("thinkingBudget".into(), Value::from(0));
        thinking.remove("thinkingLevel");
        return;
    }
    thinking.insert("includeThoughts".into(), Value::Bool(true));
    if let Some(budget) = reasoning.budget_tokens {
        thinking.insert("thinkingBudget".into(), Value::from(budget));
        thinking.remove("thinkingLevel");
    } else if let Some(effort) = reasoning.effort {
        thinking.insert(
            "thinkingLevel".into(),
            Value::String(effort.as_str().into()),
        );
        thinking.remove("thinkingBudget");
    }
}

fn synthetic_tool_id(index: usize) -> String {
    format!("call_{index}")
}

fn first_candidate(body: &Value) -> Option<&Value> {
    body.get("candidates")?.as_array()?.first()
}

fn decode_candidate(candidate: &Value, response: &mut ChatResponse) -> Result<()> {
    let Some(parts) = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
    else {
        return Ok(());
    };
    for part in parts {
        if let Some(signature) = part.get("thoughtSignature").and_then(Value::as_str) {
            response.reasoning_signature = Some(signature.into());
        }
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if part
                .get("thought")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                response.reasoning.push_str(text);
            } else {
                response.content.push_str(text);
            }
        }
        if let Some(call) = part.get("functionCall") {
            let index = response.tool_calls.len();
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| synthetic_tool_id(index));
            let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            response
                .tool_calls
                .push(tool_call_from_value(&id, name, args)?);
        }
    }
    Ok(())
}

fn tool_call_from_value(id: &str, name: &str, args: Value) -> Result<ToolCall> {
    let raw = match args {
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

fn finish_reason(reason: &str, has_tool_calls: bool) -> FinishReason {
    match reason {
        "STOP" if has_tool_calls => FinishReason::ToolCalls,
        "STOP" => FinishReason::Stop,
        "MAX_TOKENS" => FinishReason::Length,
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => {
            FinishReason::ContentFilter
        }
        "MALFORMED_FUNCTION_CALL" => FinishReason::Error,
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

struct StreamCall {
    index: u32,
    id: String,
    name: String,
    raw: String,
    delta_sent: bool,
}

struct GeminiStreamDecoder {
    soft_error: SoftErrorRule,
    started: bool,
    finished: bool,
    next_call: u32,
    calls: Vec<StreamCall>,
    usage: Option<Usage>,
}

impl GeminiStreamDecoder {
    fn flush_calls(&mut self, events: &mut Vec<ChatEvent>) {
        for call in self.calls.drain(..) {
            let raw_arguments = if call.raw.is_empty() {
                "{}".into()
            } else {
                call.raw
            };
            events.push(ChatEvent::ToolCallFinished(ToolCallFinished {
                index: call.index,
                id: call.id,
                name: call.name,
                raw_arguments,
            }));
        }
    }

    fn finish_with(&mut self, reason: FinishReason, events: &mut Vec<ChatEvent>) {
        self.flush_calls(events);
        if !self.finished {
            self.finished = true;
            events.push(ChatEvent::Finished(Finish {
                reason,
                usage: self.usage.clone(),
            }));
        }
    }

    fn decode_call(&mut self, call: &Value, events: &mut Vec<ChatEvent>) {
        let name = call
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let provider_id = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let existing =
            provider_id.and_then(|id| self.calls.iter_mut().find(|stream| stream.id == id));
        let (index, id) = if let Some(stream) = existing {
            (stream.index, stream.id.clone())
        } else {
            let index = self.next_call;
            self.next_call = self.next_call.saturating_add(1);
            let id = provider_id
                .map(str::to_string)
                .unwrap_or_else(|| synthetic_tool_id(index as usize));
            self.calls.push(StreamCall {
                index,
                id: id.clone(),
                name: name.clone(),
                raw: String::new(),
                delta_sent: false,
            });
            events.push(ChatEvent::ToolCallStarted(ToolCallStarted {
                index,
                id: id.clone(),
                name: name.clone(),
            }));
            (index, id)
        };
        let Some(args) = call.get("args") else {
            return;
        };
        let stream = self
            .calls
            .iter_mut()
            .find(|stream| stream.index == index && stream.id == id)
            .expect("the stream call was inserted or found");
        match args {
            Value::String(chunk) => {
                stream.raw.push_str(chunk);
                stream.delta_sent = true;
                events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                    index,
                    arguments: chunk.clone(),
                }));
            }
            value => {
                let encoded = value.to_string();
                if !stream.delta_sent {
                    events.push(ChatEvent::ToolCallArgumentsDelta(ToolCallDelta {
                        index,
                        arguments: encoded.clone(),
                    }));
                    stream.delta_sent = true;
                }
                stream.raw = encoded;
            }
        }
    }
}

impl StreamDecoder for GeminiStreamDecoder {
    fn event(&mut self, _event: Option<&str>, data: &str) -> Result<Vec<ChatEvent>> {
        if self.finished || data.trim().is_empty() {
            return Ok(Vec::new());
        }
        if data.trim() == "[DONE]" {
            let mut events = Vec::new();
            self.finish_with(FinishReason::Stop, &mut events);
            return Ok(events);
        }
        let body: Value =
            serde_json::from_str(data).map_err(|error| Error::decode("gemini", error))?;
        check_soft_error(self.soft_error, &body)?;
        let mut events = Vec::new();
        if !self.started {
            self.started = true;
            events.push(ChatEvent::Started {
                id: body
                    .get("responseId")
                    .or_else(|| body.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                model: body
                    .get("modelVersion")
                    .or_else(|| body.get("model"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
        if let Some(usage) = usage::gemini(&body) {
            self.usage = Some(usage.clone());
            events.push(ChatEvent::Usage(usage));
        }
        if let Some(candidate) = first_candidate(&body) {
            if let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(signature) = part.get("thoughtSignature").and_then(Value::as_str) {
                        events.push(ChatEvent::ReasoningSignature(signature.into()));
                    }
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if part
                            .get("thought")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            events.push(ChatEvent::ReasoningDelta(text.into()));
                        } else {
                            events.push(ChatEvent::TextDelta(text.into()));
                        }
                    }
                    if let Some(call) = part.get("functionCall") {
                        self.decode_call(call, &mut events);
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                self.finish_with(finish_reason(reason, !self.calls.is_empty()), &mut events);
            }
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
    fn matches_unnamed_results_to_oldest_unfinished_call() {
        let mut assistant = Message::assistant("");
        assistant.tool_calls = vec![
            ToolCall::new("", "lookup", json!({"n": 1})),
            ToolCall::new("", "lookup", json!({"n": 2})),
        ];
        let mut first = Message::tool("", "first");
        first.name = Some("lookup".into());
        let mut second = Message::tool("", "second");
        second.name = Some("lookup".into());
        let contents = encode_contents(&[assistant, first, second], false);
        let first_response = &contents[1]["parts"][0]["functionResponse"];
        let second_response = &contents[2]["parts"][0]["functionResponse"];
        assert_eq!(first_response["id"], "call_0");
        assert_eq!(second_response["id"], "call_1");
        assert_eq!(first_response["response"], json!({"result": "first"}));
        assert_eq!(second_response["response"], json!({"result": "second"}));
    }

    #[test]
    fn safely_repairs_complete_arguments() {
        let raw = "{\"q\":\"rust\",}";
        let call = tool_call_from_value("id", "lookup", Value::String(raw.into())).unwrap();
        assert_eq!(call.arguments, json!({"q": "rust"}));
        assert_eq!(call.repaired_from.as_deref(), Some(raw));
        assert!(
            tool_call_from_value("id", "lookup", Value::String("{\"q\":\"rust".into())).is_err()
        );
    }

    #[test]
    fn stream_finishes_complete_tool_arguments_once() {
        let mut decoder = GeminiStreamDecoder {
            soft_error: SoftErrorRule::None,
            started: false,
            finished: false,
            next_call: 0,
            calls: Vec::new(),
            usage: None,
        };
        let events = decoder.event(None, r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{"x":1}}}]},"finishReason":"STOP"}]}"#).unwrap();
        assert!(events.iter().any(|event| matches!(event, ChatEvent::ToolCallFinished(call) if call.raw_arguments == "{\"x\":1}")));
        assert!(events.iter().any(|event| matches!(
            event,
            ChatEvent::Finished(Finish {
                reason: FinishReason::ToolCalls,
                ..
            })
        )));
        assert!(decoder.finish().unwrap().is_empty());
    }
}
