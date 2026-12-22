//! General-purpose image/video/audio media client.
//!
//! A [`MediaClient`] binds one named [`MediaProtocol`] (B1, like `LlmClient`
//! binds one `ResolvedModel`). The caller passes a neutral semantic request;
//! the protocol encodes it into the vendor wire format internally. Capabilities
//! are configuration-owned facts validated by the host, never guessed from
//! model names. This crate is an outbound HTTP client; it starts no server.

use std::collections::HashMap;
use std::sync::Arc;

use model_types::{ImageRequest, MediaKind, MediaTask, SpeechRequest, VideoRequest};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use serde_json::{json, Value};
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("{0}")]
    Invalid(String),
    #[error("unknown media protocol: {0}")]
    UnknownProtocol(String),
    #[error("{capability} is not enabled for this client")]
    CapabilityDisabled { capability: &'static str },
    #[error("protocol {protocol} does not support {capability}")]
    Unsupported {
        protocol: String,
        capability: &'static str,
    },
    #[error("media HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("media URL error: {0}")]
    Url(#[from] url::ParseError),
    #[error("{0}")]
    Provider(String),
}

/// Whether the endpoint is the vendor's native API or a normalizing relay.
/// No shipped protocol currently needs different paths for the two.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EndpointFlavor {
    #[default]
    Native,
    Relay,
}

#[derive(Debug, Clone)]
pub struct MediaEndpoint {
    /// Selected wire-protocol id, e.g. "minimax_hailuo_video",
    /// "alibaba_video_synthesis". The model id is request data, not a protocol.
    pub protocol_id: String,
    /// Vendor API base URL (native or relay). For happywan this is the
    /// workspace domain `{WorkspaceId}.{region}.maas.aliyuncs.com`.
    pub base_url: String,
    pub api_key: String,
    pub flavor: EndpointFlavor,
}

/// A neutral semantic request handed to a protocol.
pub enum MediaRequest {
    Video(VideoRequest),
    Image(ImageRequest),
    Speech(SpeechRequest),
}

/// Protocol -> transport request. Internal; callers never see or assemble this.
pub struct MediaHttpRequest {
    pub method: Method,
    pub path: String,
    pub body: Option<Value>,
    pub headers: HeaderMap,
}

fn post(path: impl Into<String>, body: Value) -> MediaHttpRequest {
    MediaHttpRequest {
        method: Method::POST,
        path: path.into(),
        body: Some(body),
        headers: HeaderMap::new(),
    }
}

fn get(path: impl Into<String>) -> MediaHttpRequest {
    MediaHttpRequest {
        method: Method::GET,
        path: path.into(),
        body: None,
        headers: HeaderMap::new(),
    }
}

fn dashscope_async_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("X-DashScope-Async", HeaderValue::from_static("enable"));
    headers
}

/// One named protocol = one vendor wire encoding. Body assembly is internal.
pub trait MediaProtocol: Send + Sync {
    fn id(&self) -> &'static str;
    fn kind(&self) -> MediaKind;
    fn create(
        &self,
        request: &MediaRequest,
        endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError>;
    fn poll(&self, task_id: &str, endpoint: &MediaEndpoint) -> MediaHttpRequest;
    fn async_polling(&self) -> bool {
        true
    }
}

/// Named protocol registry. The host registers the protocols it ships.
#[derive(Default, Clone)]
pub struct MediaRegistry {
    protocols: HashMap<String, Arc<dyn MediaProtocol>>,
}

impl MediaRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn register(&mut self, protocol: Arc<dyn MediaProtocol>) {
        self.protocols.insert(protocol.id().to_string(), protocol);
    }
    pub fn get(&self, id: &str) -> Option<Arc<dyn MediaProtocol>> {
        self.protocols.get(id).cloned()
    }
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.protocols.keys().cloned().collect();
        ids.sort();
        ids
    }
}

#[derive(Clone)]
pub struct MediaClient {
    endpoint: MediaEndpoint,
    protocol: Arc<dyn MediaProtocol>,
    http: reqwest::Client,
}

pub struct MediaClientBuilder {
    endpoint: MediaEndpoint,
    protocol: Arc<dyn MediaProtocol>,
    http: Option<reqwest::Client>,
}

impl MediaClient {
    /// B1: bind the protocol selected by `endpoint.protocol_id`.
    pub fn builder(
        endpoint: MediaEndpoint,
        registry: &MediaRegistry,
    ) -> Result<MediaClientBuilder, MediaError> {
        let protocol = registry
            .get(&endpoint.protocol_id)
            .ok_or_else(|| MediaError::UnknownProtocol(endpoint.protocol_id.clone()))?;
        Ok(MediaClientBuilder {
            endpoint,
            protocol,
            http: None,
        })
    }

    pub fn endpoint(&self) -> &MediaEndpoint {
        &self.endpoint
    }
    pub fn protocol_id(&self) -> &str {
        self.protocol.id()
    }

    #[cfg(feature = "image")]
    pub async fn create_image(&self, request: ImageRequest) -> Result<MediaTask, MediaError> {
        request.validate().map_err(MediaError::Invalid)?;
        self.require_key()?;
        let http = self
            .protocol
            .create(&MediaRequest::Image(request), &self.endpoint)?;
        self.send(http, MediaKind::Image).await
    }

    #[cfg(feature = "video")]
    pub async fn create_video(&self, request: VideoRequest) -> Result<MediaTask, MediaError> {
        request.validate().map_err(MediaError::Invalid)?;
        self.require_key()?;
        let http = self
            .protocol
            .create(&MediaRequest::Video(request), &self.endpoint)?;
        self.send(http, MediaKind::Video).await
    }

    #[cfg(feature = "speech")]
    pub async fn create_speech(&self, request: SpeechRequest) -> Result<MediaTask, MediaError> {
        request.validate().map_err(MediaError::Invalid)?;
        self.require_key()?;
        let http = self
            .protocol
            .create(&MediaRequest::Speech(request), &self.endpoint)?;
        self.send(http, MediaKind::Speech).await
    }

    #[cfg(not(feature = "image"))]
    pub async fn create_image(&self, _request: ImageRequest) -> Result<MediaTask, MediaError> {
        Err(MediaError::CapabilityDisabled {
            capability: "image",
        })
    }
    #[cfg(not(feature = "video"))]
    pub async fn create_video(&self, _request: VideoRequest) -> Result<MediaTask, MediaError> {
        Err(MediaError::CapabilityDisabled {
            capability: "video",
        })
    }
    #[cfg(not(feature = "speech"))]
    pub async fn create_speech(&self, _request: SpeechRequest) -> Result<MediaTask, MediaError> {
        Err(MediaError::CapabilityDisabled {
            capability: "speech",
        })
    }

    pub async fn get_task(&self, task_id: &str) -> Result<MediaTask, MediaError> {
        let http = self.protocol.poll(task_id, &self.endpoint);
        self.send(http, self.protocol.kind()).await
    }

    fn require_key(&self) -> Result<(), MediaError> {
        if self.protocol.id() == "danmo_make" {
            return Ok(());
        }
        if self.endpoint.api_key.trim().is_empty() {
            return Err(MediaError::Invalid(format!(
                "{} API key not configured",
                self.endpoint.protocol_id
            )));
        }
        Ok(())
    }

    async fn send(
        &self,
        request: MediaHttpRequest,
        kind: MediaKind,
    ) -> Result<MediaTask, MediaError> {
        let url = join_url(&self.endpoint.base_url, &request.path)?;
        let mut headers = request.headers;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if !self.endpoint.api_key.trim().is_empty() {
            let value = format!("Bearer {}", self.endpoint.api_key.trim());
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&value)
                    .map_err(|error| MediaError::Invalid(error.to_string()))?,
            );
        }
        let mut builder = self.http.request(request.method, url).headers(headers);
        if let Some(body) = request.body {
            builder = builder.json(&body);
        }
        let response = builder.send().await?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if status.is_success()
            && kind == MediaKind::Speech
            && (content_type.starts_with("audio/") || content_type == "application/octet-stream")
        {
            let audio = response.bytes().await?;
            if audio.is_empty() {
                return Err(MediaError::Provider(format!(
                    "{} {} returned empty audio",
                    self.endpoint.protocol_id, request.path
                )));
            }
            return Ok(inline_audio(&content_type, &audio));
        }
        let raw: Value = response.json().await.unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            return Err(MediaError::Provider(format!(
                "{} {} failed: {status} {raw}",
                self.endpoint.protocol_id, request.path
            )));
        }
        Ok(parse_task(&raw, kind))
    }
}

impl MediaClientBuilder {
    pub fn http_client(mut self, http: reqwest::Client) -> Self {
        self.http = Some(http);
        self
    }
    pub fn build(self) -> Result<MediaClient, MediaError> {
        if self.endpoint.protocol_id.trim().is_empty() {
            return Err(MediaError::Invalid("protocol_id is required".into()));
        }
        if self.endpoint.base_url.trim().is_empty() {
            return Err(MediaError::Invalid("base_url is required".into()));
        }
        Url::parse(self.endpoint.base_url.trim())?;
        Ok(MediaClient {
            endpoint: self.endpoint,
            protocol: self.protocol,
            http: self.http.unwrap_or_default(),
        })
    }
}

fn parse_task(raw: &Value, kind: MediaKind) -> MediaTask {
    let id = first_id(raw).unwrap_or_default();
    let result_url = first_url(raw);
    let status = raw
        .get("status")
        .and_then(Value::as_str)
        .or_else(|| {
            raw.get("output")
                .and_then(|output| output.get("task_status"))
                .and_then(Value::as_str)
        })
        .or_else(|| raw.pointer("/task/status").and_then(Value::as_str))
        .unwrap_or(if result_url.is_some() {
            "completed"
        } else {
            "queued"
        })
        .to_string();
    MediaTask {
        id,
        status,
        kind,
        result_url,
        raw: raw.clone(),
    }
}

/// Speech APIs such as OpenAI's reply with the audio itself, so the result is a
/// `data:` URL and `raw` only describes it.
fn inline_audio(content_type: &str, audio: &[u8]) -> MediaTask {
    MediaTask {
        id: String::new(),
        status: "completed".to_string(),
        kind: MediaKind::Speech,
        result_url: Some(format!(
            "data:{content_type};base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, audio)
        )),
        raw: json!({ "content_type": content_type, "bytes": audio.len() }),
    }
}

fn join_url(base: &str, path: &str) -> Result<Url, MediaError> {
    let mut base = Url::parse(base.trim())?;
    if !base.path().ends_with('/') {
        let next = format!("{}/", base.path());
        base.set_path(&next);
    }
    let trimmed = path.trim_start_matches('/');
    Ok(base.join(trimmed)?)
}

fn first_id(raw: &Value) -> Option<String> {
    for key in ["task_id", "id", "request_id"] {
        if let Some(value) = raw.get(key).and_then(Value::as_str) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    for container in ["output", "data"] {
        if let Some(value) = raw
            .get(container)
            .and_then(|c| c.get("task_id"))
            .and_then(Value::as_str)
        {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    first_url(raw)
}

fn first_url(raw: &Value) -> Option<String> {
    if let Some(url) = raw.get("url").and_then(Value::as_str) {
        if !url.is_empty() {
            return Some(url.to_string());
        }
    }
    if let Some(data) = raw.get("data") {
        if let Some(url) = data
            .get(0)
            .and_then(|row| row.get("url"))
            .and_then(Value::as_str)
        {
            return Some(url.to_string());
        }
        if let Some(url) = data.get("url").and_then(Value::as_str) {
            return Some(url.to_string());
        }
    }
    if let Some(output) = raw.get("output") {
        if let Some(url) = output
            .get("audio")
            .and_then(|a| a.get("url"))
            .and_then(Value::as_str)
        {
            return Some(url.to_string());
        }
        if let Some(url) = output.get("video_url").and_then(Value::as_str) {
            return Some(url.to_string());
        }
    }
    for pointer in ["/content/video_url", "/task/content/url"] {
        if let Some(url) = raw.pointer(pointer).and_then(Value::as_str) {
            return Some(url.to_string());
        }
    }
    // MiniMax speech puts a URL or hex audio in the same field.
    if let Some(audio) = raw.pointer("/data/audio").and_then(Value::as_str) {
        if audio.starts_with("http") {
            return Some(audio.to_string());
        }
    }
    None
}

fn unsupported(protocol: &str, capability: &'static str) -> MediaError {
    MediaError::Unsupported {
        protocol: protocol.to_string(),
        capability,
    }
}

/// Every video field a caller sets must reach the wire or fail here.
fn reject_fields(protocol: &str, fields: &[(bool, &'static str)]) -> Result<(), MediaError> {
    match fields.iter().find(|(set, _)| *set) {
        Some((_, capability)) => Err(unsupported(protocol, capability)),
        None => Ok(()),
    }
}

fn whole_seconds(protocol: &str, duration: f64) -> Result<i64, MediaError> {
    if (duration - duration.round()).abs() > 1e-6 {
        return Err(MediaError::Invalid(format!(
            "{protocol} takes whole seconds, got {duration}; round up to a model tier first"
        )));
    }
    Ok(duration.round() as i64)
}

fn has_references(v: &VideoRequest) -> bool {
    !v.reference_image_urls.is_empty()
        || v.reference_video_url.is_some()
        || v.reference_audio_url.is_some()
}

/// Frame-anchored and reference-guided generation are separate vendor modes.
fn check_frame_mode(protocol: &str, v: &VideoRequest) -> Result<(), MediaError> {
    let framed = v.first_frame_image.is_some() || v.last_frame_image.is_some();
    if framed && has_references(v) {
        return Err(MediaError::Invalid(format!(
            "{protocol} cannot mix first/last frames with reference media"
        )));
    }
    Ok(())
}

/// The `content` array shared by the Volcengine Ark and MiniMax v2 video APIs.
fn role_content(prompt: String, v: &VideoRequest) -> Vec<Value> {
    let mut content = vec![json!({ "type": "text", "text": prompt })];
    let images = v
        .first_frame_image
        .iter()
        .map(|url| (url, "first_frame"))
        .chain(v.last_frame_image.iter().map(|url| (url, "last_frame")))
        .chain(
            v.reference_image_urls
                .iter()
                .map(|url| (url, "reference_image")),
        );
    for (url, role) in images {
        content.push(json!({ "type": "image_url", "image_url": { "url": url }, "role": role }));
    }
    if let Some(url) = &v.reference_video_url {
        content.push(
            json!({ "type": "video_url", "video_url": { "url": url }, "role": "reference_video" }),
        );
    }
    if let Some(url) = &v.reference_audio_url {
        content.push(
            json!({ "type": "audio_url", "audio_url": { "url": url }, "role": "reference_audio" }),
        );
    }
    content
}

// ---- protocols -----------------------------------------------------------

/// MiniMax H3 (Hailuo) video, v2 multimodal API.
pub struct MiniMaxHailuoVideo;
impl MediaProtocol for MiniMaxHailuoVideo {
    fn id(&self) -> &'static str {
        "minimax_hailuo_video"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Video
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Video(v) = request else {
            return Err(unsupported(self.id(), "video only"));
        };
        reject_fields(
            self.id(),
            &[
                (!v.negative_prompt.trim().is_empty(), "negative_prompt"),
                (v.fps.is_some(), "fps"),
                (!v.adapters.is_empty(), "adapters"),
            ],
        )?;
        check_frame_mode(self.id(), v)?;
        let framed = v.first_frame_image.is_some() || v.last_frame_image.is_some();
        let resolution = v
            .resolution
            .as_deref()
            .ok_or_else(|| MediaError::Invalid("minimax video requires a resolution".into()))?;
        let duration = v
            .duration_sec
            .ok_or_else(|| MediaError::Invalid("minimax video requires a duration".into()))?;
        let mut body = json!({
            "model": v.model,
            "content": role_content(v.prompt.clone(), v),
            "resolution": resolution,
            "duration": whole_seconds(self.id(), duration)?,
            "generate_audio": v.generate_audio,
        });
        let ratio = v
            .aspect_ratio
            .as_deref()
            .filter(|ratio| *ratio != "adaptive");
        match ratio {
            Some(_) if framed => {
                return Err(MediaError::Invalid(
                    "minimax frame-to-video takes its aspect ratio from the frame image".into(),
                ))
            }
            Some(ratio) => body["ratio"] = json!(ratio),
            None if !framed && !has_references(v) => {
                return Err(MediaError::Invalid(
                    "minimax text-to-video requires an aspect ratio".into(),
                ))
            }
            None => {}
        }
        Ok(post("/v2/video_generation", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/v2/query/video_generation/{task_id}"))
    }
}

/// Alibaba DashScope video-synthesis protocol shared by Wan 3.0 and HappyWan.
/// Both use the identical wire shape (verified against the official Model
/// Studio API references): async-only `video-synthesis` on the workspace domain
/// `{WorkspaceId}.{region}.maas.aliyuncs.com`, an `input.media` typed
/// `{type, url}` list, and parameters `ratio` / integer `duration` /
/// `resolution` / `audio`. They differ only in capability limits (reference
/// counts, duration, prompt length) — configuration facts, not wire behavior —
/// so one protocol serves both, registered under per-family ids; the request's
/// model id selects the family.
pub struct AlibabaVideoSynthesis {
    pub id: &'static str,
}
impl MediaProtocol for AlibabaVideoSynthesis {
    fn id(&self) -> &'static str {
        self.id
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Video
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Video(v) = request else {
            return Err(unsupported(self.id(), "video only"));
        };
        reject_fields(
            self.id(),
            &[
                (!v.negative_prompt.trim().is_empty(), "negative_prompt"),
                (v.fps.is_some(), "fps"),
                (!v.adapters.is_empty(), "adapters"),
            ],
        )?;
        let mut media = Vec::new();
        if let Some(frame) = &v.first_frame_image {
            media.push(json!({ "type": "first_frame", "url": frame }));
        }
        if let Some(frame) = &v.last_frame_image {
            media.push(json!({ "type": "last_frame", "url": frame }));
        }
        for url in &v.reference_image_urls {
            media.push(json!({ "type": "reference_image", "url": url }));
        }
        if let Some(url) = &v.reference_video_url {
            media.push(json!({ "type": "reference_video", "url": url }));
        }
        if let Some(url) = &v.reference_audio_url {
            media.push(json!({ "type": "reference_audio", "url": url }));
        }
        let mut input = json!({ "prompt": v.prompt });
        if !media.is_empty() {
            input["media"] = json!(media);
        }
        let mut parameters = json!({ "audio": v.generate_audio });
        if let Some(resolution) = &v.resolution {
            parameters["resolution"] = json!(resolution);
        }
        if let Some(ratio) = &v.aspect_ratio {
            parameters["ratio"] = json!(ratio);
        }
        if let Some(duration) = v.duration_sec {
            parameters["duration"] = json!(whole_seconds(self.id(), duration)?);
        }
        let body = json!({ "model": v.model, "input": input, "parameters": parameters });
        let mut request = post(
            "/api/v1/services/aigc/video-generation/video-synthesis",
            body,
        );
        request.headers = dashscope_async_headers();
        Ok(request)
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/api/v1/tasks/{task_id}"))
    }
}

/// Alibaba Qwen image. Reference/i2i -> multimodal-generation; t2i -> text2image.
/// The shape is chosen by mode/references, never by model-name prefixes.
pub struct AlibabaImage;
impl MediaProtocol for AlibabaImage {
    fn id(&self) -> &'static str {
        "alibaba_image"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Image
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Image(i) = request else {
            return Err(unsupported(self.id(), "image only"));
        };
        let multimodal = !i.reference_image_urls.is_empty() || i.mode.eq_ignore_ascii_case("i2i");
        if multimodal {
            let mut content = Vec::new();
            for url in &i.reference_image_urls {
                content.push(json!({ "image": url }));
            }
            content.push(json!({ "text": i.prompt }));
            let body = json!({
                "model": i.model,
                "input": { "messages": [{ "role": "user", "content": content }] },
            });
            return Ok(post(
                "/api/v1/services/aigc/multimodal-generation/generation",
                body,
            ));
        }
        let mut parameters = json!({
            "size": if i.size.is_empty() { "1024*1024" } else { i.size.as_str() },
            "n": 1,
        });
        if !i.negative_prompt.trim().is_empty() {
            parameters["negative_prompt"] = json!(i.negative_prompt);
        }
        let body = json!({
            "model": i.model,
            "input": { "prompt": i.prompt },
            "parameters": parameters,
        });
        Ok(post(
            "/api/v1/services/aigc/text2image/image-synthesis",
            body,
        ))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/api/v1/tasks/{task_id}"))
    }
    fn async_polling(&self) -> bool {
        true
    }
}

/// MiniMax image (t2i only).
pub struct MiniMaxImage;
impl MediaProtocol for MiniMaxImage {
    fn id(&self) -> &'static str {
        "minimax_image"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Image
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Image(i) = request else {
            return Err(unsupported(self.id(), "image only"));
        };
        if !i.reference_image_urls.is_empty()
            || (!i.mode.is_empty() && !i.mode.eq_ignore_ascii_case("t2i"))
        {
            return Err(MediaError::Invalid(format!(
                "minimax image only supports mode t2i (got {})",
                i.mode
            )));
        }
        let mut body = json!({ "model": i.model, "prompt": i.prompt });
        if !i.size.is_empty() {
            body["size"] = json!(i.size);
        }
        Ok(post("/v1/image_generation", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/v1/query/image_generation?task_id={task_id}"))
    }
    fn async_polling(&self) -> bool {
        false
    }
}

/// MiniMax speech (t2a_v2). The default reply carries the audio as inline hex,
/// so the request asks for a download URL instead.
pub struct MiniMaxSpeech;
impl MediaProtocol for MiniMaxSpeech {
    fn id(&self) -> &'static str {
        "minimax_speech"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Speech
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Speech(s) = request else {
            return Err(unsupported(self.id(), "speech only"));
        };
        if s.voice.trim().is_empty() {
            return Err(MediaError::Invalid(
                "minimax speech requires a vendor voice id".into(),
            ));
        }
        let mut voice_setting = json!({ "voice_id": s.voice, "speed": s.speed.unwrap_or(1.0) });
        if let Some(emotion) = &s.emotion {
            voice_setting["emotion"] = json!(emotion);
        }
        let body = json!({
            "model": s.model,
            "text": s.text,
            "voice_setting": voice_setting,
            "audio_setting": { "format": if s.format.is_empty() { "mp3" } else { s.format.as_str() }, "sample_rate": 32000 },
            "output_format": "url",
        });
        Ok(post("/v1/t2a_v2", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/v1/query/t2a_v2?task_id={task_id}"))
    }
    fn async_polling(&self) -> bool {
        false
    }
}

/// Volcengine Seedream image: text, or reference images in the `image` field.
pub struct VolcengineImage;
impl MediaProtocol for VolcengineImage {
    fn id(&self) -> &'static str {
        "volcengine_image"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Image
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Image(i) = request else {
            return Err(unsupported(self.id(), "image only"));
        };
        if i.mode.eq_ignore_ascii_case("i2i") && i.reference_image_urls.is_empty() {
            return Err(MediaError::Invalid(
                "volcengine image i2i needs a reference image".into(),
            ));
        }
        let mut body = json!({
            "model": i.model,
            "prompt": i.prompt,
            "size": if i.size.is_empty() { "1024x1024" } else { i.size.as_str() },
            "n": 1,
            "response_format": "url",
        });
        if !i.reference_image_urls.is_empty() {
            body["image"] = json!(i.reference_image_urls);
        }
        Ok(post("/api/v3/images/generations", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/api/v3/images/generations/{task_id}"))
    }
    fn async_polling(&self) -> bool {
        false
    }
}

/// Volcengine Ark video (contents/generations/tasks, async).
pub struct VolcengineVideo;
impl MediaProtocol for VolcengineVideo {
    fn id(&self) -> &'static str {
        "volcengine_video"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Video
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Video(v) = request else {
            return Err(unsupported(self.id(), "video only"));
        };
        reject_fields(
            self.id(),
            &[
                (v.fps.is_some(), "fps"),
                (!v.adapters.is_empty(), "adapters"),
            ],
        )?;
        check_frame_mode(self.id(), v)?;
        if v.last_frame_image.is_some() && v.first_frame_image.is_none() {
            return Err(unsupported(self.id(), "last_frame without first_frame"));
        }
        if v.reference_audio_url.is_some()
            && v.reference_image_urls.is_empty()
            && v.reference_video_url.is_none()
        {
            return Err(unsupported(
                self.id(),
                "reference_audio without image or video",
            ));
        }
        // Ark has no negative prompt field, so the constraint travels in the text.
        let mut prompt = v.prompt.clone();
        if !v.negative_prompt.trim().is_empty() {
            prompt = format!("{prompt}\nAvoid: {}", v.negative_prompt);
        }
        let mut body = json!({
            "model": v.model,
            "content": role_content(prompt, v),
            "generate_audio": v.generate_audio,
        });
        if let Some(resolution) = &v.resolution {
            body["resolution"] = json!(resolution.to_ascii_lowercase());
        }
        if let Some(ratio) = &v.aspect_ratio {
            body["ratio"] = json!(ratio);
        }
        if let Some(duration) = v.duration_sec {
            body["duration"] = json!(whole_seconds(self.id(), duration)?);
        }
        Ok(post("/api/v3/contents/generations/tasks", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/api/v3/contents/generations/tasks/{task_id}"))
    }
}

/// Volcengine speech (requires vendor voice).
pub struct VolcengineSpeech;
impl MediaProtocol for VolcengineSpeech {
    fn id(&self) -> &'static str {
        "volcengine_speech"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Speech
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Speech(s) = request else {
            return Err(unsupported(self.id(), "speech only"));
        };
        if s.voice.trim().is_empty() {
            return Err(MediaError::Invalid(
                "volcengine speech requires a vendor voice id".into(),
            ));
        }
        let body = json!({ "model": s.model, "input": s.text, "voice": s.voice });
        Ok(post("/api/v3/contents/generations", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/api/v3/contents/generations/{task_id}"))
    }
    fn async_polling(&self) -> bool {
        false
    }
}

/// OpenAI image (t2i only).
pub struct OpenAIImage;
impl MediaProtocol for OpenAIImage {
    fn id(&self) -> &'static str {
        "openai_image"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Image
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Image(i) = request else {
            return Err(unsupported(self.id(), "image only"));
        };
        if !i.reference_image_urls.is_empty()
            || (!i.mode.is_empty() && !i.mode.eq_ignore_ascii_case("t2i"))
        {
            return Err(MediaError::Invalid(
                "openai image only supports mode t2i".into(),
            ));
        }
        let body = json!({
            "model": i.model,
            "prompt": i.prompt,
            "n": 1,
            "size": if i.size.is_empty() { "1024x1024" } else { i.size.as_str() },
        });
        Ok(post("/images/generations", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/images/generations/{task_id}"))
    }
    fn async_polling(&self) -> bool {
        false
    }
}

/// OpenAI speech.
pub struct OpenAISpeech;
impl MediaProtocol for OpenAISpeech {
    fn id(&self) -> &'static str {
        "openai_speech"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Speech
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Speech(s) = request else {
            return Err(unsupported(self.id(), "speech only"));
        };
        let mut body = json!({
            "model": s.model,
            "input": s.text,
            "voice": if s.voice.is_empty() { "alloy" } else { s.voice.as_str() },
        });
        if !s.format.is_empty() {
            body["response_format"] = json!(s.format);
        }
        Ok(post("/audio/speech", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/audio/speech/{task_id}"))
    }
    fn async_polling(&self) -> bool {
        false
    }
}

/// Alibaba DashScope speech (SpeechSynthesizer).
pub struct AlibabaSpeech;
impl MediaProtocol for AlibabaSpeech {
    fn id(&self) -> &'static str {
        "alibaba_speech"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Speech
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        let MediaRequest::Speech(s) = request else {
            return Err(unsupported(self.id(), "speech only"));
        };
        if s.voice.trim().is_empty() {
            return Err(MediaError::Invalid(
                "dashscope speech requires a vendor voice id".into(),
            ));
        }
        let body = json!({
            "model": s.model,
            "input": {
                "text": s.text,
                "voice": s.voice,
                "format": if s.format.is_empty() { "wav" } else { s.format.as_str() },
                "sample_rate": 24000,
            },
        });
        Ok(post("/api/v1/services/audio/tts/SpeechSynthesizer", body))
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/api/v1/tasks/{task_id}"))
    }
    fn async_polling(&self) -> bool {
        false
    }
}

/// Internal danmo-make native generations (image/video/audio).
pub struct DanmoMake;
impl MediaProtocol for DanmoMake {
    fn id(&self) -> &'static str {
        "danmo_make"
    }
    fn kind(&self) -> MediaKind {
        MediaKind::Video
    }
    fn create(
        &self,
        request: &MediaRequest,
        _endpoint: &MediaEndpoint,
    ) -> Result<MediaHttpRequest, MediaError> {
        match request {
            MediaRequest::Image(i) => {
                let mut body = json!({ "model": i.model, "prompt": i.prompt });
                if !i.size.is_empty() {
                    body["size"] = json!(i.size);
                }
                if !i.reference_image_urls.is_empty() {
                    body["reference_images"] = json!(i.reference_image_urls);
                }
                Ok(post("/api/images/generations", body))
            }
            MediaRequest::Video(v) => make_video(self.id(), v),
            MediaRequest::Speech(s) => {
                let mut body = json!({
                    "model": s.model,
                    "input": s.text,
                    "format": if s.format.is_empty() { "wav" } else { s.format.as_str() },
                });
                if !s.voice.is_empty() {
                    body["voice"] = json!(s.voice);
                }
                Ok(post("/api/audios/generations", body))
            }
        }
    }
    fn poll(&self, task_id: &str, _endpoint: &MediaEndpoint) -> MediaHttpRequest {
        get(format!("/api/tasks/{task_id}"))
    }
}

/// Make takes pixel size, frame count and asset-id references. First-frame
/// generation is the video edit endpoint; the frame value is a Make asset id.
fn make_video(protocol: &str, v: &VideoRequest) -> Result<MediaHttpRequest, MediaError> {
    reject_fields(
        protocol,
        &[
            (v.last_frame_image.is_some(), "last_frame"),
            (v.generate_audio, "generate_audio"),
        ],
    )?;
    check_frame_mode(protocol, v)?;
    let mut body = json!({ "model": v.model, "prompt": v.prompt });
    if !v.negative_prompt.trim().is_empty() {
        body["negative_prompt"] = json!(v.negative_prompt);
    }
    match (v.resolution.as_deref(), v.aspect_ratio.as_deref()) {
        (Some(resolution), Some(aspect)) => {
            body["size"] = json!(make_size(protocol, resolution, aspect)?);
        }
        (None, None) => {}
        _ => {
            return Err(MediaError::Invalid(format!(
                "{protocol} needs resolution and aspect_ratio together"
            )))
        }
    }
    let fps = match v.fps {
        Some(fps) if fps.fract() == 0.0 && fps >= 1.0 => Some(fps as u64),
        Some(fps) => {
            return Err(MediaError::Invalid(format!(
                "{protocol} takes a whole fps, got {fps}"
            )))
        }
        None => None,
    };
    if let Some(fps) = fps {
        body["fps"] = json!(fps);
    }
    if let Some(duration) = v.duration_sec {
        let fps = fps.ok_or_else(|| {
            MediaError::Invalid(format!("{protocol} needs fps to turn seconds into frames"))
        })?;
        // 8n+1 satisfies both the Wan (4n+1) and LTX (8n+1) frame rules.
        let steps = ((duration * fps as f64 - 1.0) / 8.0 - 1e-9).ceil().max(1.0) as u64;
        body["num_frames"] = json!(steps * 8 + 1);
    }
    if let Some(frame) = &v.first_frame_image {
        reject_fields(protocol, &[(!v.adapters.is_empty(), "adapters")])?;
        body["source_asset_id"] = json!(frame);
        return Ok(post("/api/videos/edits", body));
    }
    if !v.adapters.is_empty() {
        let adapters: Vec<Value> = v.adapters.iter().map(|id| json!({ "id": id })).collect();
        body["adapters"] = json!(adapters);
    }
    let references: Vec<Value> = v
        .reference_image_urls
        .iter()
        .map(|id| ("image", id))
        .chain(v.reference_video_url.iter().map(|id| ("video", id)))
        .chain(v.reference_audio_url.iter().map(|id| ("audio", id)))
        .map(|(kind, id)| json!({ "kind": kind, "asset_id": id }))
        .collect();
    if !references.is_empty() {
        body["media_references"] = json!(references);
    }
    Ok(post("/api/videos/generations", body))
}

/// Sides are multiples of 64, the strictest step among Make's video families.
fn make_size(protocol: &str, resolution: &str, aspect: &str) -> Result<String, MediaError> {
    let (long, short) = match resolution.to_ascii_uppercase().as_str() {
        "480P" => (832, 448),
        "720P" => (1280, 704),
        "1080P" => (1920, 1088),
        _ => return Err(unsupported(protocol, "resolution")),
    };
    let square = match short {
        448 => 640,
        704 => 960,
        _ => 1408,
    };
    Ok(match aspect {
        "16:9" => format!("{long}x{short}"),
        "9:16" => format!("{short}x{long}"),
        "1:1" => format!("{square}x{square}"),
        _ => return Err(unsupported(protocol, "aspect_ratio")),
    })
}

/// Registry preloaded with the shipped protocols.
pub fn builtin_registry() -> MediaRegistry {
    let mut registry = MediaRegistry::new();
    let protocols: Vec<Arc<dyn MediaProtocol>> = vec![
        Arc::new(MiniMaxHailuoVideo),
        Arc::new(AlibabaVideoSynthesis {
            id: "alibaba_video_synthesis",
        }),
        Arc::new(AlibabaImage),
        Arc::new(MiniMaxImage),
        Arc::new(MiniMaxSpeech),
        Arc::new(VolcengineImage),
        Arc::new(VolcengineVideo),
        Arc::new(VolcengineSpeech),
        Arc::new(OpenAIImage),
        Arc::new(OpenAISpeech),
        Arc::new(AlibabaSpeech),
        Arc::new(DanmoMake),
    ];
    for protocol in protocols {
        registry.register(protocol);
    }
    registry
}
