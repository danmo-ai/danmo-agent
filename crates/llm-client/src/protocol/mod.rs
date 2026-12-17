use reqwest::{header::HeaderMap, Method, Url};
use serde_json::Value;

use crate::{
    error::Result, event::ChatEvent, prepare::PreparedChat, request::NativeRequest,
    resolver::ResolvedModel, response::ChatResponse,
};

pub mod anthropic_messages;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;

pub use llm_types::protocol::Protocol;

#[derive(Debug)]
pub struct RequestSpec {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Value,
}

pub trait StreamDecoder: Send {
    fn event(&mut self, event: Option<&str>, data: &str) -> Result<Vec<ChatEvent>>;
    fn finish(&mut self) -> Result<Vec<ChatEvent>>;
}

pub trait ProtocolCodec: Send + Sync {
    fn encode_request(&self, prepared: &PreparedChat, stream: bool) -> Result<RequestSpec>;
    fn encode_native(
        &self,
        resolved: &ResolvedModel,
        request: &NativeRequest,
        stream: bool,
    ) -> Result<RequestSpec>;
    fn decode_response(&self, resolved: &ResolvedModel, body: Value) -> Result<ChatResponse>;
    fn stream_decoder(&self, resolved: &ResolvedModel) -> Box<dyn StreamDecoder>;
}

pub(crate) fn codec(protocol: Protocol) -> &'static dyn ProtocolCodec {
    match protocol {
        Protocol::OpenAiChat => &openai_chat::Codec,
        Protocol::OpenAiResponses => &openai_responses::Codec,
        Protocol::AnthropicMessages => &anthropic_messages::Codec,
        Protocol::GeminiGenerateContent => &gemini::Codec,
    }
}

fn sorted_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), sorted_json_value(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_json_value).collect()),
        other => other.clone(),
    }
}

/// Serialize JSON like Go encoding/json (sorted object keys, compact, HTML escaped).
pub(crate) fn go_json_string(value: &Value) -> String {
    sorted_json_value(value)
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub(crate) fn merge_url(base: &Url, path: &str) -> Result<Url> {
    let mut url = base.clone();
    let prefix = url.path().trim_end_matches('/').to_string();
    let suffix = path.trim_start_matches('/');
    url.set_path(&format!("{prefix}/{suffix}"));
    Ok(url)
}
