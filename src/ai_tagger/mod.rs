pub mod custom_models;
pub mod downloader;
pub mod external;
pub mod frames;
pub mod jobs;
pub mod model_config;
pub mod preprocess;
pub mod runtime;

use crate::error::{AppError, AppResult};
use crate::settings::Settings;
use globset::{GlobBuilder, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub use downloader::DownloadTask;
pub use external::{ExternalSettings, DEFAULT_FRAME_MAX_SIDE as DEFAULT_EXTERNAL_FRAME_MAX_SIDE};
pub use runtime::AiTaggerState;

pub const MODEL_NAME: &str = "pixai-tagger-v1.0";
pub const MODEL_REPO: &str = "nocturna/pixai-tagger-v1.0-onnx";
pub const MODEL_FILES: [&str; 2] = ["config.json", "model.onnx"];
pub const MODEL_SIZE_BYTES: u64 = 982_084_976 + 693_918;
pub const MODEL_SIZE_MB: u64 = MODEL_SIZE_BYTES / (1024 * 1024);
pub const INPUT_SIZE: u32 = 1008;
#[allow(dead_code)]
pub const NUM_CLASSES: usize = 30_877;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaggerSettings {
    pub general_threshold: f64,
    pub character_threshold: f64,
    pub copyright_threshold: f64,
    pub style_threshold: f64,
    pub meta_threshold: f64,
    pub rating_threshold: f64,
    pub model_name: String,
    pub blacklisted_tags: Vec<String>,
    pub blacklisted_categories: Vec<String>,
    pub model_settings: BTreeMap<String, Value>,
    pub multi_frame_enabled: bool,
    pub multi_frame_max_frames: u32,
    pub multi_frame_consistency: u32,
    pub external: ExternalSettings,
}

impl Default for TaggerSettings {
    fn default() -> Self {
        Self {
            general_threshold: 0.17,
            character_threshold: 0.27,
            copyright_threshold: 0.24,
            style_threshold: 0.15,
            meta_threshold: 0.17,
            rating_threshold: 0.41,
            model_name: MODEL_NAME.into(),
            blacklisted_tags: Vec::new(),
            blacklisted_categories: Vec::new(),
            model_settings: BTreeMap::new(),
            multi_frame_enabled: true,
            multi_frame_max_frames: 12,
            multi_frame_consistency: 30,
            external: ExternalSettings::default(),
        }
    }
}

impl TaggerSettings {
    pub fn from_settings(settings: &Settings) -> Self {
        settings
            .extra
            .get("wd_tagger")
            .or_else(|| settings.extra.get("ai_tagger"))
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default()
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn apply_update(&mut self, update: TaggerSettingsUpdate) -> AppResult<()> {
        if let Some(value) = update.general_threshold {
            self.general_threshold = clamp_threshold(value);
        }
        if let Some(value) = update.character_threshold {
            self.character_threshold = clamp_threshold(value);
        }
        if let Some(value) = update.copyright_threshold {
            self.copyright_threshold = clamp_threshold(value);
        }
        if let Some(value) = update.style_threshold {
            self.style_threshold = clamp_threshold(value);
        }
        if let Some(value) = update.meta_threshold {
            self.meta_threshold = clamp_threshold(value);
        }
        if let Some(value) = update.rating_threshold {
            self.rating_threshold = clamp_threshold(value);
        }
        if let Some(value) = update.external {
            self.external = external::merge_external_settings(&self.external, &value)
                .map_err(|error| error.into_app_error())?;
        }
        if let Some(value) = update.model_name {
            // An active external configuration owns model selection; keep the
            // local model untouched so toggling external mode never loses it.
            // Custom model identifiers are validated against disk in the route.
            if !self.external.enabled
                && value != MODEL_NAME
                && !value.starts_with(custom_models::CUSTOM_MODEL_PREFIX)
            {
                return Err(AppError::BadRequest(format!(
                    "Unknown model: {value}. Only {MODEL_NAME} and uploaded custom models are supported."
                )));
            }
            if !self.external.enabled {
                self.model_name = value;
            }
        }
        if let Some(value) = update.blacklisted_tags {
            self.blacklisted_tags = value;
        }
        if let Some(value) = update.blacklisted_categories {
            self.blacklisted_categories = value;
        }
        if let Some(value) = update.multi_frame_enabled {
            self.multi_frame_enabled = value;
        }
        if let Some(value) = update.multi_frame_max_frames {
            self.multi_frame_max_frames = frames::clamp_multi_frame_max_frames(value);
        }
        if let Some(value) = update.multi_frame_consistency {
            self.multi_frame_consistency = frames::clamp_multi_frame_consistency(value);
        }
        Ok(())
    }
}

fn clamp_threshold(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    value.round4().clamp(0.0, 1.0)
}

trait Round4 {
    fn round4(self) -> Self;
}

impl Round4 for f64 {
    fn round4(self) -> Self {
        (self * 10_000.0).round() / 10_000.0
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TaggerSettingsUpdate {
    pub general_threshold: Option<f64>,
    pub character_threshold: Option<f64>,
    pub copyright_threshold: Option<f64>,
    pub style_threshold: Option<f64>,
    pub meta_threshold: Option<f64>,
    pub rating_threshold: Option<f64>,
    pub model_name: Option<String>,
    pub blacklisted_tags: Option<Vec<String>>,
    pub blacklisted_categories: Option<Vec<String>>,
    pub multi_frame_enabled: Option<bool>,
    pub multi_frame_max_frames: Option<i64>,
    pub multi_frame_consistency: Option<i64>,
    /// Partial inference-config overrides for the selected local/external model.
    pub inference_config: Option<Value>,
    /// Partial external-settings object; `api_key: "***"` preserves the stored key.
    pub external: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PredictedTag {
    pub name: String,
    pub category: String,
    pub confidence: f32,
    pub rating: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PredictTagsResponse {
    pub media_id: i64,
    pub tags: Vec<PredictedTag>,
    pub model_used: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PredictRequest {
    pub general_threshold: f64,
    pub character_threshold: f64,
    pub copyright_threshold: f64,
    pub style_threshold: f64,
    pub meta_threshold: f64,
    pub rating_threshold: f64,
    pub hide_rating_tags: bool,
    pub character_tags_first: bool,
    pub model_name: String,
}

impl Default for PredictRequest {
    fn default() -> Self {
        let settings = TaggerSettings::default();
        Self {
            general_threshold: settings.general_threshold,
            character_threshold: settings.character_threshold,
            copyright_threshold: settings.copyright_threshold,
            style_threshold: settings.style_threshold,
            meta_threshold: settings.meta_threshold,
            rating_threshold: settings.rating_threshold,
            hide_rating_tags: true,
            character_tags_first: true,
            model_name: settings.model_name,
        }
    }
}

impl PredictRequest {
    pub fn merge_settings(&mut self, settings: &TaggerSettings) {
        // Request defaults are filled by serde. The frontend only sends fields it
        // owns, so explicit values always win; missing values use model defaults.
        self.general_threshold = clamp_threshold(self.general_threshold);
        self.character_threshold = clamp_threshold(self.character_threshold);
        self.copyright_threshold = clamp_threshold(self.copyright_threshold);
        self.style_threshold = clamp_threshold(self.style_threshold);
        self.meta_threshold = clamp_threshold(self.meta_threshold);
        self.rating_threshold = clamp_threshold(self.rating_threshold);
        if self.model_name.is_empty() {
            self.model_name = settings.model_name.clone();
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct BatchPredictRequest {
    pub media_ids: Vec<i64>,
    #[serde(flatten)]
    pub options: PredictRequest,
}

#[derive(Debug, Clone)]
pub struct TagData {
    pub names: Vec<String>,
    categories: BTreeMap<String, Vec<usize>>,
}

impl TagData {
    pub fn from_parts(names: Vec<String>, category_names: Vec<String>) -> AppResult<Self> {
        if names.is_empty() || !names.iter().any(|name| !name.trim().is_empty()) {
            return Err(AppError::BadRequest(
                "Label file contains no valid tags".into(),
            ));
        }
        let mut categories: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, name) in names.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            let category = category_names
                .get(index)
                .cloned()
                .unwrap_or_else(|| "general".into());
            let category = normalize_category(&category);
            let category = match category.as_str() {
                "general" | "character" | "copyright" | "artist" | "meta" | "rating" => category,
                _ => "general".into(),
            };
            categories.entry(category).or_default().push(index);
        }
        Ok(Self { names, categories })
    }

    pub fn num_labels(&self) -> usize {
        self.names.len()
    }

    pub fn from_config(config: &Value) -> AppResult<Self> {
        let names = config
            .get("tags")
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::Internal("Model config is missing tags".into()))?
            .iter()
            .map(|tag| {
                tag.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                    AppError::Internal("Model config contains a non-string tag".into())
                })
            })
            .collect::<AppResult<Vec<_>>>()?;
        let name_count = names.len();
        if name_count == 0 {
            return Err(AppError::Internal("Model config has no tags".into()));
        }

        let splits = config
            .get("tags_split")
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::Internal("Model config is missing tags_split".into()))?;
        let mut categories = BTreeMap::new();
        let mut offset = 0_usize;
        for split in splits {
            let pair = split
                .as_array()
                .ok_or_else(|| AppError::Internal("Invalid tags_split entry".into()))?;
            if pair.len() != 2 {
                return Err(AppError::Internal("Invalid tags_split entry".into()));
            }
            let name = pair[0]
                .as_str()
                .ok_or_else(|| AppError::Internal("Invalid tags_split category".into()))?;
            let count = pair[1]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| AppError::Internal("Invalid tags_split count".into()))?;
            let end = offset
                .checked_add(count)
                .ok_or_else(|| AppError::Internal("tags_split overflow".into()))?;
            if end > name_count {
                return Err(AppError::Internal(format!(
                    "tags_split covers more tags than the model defines ({name_count})"
                )));
            }
            categories.insert(normalize_category(name), (offset..end).collect());
            offset = end;
        }
        if offset != name_count {
            return Err(AppError::Internal(format!(
                "tags_split covers {offset} tags, expected {name_count}"
            )));
        }
        Ok(Self { names, categories })
    }

    pub fn extract(
        &self,
        scores: &[f32],
        request: &PredictRequest,
        blacklist: &TagBlacklist,
    ) -> Vec<PredictedTag> {
        let mut best: HashMap<String, PredictedTag> = HashMap::new();
        for (category, indices) in &self.categories {
            if category == "rating" && request.hide_rating_tags {
                continue;
            }
            let threshold = match category.as_str() {
                "character" => request.character_threshold,
                "copyright" => request.copyright_threshold,
                "artist" => request.style_threshold,
                "meta" => request.meta_threshold,
                "rating" => request.rating_threshold,
                _ => request.general_threshold,
            };
            for index in indices.iter().copied() {
                let Some(score) = scores.get(index).copied() else {
                    continue;
                };
                if !score.is_finite() || (score as f64) < threshold {
                    continue;
                }
                let Some(name) = self.names.get(index) else {
                    continue;
                };
                if blacklist.matches(category, name) {
                    continue;
                }
                let key = name.to_lowercase();
                let candidate = PredictedTag {
                    name: name.clone(),
                    category: category.clone(),
                    confidence: score,
                    rating: "none".into(),
                };
                match best.get(&key) {
                    Some(existing) if existing.confidence >= score => {}
                    _ => {
                        best.insert(key, candidate);
                    }
                }
            }
        }

        let mut tags: Vec<_> = best.into_values().collect();
        if request.character_tags_first {
            let order = |tag: &PredictedTag| match tag.category.as_str() {
                "character" => 0,
                "copyright" => 1,
                "artist" => 2,
                "general" => 3,
                "meta" => 4,
                "rating" => 5,
                _ => 6,
            };
            tags.sort_by(|a, b| {
                order(a)
                    .cmp(&order(b))
                    .then_with(|| b.confidence.total_cmp(&a.confidence))
                    .then_with(|| a.name.cmp(&b.name))
            });
        } else {
            tags.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| a.name.cmp(&b.name))
            });
        }
        tags
    }
}

pub fn normalize_category(category: &str) -> String {
    match category.trim().to_lowercase().as_str() {
        "style" => "artist".into(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct TagBlacklist {
    categories: Vec<String>,
    patterns: globset::GlobSet,
}

impl TagBlacklist {
    pub fn new(settings: &TaggerSettings) -> Self {
        let mut builder = GlobSetBuilder::new();
        for pattern in &settings.blacklisted_tags {
            if let Ok(glob) = GlobBuilder::new(pattern)
                .case_insensitive(true)
                .literal_separator(false)
                .build()
            {
                builder.add(glob);
            }
        }
        Self {
            categories: settings
                .blacklisted_categories
                .iter()
                .map(|category| normalize_category(category))
                .collect(),
            patterns: builder.build().unwrap_or_default(),
        }
    }

    pub fn matches(&self, category: &str, name: &str) -> bool {
        self.categories.iter().any(|item| item == category) || self.patterns.is_match(name)
    }
}

pub struct RuntimeInner {
    pub models_dir: PathBuf,
    pub runtime: std::sync::Mutex<runtime::RuntimeState>,
    pub downloads: std::sync::Mutex<HashMap<String, DownloadTask>>,
}

impl RuntimeInner {
    pub fn model_dir(&self) -> PathBuf {
        self.models_dir.join(MODEL_NAME)
    }

    pub fn is_downloaded(&self) -> bool {
        MODEL_FILES
            .iter()
            .all(|name| self.model_dir().join(name).is_file())
    }

    pub fn is_downloading(&self) -> bool {
        self.downloads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(MODEL_NAME)
    }
}

pub fn new_state(data_dir: PathBuf) -> AiTaggerState {
    AiTaggerState::new(data_dir.join("models"))
}

pub fn idle_timeout() -> Duration {
    let seconds = std::env::var("BLOMBOORU_AI_TAGGER_IDLE_TIMEOUT")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(5);
    Duration::from_secs(seconds)
}

/// Unload the model immediately after a prediction. Enabled by default so the
/// AI model does not stay resident in RAM/VRAM when idle.
pub fn unload_after_predict() -> bool {
    std::env::var("BLOMBOORU_AI_TAGGER_UNLOAD_AFTER_PREDICT")
        .ok()
        .map(|value| {
            !matches!(
                value.trim().to_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(true)
}

pub fn should_unload(last_used: Instant) -> bool {
    last_used.elapsed() >= idle_timeout()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (TagData, Vec<f32>, PredictRequest) {
        let tags = (0..NUM_CLASSES)
            .map(|index| format!("tag_{index}"))
            .collect::<Vec<_>>();
        let config = json!({
            "tags": tags,
            "tags_split": [
                ["general", NUM_CLASSES - 5],
                ["character", 1],
                ["copyright", 1],
                ["style", 1],
                ["meta", 1],
                ["rating", 1]
            ]
        });
        let data = TagData::from_config(&config).unwrap();
        let mut scores = vec![0.0; NUM_CLASSES];
        scores[0] = 0.171;
        scores[NUM_CLASSES - 5] = 0.271;
        scores[NUM_CLASSES - 4] = 0.241;
        scores[NUM_CLASSES - 3] = 0.151;
        scores[NUM_CLASSES - 2] = 0.171;
        scores[NUM_CLASSES - 1] = 0.411;
        let request = PredictRequest {
            hide_rating_tags: false,
            ..PredictRequest::default()
        };
        (data, scores, request)
    }

    #[test]
    fn extracts_categories_using_model_thresholds() {
        let (data, scores, request) = fixture();
        let blacklist = TagBlacklist::new(&TaggerSettings::default());
        let tags = data.extract(&scores, &request, &blacklist);

        assert_eq!(
            tags.iter()
                .map(|tag| tag.category.as_str())
                .collect::<Vec<_>>(),
            vec![
                "character",
                "copyright",
                "artist",
                "general",
                "meta",
                "rating"
            ]
        );
        assert!(tags.iter().all(|tag| tag.confidence >= 0.15));
    }

    #[test]
    fn applies_tag_and_category_blacklists() {
        let (data, scores, request) = fixture();
        let settings = TaggerSettings {
            blacklisted_tags: vec!["tag_0".into()],
            blacklisted_categories: vec!["artist".into()],
            ..TaggerSettings::default()
        };
        let tags = data.extract(&scores, &request, &TagBlacklist::new(&settings));

        assert_eq!(
            tags.iter()
                .map(|tag| tag.category.as_str())
                .collect::<Vec<_>>(),
            vec!["character", "copyright", "meta", "rating"]
        );
    }

    #[test]
    fn deserializes_frontend_batch_predictions() {
        let request: BatchPredictRequest = serde_json::from_value(json!({
            "media_ids": [1, 2],
            "general_threshold": 0.2,
            "character_threshold": 0.3,
            "hide_rating_tags": true,
            "character_tags_first": false,
            "model_name": MODEL_NAME
        }))
        .unwrap();

        assert_eq!(request.media_ids, vec![1, 2]);
        assert_eq!(request.options.general_threshold, 0.2);
        assert_eq!(request.options.character_threshold, 0.3);
        assert!(request.options.hide_rating_tags);
        assert!(!request.options.character_tags_first);
    }
}
