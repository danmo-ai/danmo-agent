use bytes::Bytes;
use serde_json::Value;

use crate::error::{Error, Result};

const DEFAULT_MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct SseEvent {
    pub raw: Bytes,
    pub event: Option<String>,
    pub id: Option<String>,
    pub retry: Option<u64>,
    pub data: String,
}
impl SseEvent {
    pub fn json(&self) -> Result<Option<Value>> {
        let data = self.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(None);
        }
        serde_json::from_str(data)
            .map(Some)
            .map_err(|error| Error::Stream(format!("invalid SSE JSON: {error}; data={data}")))
    }
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
    pub fn kind<'a>(&'a self, json: Option<&'a Value>) -> Option<&'a str> {
        self.event.as_deref().or_else(|| {
            json.and_then(|value| value.get("type"))
                .and_then(Value::as_str)
        })
    }
}

#[derive(Debug)]
pub struct SseParser {
    buf: Vec<u8>,
    max_event_bytes: usize,
}
impl Default for SseParser {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_EVENT_BYTES)
    }
}
impl SseParser {
    pub fn new(max_event_bytes: usize) -> Self {
        Self {
            buf: vec![],
            max_event_bytes,
        }
    }
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>> {
        self.buf.extend_from_slice(chunk);
        let mut output = vec![];
        while let Some(end) = find_event_end(&self.buf) {
            if end > self.max_event_bytes {
                return Err(Error::Stream(format!(
                    "SSE event exceeds {} bytes",
                    self.max_event_bytes
                )));
            }
            let raw: Vec<u8> = self.buf.drain(..end).collect();
            if let Some(event) = parse_event(raw)? {
                output.push(event);
            }
        }
        if self.buf.len() > self.max_event_bytes {
            return Err(Error::Stream(format!(
                "SSE event exceeds {} bytes",
                self.max_event_bytes
            )));
        }
        Ok(output)
    }
    pub fn finish(&mut self) -> Result<Option<SseEvent>> {
        if self.buf.iter().all(u8::is_ascii_whitespace) {
            self.buf.clear();
            return Ok(None);
        }
        parse_event(std::mem::take(&mut self.buf))
    }
}

fn find_event_end(buf: &[u8]) -> Option<usize> {
    let mut index = 0;
    while index + 1 < buf.len() {
        if buf[index] == b'\n' && buf[index + 1] == b'\n' {
            return Some(index + 2);
        }
        if index + 3 < buf.len() && &buf[index..index + 4] == b"\r\n\r\n" {
            return Some(index + 4);
        }
        index += 1;
    }
    None
}
fn parse_event(raw: Vec<u8>) -> Result<Option<SseEvent>> {
    let text = String::from_utf8(raw)
        .map_err(|error| Error::Stream(format!("SSE is not valid UTF-8: {error}")))?;
    let mut event = None;
    let mut id = None;
    let mut retry = None;
    let mut data = vec![];
    let mut has_field = false;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        has_field = true;
        match field {
            "event" => event = Some(value.to_string()),
            "data" => data.push(value),
            "id" => id = Some(value.to_string()),
            "retry" => retry = value.parse().ok(),
            _ => {}
        }
    }
    if !has_field && text.trim().is_empty() {
        return Ok(None);
    }
    let data = data.join("\n");
    Ok(Some(SseEvent {
        raw: Bytes::from(text.into_bytes()),
        event,
        id,
        retry,
        data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_fragmentation_crlf_and_tail() {
        let input = b"event: message\r\ndata: {\"a\"\r\ndata: :1}\r\nid: 7\r\n\r\ndata: [DONE]\n\n";
        for width in 1..=input.len() {
            let mut parser = SseParser::default();
            let mut events = vec![];
            for chunk in input.chunks(width) {
                events.extend(parser.push(chunk).unwrap());
            }
            assert_eq!(events.len(), 2, "chunk width {width}");
            assert_eq!(events[0].id.as_deref(), Some("7"));
            assert_eq!(events[0].json().unwrap().unwrap()["a"], 1);
            assert!(events[1].is_done());
            assert!(parser.finish().unwrap().is_none());
        }
    }
    #[test]
    fn rejects_oversized_event() {
        let mut parser = SseParser::new(4);
        assert!(parser.push(b"data: 12345").is_err());
    }
}
