use std::{
    pin::Pin,
    time::{Duration, Instant},
};

use futures_core::Stream;
use futures_util::StreamExt;
use reqwest::{header::RETRY_AFTER, Response};
use secrecy::ExposeSecret;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    dialect::SoftErrorRule,
    endpoint::Credential,
    error::{Error, Result},
    event::ChatEvent,
    prepare::{EffectiveChatParameters, PreparedChat},
    protocol::{self, RequestSpec},
    request::{ChatRequest, NativeRequest},
    resolver::ResolvedModel,
    response::ChatResponse,
    retry::RetryPolicy,
    sse::SseParser,
};

type InnerChatStream = Pin<Box<dyn Stream<Item = Result<ChatEvent>> + Send>>;

pub struct ChatStream {
    effective: Option<EffectiveChatParameters>,
    inner: InnerChatStream,
}
impl ChatStream {
    pub fn effective(&self) -> Option<&EffectiveChatParameters> {
        self.effective.as_ref()
    }
}
impl Stream for ChatStream {
    type Item = Result<ChatEvent>;
    fn poll_next(
        self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(context)
    }
}

#[derive(Debug, Clone)]
pub struct Timeouts {
    pub connect: Duration,
    pub ttfb: Duration,
    pub idle: Duration,
    pub total: Duration,
}
impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            ttfb: Duration::from_secs(120),
            idle: Duration::from_secs(120),
            total: Duration::from_secs(600),
        }
    }
}

#[derive(Clone)]
pub struct LlmClient {
    resolved: ResolvedModel,
    credential: Option<Credential>,
    http: reqwest::Client,
    retry: RetryPolicy,
    timeouts: Timeouts,
}

pub struct LlmClientBuilder {
    resolved: ResolvedModel,
    credential: Option<Credential>,
    http: Option<reqwest::Client>,
    retry: RetryPolicy,
    timeouts: Timeouts,
}

impl LlmClient {
    pub fn builder(resolved: ResolvedModel) -> LlmClientBuilder {
        LlmClientBuilder {
            resolved,
            credential: None,
            http: None,
            retry: RetryPolicy::default(),
            timeouts: Timeouts::default(),
        }
    }
    pub fn resolved(&self) -> &ResolvedModel {
        &self.resolved
    }
    pub fn model_parameters(&self) -> &crate::metadata::NormalizedModelParameters {
        &self.resolved.parameters
    }
    /// A clone of this client shares the same connection pool. Pass this client
    /// to another builder to share the pool across models and endpoints.
    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }
    pub async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.chat_cancellable(request, &CancellationToken::new())
            .await
    }
    /// Uses the shared connection pool but overrides all time limits for one call.
    pub async fn chat_with_timeout(
        &self,
        request: ChatRequest,
        timeout: Duration,
    ) -> Result<ChatResponse> {
        let mut client = self.clone();
        client.timeouts.total = timeout;
        client.timeouts.ttfb = client.timeouts.ttfb.min(timeout);
        client.timeouts.idle = client.timeouts.idle.min(timeout);
        client.chat(request).await
    }
    pub fn prepare_chat(&self, request: ChatRequest) -> Result<PreparedChat> {
        PreparedChat::new(self.resolved.clone(), request)
    }
    pub async fn chat_cancellable(
        &self,
        request: ChatRequest,
        cancellation: &CancellationToken,
    ) -> Result<ChatResponse> {
        let prepared = self.prepare_chat(request)?;
        let codec = protocol::codec(self.resolved.protocol);
        let spec = codec.encode_request(&prepared, false)?;
        let response = self.send(spec, cancellation).await?;
        let body = self.read_json(response, cancellation).await?;
        check_soft_error(&self.resolved, &body)?;
        let mut response = codec.decode_response(&self.resolved, body)?;
        response.effective = Some(prepared.effective());
        Ok(response)
    }
    pub async fn chat_native(&self, request: NativeRequest) -> Result<ChatResponse> {
        self.chat_native_cancellable(request, &CancellationToken::new())
            .await
    }
    pub async fn chat_native_cancellable(
        &self,
        request: NativeRequest,
        cancellation: &CancellationToken,
    ) -> Result<ChatResponse> {
        let codec = protocol::codec(self.resolved.protocol);
        let spec = codec.encode_native(&self.resolved, &request, false)?;
        let response = self.send(spec, cancellation).await?;
        let body = self.read_json(response, cancellation).await?;
        check_soft_error(&self.resolved, &body)?;
        codec.decode_response(&self.resolved, body)
    }
    pub async fn chat_stream(&self, request: ChatRequest) -> Result<ChatStream> {
        self.chat_stream_cancellable(request, CancellationToken::new())
            .await
    }
    pub async fn chat_stream_with_timeout(
        &self,
        request: ChatRequest,
        timeout: Duration,
    ) -> Result<ChatStream> {
        let mut client = self.clone();
        client.timeouts.total = timeout;
        client.timeouts.ttfb = client.timeouts.ttfb.min(timeout);
        client.timeouts.idle = client.timeouts.idle.min(timeout);
        client.chat_stream(request).await
    }
    pub async fn chat_stream_cancellable(
        &self,
        request: ChatRequest,
        cancellation: CancellationToken,
    ) -> Result<ChatStream> {
        let prepared = self.prepare_chat(request)?;
        let codec = protocol::codec(self.resolved.protocol);
        let spec = codec.encode_request(&prepared, true)?;
        let response = self.send(spec, &cancellation).await?;
        Ok(self.decode_stream(
            response,
            codec.stream_decoder(&self.resolved),
            cancellation,
            Some(prepared.effective()),
        ))
    }
    pub async fn chat_native_stream(&self, request: NativeRequest) -> Result<ChatStream> {
        let cancellation = CancellationToken::new();
        let codec = protocol::codec(self.resolved.protocol);
        let spec = codec.encode_native(&self.resolved, &request, true)?;
        let response = self.send(spec, &cancellation).await?;
        Ok(self.decode_stream(
            response,
            codec.stream_decoder(&self.resolved),
            cancellation,
            None,
        ))
    }

    fn decode_stream(
        &self,
        response: Response,
        mut decoder: Box<dyn protocol::StreamDecoder>,
        cancellation: CancellationToken,
        effective: Option<EffectiveChatParameters>,
    ) -> ChatStream {
        let idle = self.timeouts.idle;
        let total = self.timeouts.total;
        let mut bytes = response.bytes_stream();
        let inner = Box::pin(async_stream::try_stream! {
            let started = Instant::now();
            let mut parser = SseParser::default();
            let mut ended = false;
            while !ended {
                if started.elapsed() >= total { Err(Error::Timeout { kind: "total", duration: total })?; }
                let next = tokio::select! {
                    _ = cancellation.cancelled() => Err(Error::Cancelled),
                    value = tokio::time::timeout(idle, bytes.next()) => match value {
                        Ok(next) => Ok(next),
                        Err(_) => Err(Error::Timeout { kind: "idle", duration: idle }),
                    },
                }?;
                let Some(chunk) = next else { break; };
                let chunk = chunk.map_err(Error::Transport)?;
                for event in parser.push(&chunk)? {
                    if event.is_done() { ended = true; break; }
                    for item in decoder.event(event.event.as_deref(), &event.data)? { yield item; }
                }
            }
            if !ended {
                if let Some(event) = parser.finish()? {
                    if !event.is_done() { for item in decoder.event(event.event.as_deref(), &event.data)? { yield item; } }
                }
            }
            for item in decoder.finish()? { yield item; }
        });
        ChatStream { effective, inner }
    }

    async fn read_json(
        &self,
        response: Response,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        let duration = self.timeouts.total;
        let read = async { response.bytes().await.map_err(Error::Transport) };
        let bytes = tokio::select! {
            _ = cancellation.cancelled() => Err(Error::Cancelled),
            value = tokio::time::timeout(duration, read) => value.map_err(|_| Error::Timeout { kind: "total", duration })?,
        }?;
        serde_json::from_slice(&bytes)
            .map_err(|error| Error::decode(self.resolved.protocol.as_str(), error))
    }

    async fn send(&self, spec: RequestSpec, cancellation: &CancellationToken) -> Result<Response> {
        let attempts = self.retry.max_attempts.max(1);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut request = self
                .http
                .request(spec.method.clone(), spec.url.clone())
                .headers(spec.headers.clone())
                .json(&spec.body);
            if let Some(credential) = &self.credential {
                request = match credential {
                    Credential::Bearer(secret) => request.bearer_auth(secret.expose_secret()),
                    Credential::ApiKey { header, value } => {
                        request.header(header, value.expose_secret())
                    }
                };
            }
            let execute = async { request.send().await.map_err(Error::Transport) };
            let result = tokio::select! {
                _ = cancellation.cancelled() => Err(Error::Cancelled),
                result = tokio::time::timeout(self.timeouts.ttfb, execute) => result.map_err(|_| Error::Timeout { kind: "ttfb", duration: self.timeouts.ttfb })?,
            };
            match result {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response) => {
                    let error = http_error(response).await;
                    if attempt < attempts && retryable(&error) {
                        let delay = retry_delay(&error, &self.retry, attempt);
                        tokio::select! { _ = cancellation.cancelled() => return Err(Error::Cancelled), _ = tokio::time::sleep(delay) => {} }
                        continue;
                    }
                    return Err(error);
                }
                Err(error) if attempt < attempts && retryable(&error) => {
                    let delay = retry_delay(&error, &self.retry, attempt);
                    tokio::select! { _ = cancellation.cancelled() => return Err(Error::Cancelled), _ = tokio::time::sleep(delay) => {} }
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl LlmClientBuilder {
    pub fn credential(mut self, credential: Credential) -> Self {
        self.credential = Some(credential);
        self
    }
    pub fn bearer_token(self, token: impl Into<String>) -> Self {
        self.credential(Credential::bearer(token))
    }
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http = Some(client);
        self
    }
    pub fn retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }
    pub fn timeouts(mut self, timeouts: Timeouts) -> Self {
        self.timeouts = timeouts;
        self
    }
    pub fn build(self) -> Result<LlmClient> {
        let http = match self.http {
            Some(client) => client,
            None => reqwest::Client::builder()
                .connect_timeout(self.timeouts.connect)
                .build()
                .map_err(Error::Transport)?,
        };
        Ok(LlmClient {
            resolved: self.resolved,
            credential: self.credential,
            http,
            retry: self.retry,
            timeouts: self.timeouts,
        })
    }
}

fn check_soft_error(resolved: &ResolvedModel, body: &Value) -> Result<()> {
    if resolved.dialect_spec.response.soft_error != SoftErrorRule::MiniMaxBaseResp {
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
        .and_then(Value::as_str)
        .unwrap_or("unknown provider error")
        .to_string();
    Err(Error::SoftError {
        message,
        body: Box::new(body.clone()),
    })
}
async fn http_error(response: Response) -> Error {
    let status = response.status();
    let headers = response.headers().clone();
    let request_id = headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let retry_after = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_retry_after);
    let bytes = response.bytes().await.unwrap_or_default();
    let raw_body = String::from_utf8_lossy(&bytes).into_owned();
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(raw_body.clone()));
    let message = body
        .pointer("/error/message")
        .or_else(|| body.pointer("/error/status"))
        .or_else(|| body.pointer("/base_resp/status_msg"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            body.as_str()
                .unwrap_or("upstream request failed")
                .to_string()
        });
    Error::Http {
        status: status.as_u16(),
        message,
        request_id,
        retry_after,
        body: Box::new(body),
        raw_body,
    }
}
fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value)
        .ok()
        .and_then(|date| date.duration_since(std::time::SystemTime::now()).ok())
}
fn retryable(error: &Error) -> bool {
    match error {
        Error::Transport(_) | Error::Timeout { .. } => true,
        Error::Http { status, .. } => *status == 429 || *status >= 500,
        _ => false,
    }
}
fn retry_delay(error: &Error, policy: &RetryPolicy, attempt: usize) -> Duration {
    if let Error::Http {
        retry_after: Some(delay),
        ..
    } = error
    {
        return *delay;
    }
    let shift = attempt.saturating_sub(1).min(31) as u32;
    policy
        .initial_backoff
        .saturating_mul(1 << shift)
        .min(policy.max_backoff)
}
