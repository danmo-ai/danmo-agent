#![cfg(feature = "media")]

use model_client::{builtin_registry, EndpointFlavor, MediaClient, MediaEndpoint, MediaRegistry};
use model_types::{ImageRequest, MediaCapability, MediaKind, SpeechRequest, VideoRequest};
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn endpoint(protocol_id: &str, server: &MockServer) -> MediaEndpoint {
    MediaEndpoint {
        protocol_id: protocol_id.into(),
        base_url: server.uri(),
        api_key: "test-key".into(),
        flavor: EndpointFlavor::Native,
    }
}

fn client(server: &MockServer, protocol_id: &str) -> MediaClient {
    MediaClient::builder(endpoint(protocol_id, server), &builtin_registry())
        .unwrap()
        .build()
        .unwrap()
}

#[tokio::test]
async fn make_image_posts_native_generations() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": "img_1", "status": "queued"
        })))
        .mount(&server)
        .await;
    let task = client(&server, "danmo_make")
        .create_image(ImageRequest {
            model: "flux".into(),
            prompt: "a lantern".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.id, "img_1");
}

#[tokio::test]
async fn volcengine_image_sends_reference_images() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/images/generations"))
        .and(body_partial_json(json!({
            "image": ["data:image/png;base64,abc"]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "url": "https://x/still.png" }]
        })))
        .mount(&server)
        .await;
    client(&server, "volcengine_image")
        .create_image(ImageRequest {
            model: "doubao-seedream-4-0".into(),
            prompt: "same room at dusk".into(),
            mode: "i2i".into(),
            reference_image_urls: vec!["data:image/png;base64,abc".into()],
            ..Default::default()
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn qwen_image_reference_uses_multimodal_generation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/api/v1/services/aigc/multimodal-generation/generation",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "output": { "task_id": "img_ref" }
        })))
        .mount(&server)
        .await;
    let task = client(&server, "alibaba_image")
        .create_image(ImageRequest {
            model: "qwen-image-3.0-pro".into(),
            prompt: "same room at dusk".into(),
            mode: "i2i".into(),
            reference_image_urls: vec!["data:image/png;base64,abc".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.id, "img_ref");
}

#[tokio::test]
async fn qwen_image_t2i_uses_text2image_without_name_guessing() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/services/aigc/text2image/image-synthesis"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "output": { "task_id": "img_t2i" }
        })))
        .mount(&server)
        .await;
    // A brand-new model name still routes by mode, not by prefix.
    let task = client(&server, "alibaba_image")
        .create_image(ImageRequest {
            model: "qwen-image-9.9-future".into(),
            prompt: "a lantern".into(),
            mode: "t2i".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.id, "img_t2i");
}

#[tokio::test]
async fn wan3_video_sends_async_header_and_media_list() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/api/v1/services/aigc/video-generation/video-synthesis",
        ))
        .and(header("X-DashScope-Async", "enable"))
        .and(body_partial_json(json!({
            "model": "wan3.0-video",
            "input": { "media": [ { "type": "first_frame", "url": "https://x/a.png" } ] }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "output": { "task_id": "v_3", "task_status": "PENDING" }
        })))
        .mount(&server)
        .await;
    let task = client(&server, "alibaba_video_synthesis")
        .create_video(VideoRequest {
            model: "wan3.0-video".into(),
            prompt: "walk".into(),
            first_frame_image: Some("https://x/a.png".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.id, "v_3");
    assert_eq!(task.status, "PENDING");
}

#[tokio::test]
async fn happywan_sends_typed_media_list_and_ratio() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/api/v1/services/aigc/video-generation/video-synthesis",
        ))
        .and(header("X-DashScope-Async", "enable"))
        .and(body_partial_json(json!({
            "model": "happywan",
            "input": { "prompt": "walk", "media": [
                { "type": "first_frame", "url": "https://x/a.png" },
                { "type": "reference_image", "url": "https://x/r.png" }
            ]},
            "parameters": { "ratio": "16:9", "duration": 5, "resolution": "1080P" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "output": { "task_id": "hw_1", "task_status": "PENDING" }
        })))
        .mount(&server)
        .await;
    let task = client(&server, "alibaba_video_synthesis")
        .create_video(VideoRequest {
            model: "happywan".into(),
            prompt: "walk".into(),
            first_frame_image: Some("https://x/a.png".into()),
            reference_image_urls: vec!["https://x/r.png".into()],
            aspect_ratio: Some("16:9".into()),
            duration_sec: Some(5.0),
            resolution: Some("1080P".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.id, "hw_1");
}

#[tokio::test]
async fn unknown_protocol_fails_loud() {
    let server = MockServer::start().await;
    let error = match MediaClient::builder(endpoint("not-a-protocol", &server), &builtin_registry())
    {
        Err(error) => error,
        Ok(_) => panic!("expected unknown protocol error"),
    };
    assert!(error.to_string().contains("unknown media protocol"));
}

#[tokio::test]
async fn speech_requires_voice_for_volcengine() {
    let server = MockServer::start().await;
    let error = client(&server, "volcengine_speech")
        .create_speech(SpeechRequest {
            model: "doubao-seed-audio".into(),
            text: "你好".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("voice"));
}

#[tokio::test]
async fn minimax_speech_asks_for_a_url_and_reads_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/t2a_v2"))
        .and(body_partial_json(json!({ "output_format": "url" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "audio": "https://x/line.mp3", "status": 2 },
            "base_resp": { "status_code": 0, "status_msg": "success" }
        })))
        .mount(&server)
        .await;
    let task = client(&server, "minimax_speech")
        .create_speech(SpeechRequest {
            model: "speech-02-hd".into(),
            text: "别走".into(),
            voice: "female-shaonv".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.result_url.as_deref(), Some("https://x/line.mp3"));
    assert_eq!(task.status, "completed");
}

#[tokio::test]
async fn openai_speech_returns_the_audio_body_as_a_data_url() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/audio/speech"))
        .and(body_partial_json(json!({ "response_format": "wav" })))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"RIFF".to_vec(), "audio/wav"))
        .mount(&server)
        .await;
    let task = client(&server, "openai_speech")
        .create_speech(SpeechRequest {
            model: "tts-1".into(),
            text: "hello".into(),
            voice: "alloy".into(),
            format: "wav".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        task.result_url.as_deref(),
        Some("data:audio/wav;base64,UklGRg==")
    );
    assert_eq!(task.status, "completed");
}

#[tokio::test]
async fn missing_cloud_key_fails_loud() {
    let server = MockServer::start().await;
    let mut ep = endpoint("openai_image", &server);
    ep.api_key = String::new();
    let client = MediaClient::builder(ep, &builtin_registry())
        .unwrap()
        .build()
        .unwrap();
    let error = client
        .create_image(ImageRequest {
            model: "gpt-image-1".into(),
            prompt: "still".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("API key"));
}

#[test]
fn capability_validation_fails_loud() {
    let cap = MediaCapability {
        model_id: "wan3.0-video".into(),
        kind: MediaKind::Video,
        first_frame: true,
        last_frame: false,
        reference_video: true,
        max_duration_sec: Some(10.0),
        ..Default::default()
    };
    let ok = VideoRequest {
        model: "wan3.0-video".into(),
        prompt: "walk".into(),
        first_frame_image: Some("https://x/a.png".into()),
        duration_sec: Some(5.0),
        ..Default::default()
    };
    assert!(ok.validate_capability(&cap).is_ok());
    let too_long = VideoRequest {
        duration_sec: Some(30.0),
        ..ok.clone()
    };
    assert!(too_long.validate_capability(&cap).is_err());
    let last_frame = VideoRequest {
        last_frame_image: Some("https://x/b.png".into()),
        ..ok.clone()
    };
    assert!(last_frame.validate_capability(&cap).is_err());
}

#[test]
fn registry_lists_named_protocols() {
    let registry: MediaRegistry = builtin_registry();
    let ids = registry.ids();
    assert!(ids.contains(&"minimax_hailuo_video".to_string()));
    assert!(ids.contains(&"alibaba_video_synthesis".to_string()));
    assert!(ids.contains(&"alibaba_image".to_string()));
    // One wire protocol serves wan3.0 and happywan; the model id is request data.
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with("alibaba_video"))
            .count(),
        1
    );
}
