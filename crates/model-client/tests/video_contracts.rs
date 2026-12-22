//! Exact request bodies per video protocol: a field the caller sets either
//! reaches the wire or the request fails before anything is sent.
#![cfg(feature = "media")]

use model_client::{builtin_registry, EndpointFlavor, MediaClient, MediaEndpoint, MediaError};
use model_types::{MediaCapability, MediaKind, VideoRequest};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer, protocol_id: &str) -> MediaClient {
    MediaClient::builder(
        MediaEndpoint {
            protocol_id: protocol_id.into(),
            base_url: server.uri(),
            api_key: "test-key".into(),
            flavor: EndpointFlavor::Native,
        },
        &builtin_registry(),
    )
    .unwrap()
    .build()
    .unwrap()
}

async fn sent_body(protocol_id: &str, route: &str, request: VideoRequest) -> Value {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "task_id": "t_1" })))
        .mount(&server)
        .await;
    let task = client(&server, protocol_id)
        .create_video(request)
        .await
        .unwrap();
    assert_eq!(task.id, "t_1");
    let requests = server.received_requests().await.unwrap();
    serde_json::from_slice(&requests[0].body).unwrap()
}

async fn rejected(protocol_id: &str, request: VideoRequest) -> MediaError {
    let server = MockServer::start().await;
    let error = client(&server, protocol_id)
        .create_video(request)
        .await
        .unwrap_err();
    assert!(server.received_requests().await.unwrap().is_empty());
    error
}

fn reference_request(model: &str) -> VideoRequest {
    VideoRequest {
        model: model.into(),
        prompt: "图1 走进病房".into(),
        duration_sec: Some(5.0),
        reference_image_urls: vec!["https://x/scene.png".into(), "https://x/cast.png".into()],
        reference_video_url: Some("https://x/guide.mp4".into()),
        resolution: Some("720P".into()),
        aspect_ratio: Some("9:16".into()),
        generate_audio: false,
        ..Default::default()
    }
}

fn frame_request(model: &str) -> VideoRequest {
    VideoRequest {
        model: model.into(),
        prompt: "她转身".into(),
        duration_sec: Some(6.0),
        first_frame_image: Some("https://x/a.png".into()),
        last_frame_image: Some("https://x/b.png".into()),
        resolution: Some("720P".into()),
        generate_audio: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn volcengine_reference_request_carries_every_field() {
    let body = sent_body(
        "volcengine_video",
        "/api/v3/contents/generations/tasks",
        reference_request("doubao-seedance-2-0-260128"),
    )
    .await;
    assert_eq!(
        body,
        json!({
            "model": "doubao-seedance-2-0-260128",
            "content": [
                { "type": "text", "text": "图1 走进病房" },
                { "type": "image_url", "image_url": { "url": "https://x/scene.png" }, "role": "reference_image" },
                { "type": "image_url", "image_url": { "url": "https://x/cast.png" }, "role": "reference_image" },
                { "type": "video_url", "video_url": { "url": "https://x/guide.mp4" }, "role": "reference_video" }
            ],
            "resolution": "720p",
            "ratio": "9:16",
            "duration": 5,
            "generate_audio": false
        })
    );
}

#[tokio::test]
async fn volcengine_frames_use_frame_roles_and_exclude_references() {
    let body = sent_body(
        "volcengine_video",
        "/api/v3/contents/generations/tasks",
        frame_request("seedance"),
    )
    .await;
    assert_eq!(body["content"][1]["role"], "first_frame");
    assert_eq!(body["content"][2]["role"], "last_frame");
    assert_eq!(body["duration"], 6);
    assert_eq!(body["generate_audio"], true);
    assert!(body.get("ratio").is_none());

    let mut mixed = frame_request("seedance");
    mixed.reference_image_urls = vec!["https://x/r.png".into()];
    assert!(rejected("volcengine_video", mixed)
        .await
        .to_string()
        .contains("cannot mix"));
}

#[tokio::test]
async fn volcengine_rejects_what_it_cannot_carry() {
    let mut fps = reference_request("seedance");
    fps.fps = Some(24.0);
    assert!(rejected("volcengine_video", fps)
        .await
        .to_string()
        .contains("fps"));
    let mut adapters = reference_request("seedance");
    adapters.adapters = vec!["lora".into()];
    assert!(rejected("volcengine_video", adapters)
        .await
        .to_string()
        .contains("adapters"));
    let mut fractional = reference_request("seedance");
    fractional.duration_sec = Some(4.5);
    assert!(rejected("volcengine_video", fractional)
        .await
        .to_string()
        .contains("whole seconds"));
}

#[tokio::test]
async fn minimax_reference_request_carries_every_field() {
    let body = sent_body(
        "minimax_hailuo_video",
        "/v2/video_generation",
        reference_request("MiniMax-H3"),
    )
    .await;
    assert_eq!(body["model"], "MiniMax-H3");
    assert_eq!(body["resolution"], "720P");
    assert_eq!(body["ratio"], "9:16");
    assert_eq!(body["duration"], 5);
    assert_eq!(body["generate_audio"], false);
    assert_eq!(body["content"].as_array().unwrap().len(), 4);
    assert_eq!(body["content"][1]["role"], "reference_image");
    assert_eq!(body["content"][3]["role"], "reference_video");
}

#[tokio::test]
async fn minimax_frames_take_ratio_from_the_image() {
    let body = sent_body(
        "minimax_hailuo_video",
        "/v2/video_generation",
        frame_request("MiniMax-H3"),
    )
    .await;
    assert_eq!(body["content"][1]["role"], "first_frame");
    assert!(body.get("ratio").is_none());

    let mut with_ratio = frame_request("MiniMax-H3");
    with_ratio.aspect_ratio = Some("9:16".into());
    assert!(rejected("minimax_hailuo_video", with_ratio)
        .await
        .to_string()
        .contains("frame image"));

    let mut negative = reference_request("MiniMax-H3");
    negative.negative_prompt = "模糊".into();
    assert!(rejected("minimax_hailuo_video", negative)
        .await
        .to_string()
        .contains("negative_prompt"));

    let mut no_ratio = reference_request("MiniMax-H3");
    no_ratio.reference_image_urls.clear();
    no_ratio.reference_video_url = None;
    no_ratio.aspect_ratio = None;
    assert!(rejected("minimax_hailuo_video", no_ratio)
        .await
        .to_string()
        .contains("aspect ratio"));
}

#[tokio::test]
async fn minimax_v2_poll_reads_the_nested_task() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/query/video_generation/t_9"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task": { "id": "t_9", "status": "succeeded", "content": { "url": "https://cdn/x.mp4" } }
        })))
        .mount(&server)
        .await;
    let task = client(&server, "minimax_hailuo_video")
        .get_task("t_9")
        .await
        .unwrap();
    assert_eq!(task.status, "succeeded");
    assert_eq!(task.result_url.as_deref(), Some("https://cdn/x.mp4"));
}

#[tokio::test]
async fn alibaba_reference_request_carries_every_field() {
    let body = sent_body(
        "alibaba_video_synthesis",
        "/api/v1/services/aigc/video-generation/video-synthesis",
        reference_request("wan3.0-video"),
    )
    .await;
    assert_eq!(
        body,
        json!({
            "model": "wan3.0-video",
            "input": {
                "prompt": "图1 走进病房",
                "media": [
                    { "type": "reference_image", "url": "https://x/scene.png" },
                    { "type": "reference_image", "url": "https://x/cast.png" },
                    { "type": "reference_video", "url": "https://x/guide.mp4" }
                ]
            },
            "parameters": { "resolution": "720P", "ratio": "9:16", "duration": 5, "audio": false }
        })
    );
    let mut negative = reference_request("wan3.0-video");
    negative.negative_prompt = "模糊".into();
    assert!(rejected("alibaba_video_synthesis", negative)
        .await
        .to_string()
        .contains("negative_prompt"));
}

#[tokio::test]
async fn make_reference_request_uses_size_frames_and_asset_ids() {
    let body = sent_body(
        "danmo_make",
        "/api/videos/generations",
        VideoRequest {
            model: "ltx-2.5-distilled".into(),
            prompt: "walk".into(),
            duration_sec: Some(5.0),
            fps: Some(24.0),
            reference_image_urls: vec!["fas_scene".into(), "fas_cast".into()],
            adapters: vec!["ltx25-msr-lora".into()],
            resolution: Some("720P".into()),
            aspect_ratio: Some("9:16".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        body,
        json!({
            "model": "ltx-2.5-distilled",
            "prompt": "walk",
            "size": "704x1280",
            "fps": 24,
            "num_frames": 121,
            "media_references": [
                { "kind": "image", "asset_id": "fas_scene" },
                { "kind": "image", "asset_id": "fas_cast" }
            ],
            "adapters": [{ "id": "ltx25-msr-lora" }]
        })
    );
}

#[tokio::test]
async fn make_first_frame_goes_to_the_edit_endpoint() {
    let body = sent_body(
        "danmo_make",
        "/api/videos/edits",
        VideoRequest {
            model: "wan-2.2-i2v-14b".into(),
            prompt: "turn".into(),
            duration_sec: Some(3.0),
            fps: Some(16.0),
            first_frame_image: Some("fas_frame".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(body["source_asset_id"], "fas_frame");
    assert_eq!(body["num_frames"], 49);

    let audio = VideoRequest {
        model: "wan".into(),
        prompt: "p".into(),
        generate_audio: true,
        ..Default::default()
    };
    assert!(rejected("danmo_make", audio)
        .await
        .to_string()
        .contains("generate_audio"));
    let no_fps = VideoRequest {
        model: "wan".into(),
        prompt: "p".into(),
        duration_sec: Some(3.0),
        ..Default::default()
    };
    assert!(rejected("danmo_make", no_fps)
        .await
        .to_string()
        .contains("fps"));
}

#[test]
fn generation_duration_rounds_up_to_what_the_model_accepts() {
    let range = MediaCapability {
        model_id: "range".into(),
        kind: MediaKind::Video,
        min_duration_sec: Some(4.0),
        max_duration_sec: Some(15.0),
        ..Default::default()
    };
    assert_eq!(range.generation_duration(2.5).unwrap(), 4.0);
    assert_eq!(range.generation_duration(5.0).unwrap(), 5.0);
    assert_eq!(range.generation_duration(5.2).unwrap(), 6.0);
    assert!(range.generation_duration(15.5).is_err());

    let tiers = MediaCapability {
        model_id: "tiers".into(),
        duration_options_sec: vec![10.0, 5.0],
        ..Default::default()
    };
    assert_eq!(tiers.generation_duration(3.0).unwrap(), 5.0);
    assert_eq!(tiers.generation_duration(7.0).unwrap(), 10.0);
    assert!(tiers.generation_duration(11.0).is_err());
}

#[test]
fn capability_checks_duration_tiers_and_resolution() {
    let cap = MediaCapability {
        model_id: "m".into(),
        kind: MediaKind::Video,
        min_duration_sec: Some(4.0),
        duration_options_sec: vec![5.0, 10.0],
        supported_resolutions: vec!["720p".into()],
        ..Default::default()
    };
    let ok = VideoRequest {
        model: "m".into(),
        prompt: "p".into(),
        duration_sec: Some(5.0),
        resolution: Some("720P".into()),
        ..Default::default()
    };
    assert!(ok.validate_capability(&cap).is_ok());
    for bad in [
        VideoRequest {
            duration_sec: Some(3.0),
            ..ok.clone()
        },
        VideoRequest {
            duration_sec: Some(7.0),
            ..ok.clone()
        },
        VideoRequest {
            resolution: Some("1080P".into()),
            ..ok.clone()
        },
    ] {
        assert!(bad.validate_capability(&cap).is_err());
    }
}
