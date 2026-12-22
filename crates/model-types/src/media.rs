use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    #[default]
    Image,
    Video,
    Speech,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageRequest {
    pub model: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size: String,
    /// t2i (text-to-image) or i2i (image-to-image / reference).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub negative_prompt: String,
    /// Remote URLs or `data:` base64 URIs. Local assets are resolved by the caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_image_urls: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoRequest {
    pub model: String,
    pub prompt: String,
    /// First frame (image-to-video start). Remote URL or `data:` base64 URI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_frame_image: Option<String>,
    /// Last frame (first/last-frame interpolation). Remote URL or `data:` base64 URI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_frame_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub negative_prompt: String,
    /// Reference images (style/subject). Remote URLs or `data:` base64 URIs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_image_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_video_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_audio_url: Option<String>,
    /// 480P / 720P / 1080P (vendor label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// 16:9 / 9:16 / 1:1 (production intent; protocol normalizes to vendor syntax).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(default)]
    pub generate_audio: bool,
    /// Adapter (LoRA) ids the host's model needs for this request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adapters: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpeechRequest {
    pub model: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub voice: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emotion: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaTask {
    pub id: String,
    pub status: String,
    pub kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_url: Option<String>,
    #[serde(default)]
    pub raw: Value,
}

/// One vendor-priced resolution tier with its horizontal/vertical output sizes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResolutionPreset {
    pub tier: String,
    pub landscape: String,
    pub portrait: String,
}

/// Verified per-model media capability facts. Configuration-owned data, never
/// guessed from model names. The host (danmo-work) owns the catalog; the client
/// validates requests against the snapshot injected at routing time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaCapability {
    pub model_id: String,
    pub kind: MediaKind,
    #[serde(default)]
    pub first_frame: bool,
    #[serde(default)]
    pub last_frame: bool,
    #[serde(default)]
    pub reference_image: bool,
    #[serde(default)]
    pub reference_video: bool,
    #[serde(default)]
    pub reference_audio: bool,
    #[serde(default)]
    pub native_audio: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_duration_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_sec: Option<f64>,
    /// Discrete clip lengths, for models that only accept fixed tiers (e.g. 5 or 10).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duration_options_sec: Vec<f64>,
    /// First/last-frame requests take their aspect ratio from the frame image,
    /// so an explicit `aspect_ratio` is rejected or ignored by the vendor.
    #[serde(default)]
    pub first_frame_sets_aspect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_reference_images: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_resolutions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolution_presets: Vec<ResolutionPreset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fps: Vec<f64>,
}

impl ImageRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.model.trim().is_empty() {
            return Err("image model id is required".into());
        }
        if self.prompt.trim().is_empty() {
            return Err("image prompt is required".into());
        }
        Ok(())
    }
}

impl VideoRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.model.trim().is_empty() {
            return Err("video model id is required".into());
        }
        if self.prompt.trim().is_empty() {
            return Err("video prompt is required".into());
        }
        if let Some(duration) = self.duration_sec {
            if !duration.is_finite() || duration <= 0.0 {
                return Err("video duration must be a positive finite number".into());
            }
        }
        Ok(())
    }

    /// Fail-loud validation against a verified capability snapshot.
    pub fn validate_capability(&self, cap: &MediaCapability) -> Result<(), String> {
        if self.first_frame_image.is_some() && !cap.first_frame {
            return Err(format!(
                "model {} does not support first_frame",
                cap.model_id
            ));
        }
        if self.last_frame_image.is_some() && !cap.last_frame {
            return Err(format!(
                "model {} does not support last_frame",
                cap.model_id
            ));
        }
        if !self.reference_image_urls.is_empty() && !cap.reference_image {
            return Err(format!(
                "model {} does not support reference_image",
                cap.model_id
            ));
        }
        if self.reference_video_url.is_some() && !cap.reference_video {
            return Err(format!(
                "model {} does not support reference_video",
                cap.model_id
            ));
        }
        if self.reference_audio_url.is_some() && !cap.reference_audio {
            return Err(format!(
                "model {} does not support reference_audio",
                cap.model_id
            ));
        }
        if self.generate_audio && !cap.native_audio {
            return Err(format!(
                "model {} does not support native audio",
                cap.model_id
            ));
        }
        if let (Some(duration), Some(min)) = (self.duration_sec, cap.min_duration_sec) {
            if duration < min {
                return Err(format!(
                    "duration {duration}s is below model {} min {min}s",
                    cap.model_id
                ));
            }
        }
        if let (Some(duration), Some(max)) = (self.duration_sec, cap.max_duration_sec) {
            if duration > max {
                return Err(format!(
                    "duration {duration}s exceeds model {} max {max}s",
                    cap.model_id
                ));
            }
        }
        if let Some(duration) = self.duration_sec {
            if !cap.duration_options_sec.is_empty()
                && !cap
                    .duration_options_sec
                    .iter()
                    .any(|option| (option - duration).abs() < 1e-6)
            {
                return Err(format!(
                    "duration {duration}s is not one of model {} tiers {:?}",
                    cap.model_id, cap.duration_options_sec
                ));
            }
        }
        if let Some(resolution) = &self.resolution {
            if !cap.supported_resolutions.is_empty()
                && !cap
                    .supported_resolutions
                    .iter()
                    .any(|tier| tier.eq_ignore_ascii_case(resolution))
            {
                return Err(format!(
                    "model {} does not support resolution {resolution}",
                    cap.model_id
                ));
            }
        }
        if let Some(max_refs) = cap.max_reference_images {
            if self.reference_image_urls.len() > max_refs {
                return Err(format!(
                    "too many reference images ({} > {max_refs})",
                    self.reference_image_urls.len()
                ));
            }
        }
        Ok(())
    }
}

impl MediaCapability {
    /// Smallest clip length the model can generate that covers `planned` seconds.
    /// The caller trims the clip back to `planned`, so this only rounds up.
    pub fn generation_duration(&self, planned: f64) -> Result<f64, String> {
        if !planned.is_finite() || planned <= 0.0 {
            return Err("planned duration must be a positive finite number".into());
        }
        if !self.duration_options_sec.is_empty() {
            return self
                .duration_options_sec
                .iter()
                .copied()
                .filter(|option| *option + 1e-6 >= planned)
                .min_by(f64::total_cmp)
                .ok_or_else(|| {
                    format!(
                        "planned {planned}s exceeds every model {} duration tier {:?}",
                        self.model_id, self.duration_options_sec
                    )
                });
        }
        let mut seconds = (planned - 1e-6).ceil();
        if let Some(min) = self.min_duration_sec {
            seconds = seconds.max(min);
        }
        if let Some(max) = self.max_duration_sec {
            if seconds > max {
                return Err(format!(
                    "planned {planned}s exceeds model {} max {max}s",
                    self.model_id
                ));
            }
        }
        Ok(seconds)
    }
}

impl SpeechRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.model.trim().is_empty() {
            return Err("speech model id is required".into());
        }
        if self.text.trim().is_empty() {
            return Err("speech text is required".into());
        }
        Ok(())
    }
}
