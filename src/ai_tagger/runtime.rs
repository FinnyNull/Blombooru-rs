use super::{
    custom_models, model_config, model_config::ModelInferenceConfig, preprocess::load_media_image,
    should_unload, DownloadTask, PredictRequest, PredictedTag, RuntimeInner, TagBlacklist, TagData,
    MODEL_NAME,
};
use crate::error::{AppError, AppResult};
use ort::environment::Environment;
use ort::ep::{self, ExecutionProvider as _};
use ort::session::builder::{GraphOptimizationLevel, SessionBuilder};
use ort::session::Session;
use ort::value::Tensor;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// CUDA availability is fixed for the lifetime of the process. Probing it is
/// relatively expensive, so cache it once instead of on every status request.
static CUDA_AVAILABLE: OnceLock<bool> = OnceLock::new();
static DEVICE_INFO: OnceLock<Value> = OnceLock::new();

fn release_runtime(runtime: &mut RuntimeState) {
    runtime.loaded = None;
    runtime.last_used = None;
    // Return pages freed by dropping the ONNX session to the OS.
    // glibc-specific; other platforms rely on the allocator's own release.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0)
    };
}

pub struct LoadedModel {
    pub model_name: String,
    pub session: Session,
    pub labels: TagData,
    pub input_name: String,
    pub output_names: Vec<String>,
    pub config: ModelInferenceConfig,
}

#[derive(Default)]
pub struct RuntimeState {
    loaded: Option<LoadedModel>,
    last_used: Option<Instant>,
}

#[derive(Clone)]
pub struct AiTaggerState {
    pub inner: Arc<RuntimeInner>,
}

impl AiTaggerState {
    pub fn new(models_dir: PathBuf) -> Self {
        // Warm the cached CUDA probe and the ONNX Runtime environment at
        // startup so the first /api/ai-tagger/status request is as fast as
        // subsequent ones.
        let _ = cuda_available();
        let _ = runtime_available();
        Self {
            inner: Arc::new(RuntimeInner {
                models_dir,
                runtime: Mutex::new(RuntimeState::default()),
                downloads: Mutex::new(std::collections::HashMap::new()),
            }),
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.inner
            .models_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.inner.models_dir.clone())
    }

    pub fn is_downloaded(&self) -> bool {
        self.inner.is_downloaded()
    }

    pub fn is_downloading(&self) -> bool {
        self.inner.is_downloading()
    }

    pub fn model_dir(&self) -> PathBuf {
        self.inner.model_dir()
    }

    pub fn loaded_model_name(&self) -> Option<String> {
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if runtime.last_used.is_some_and(should_unload) {
            release_runtime(&mut runtime);
        }
        runtime
            .loaded
            .as_ref()
            .map(|model| model.model_name.clone())
    }

    pub fn unload(&self) {
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        release_runtime(&mut runtime);
    }

    pub fn delete_model(&self) -> AppResult<()> {
        if self.is_downloading() {
            return Err(AppError::Conflict(
                "Cannot delete a model while it is downloading".into(),
            ));
        }
        if self.loaded_model_name().as_deref() == Some(MODEL_NAME) {
            self.unload();
        }
        let path = self.model_dir();
        if path.exists() {
            std::fs::remove_dir_all(path)?;
        } else {
            return Err(AppError::NotFound);
        }
        Ok(())
    }

    /// Preload the built-in pixai model (startup hook).
    pub async fn ensure_loaded(&self) -> AppResult<()> {
        self.ensure_loaded_named(MODEL_NAME, &ModelInferenceConfig::pixai_default())
            .await
    }

    pub async fn ensure_loaded_named(
        &self,
        model_name: &str,
        config: &ModelInferenceConfig,
    ) -> AppResult<()> {
        if let Some(loaded) = self.loaded_model_name() {
            if loaded == model_name {
                // Reuse the session; update the effective config for preprocessing.
                let mut runtime = self
                    .inner
                    .runtime
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if let Some(model) = runtime.loaded.as_mut() {
                    model.config = config.clone();
                    runtime.last_used = Some(Instant::now());
                }
                return Ok(());
            }
        }
        let state = self.clone();
        let model_name = model_name.to_string();
        let config = config.clone();
        tokio::task::spawn_blocking(move || state.load_blocking(&model_name, &config))
            .await
            .map_err(|error| AppError::Internal(error.to_string()))?
    }

    fn load_blocking(&self, model_name: &str, config: &ModelInferenceConfig) -> AppResult<()> {
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(loaded) = runtime.loaded.as_mut() {
            if loaded.model_name == model_name {
                loaded.config = config.clone();
                runtime.last_used = Some(Instant::now());
                return Ok(());
            }
        }
        release_runtime(&mut runtime);

        let (model_path, label_path, pixai_config) = if model_name == MODEL_NAME {
            if !self.is_downloaded() {
                return Err(AppError::NotFound);
            }
            (
                self.model_dir().join("model.onnx"),
                Some(self.model_dir().join("config.json")),
                true,
            )
        } else if custom_models::is_custom_model_id(model_name) {
            let (model_path, label_path) = custom_models::model_paths(&self.data_dir(), model_name)
                .map_err(AppError::Internal)?;
            (model_path, Some(label_path), false)
        } else {
            return Err(AppError::BadRequest(format!(
                "Unknown AI tagger model: {model_name}"
            )));
        };

        let labels = if pixai_config {
            let config_text = std::fs::read(label_path.as_ref().unwrap())?;
            let config_value: Value = serde_json::from_slice(&config_text)?;
            TagData::from_config(&config_value)?
        } else {
            custom_models::parse_label_file(label_path.as_ref().unwrap())
                .map_err(AppError::BadRequest)?
                .0
        };

        let environment = ort_environment()?;
        let threads = std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(4)
            .min(8);
        let mut builder = Session::builder(&environment)
            .map_err(|error| AppError::Internal(error.to_string()))?;
        builder = builder
            .with_optimization_level(GraphOptimizationLevel::Level1)
            .map_err(|error| AppError::Internal(error.to_string()))?
            .with_intra_threads(threads)
            .map_err(|error| AppError::Internal(error.to_string()))?;
        builder = apply_execution_providers(builder)?;
        let session = builder
            .commit_from_file(model_path)
            .map_err(|error| AppError::Internal(format!("Failed to load ONNX model: {error}")))?;
        let input_name = if pixai_config {
            "pixel_values".to_string()
        } else {
            session
                .inputs()
                .first()
                .map(|input| input.name().to_string())
                .unwrap_or_else(|| "pixel_values".into())
        };
        let output_names: Vec<String> = if pixai_config {
            vec!["probs".to_string()]
        } else {
            session
                .outputs()
                .iter()
                .map(|output| output.name().to_string())
                .collect()
        };
        runtime.loaded = Some(LoadedModel {
            model_name: model_name.to_string(),
            session,
            labels,
            input_name,
            output_names,
            config: config.clone(),
        });
        runtime.last_used = Some(Instant::now());
        Ok(())
    }

    pub async fn predict_one(
        &self,
        path: PathBuf,
        request: PredictRequest,
        blacklist: TagBlacklist,
        model_name: String,
        config: ModelInferenceConfig,
    ) -> AppResult<Vec<PredictedTag>> {
        let (tags, _, _) = self
            .predict_one_with_raw(path, request, blacklist, model_name, config)
            .await?;
        Ok(tags)
    }

    /// Run prediction and also return the top raw tags (for the Test Model UI).
    /// Returns `(filtered_tags, top_raw_tags, resolved_activation)`.
    pub async fn predict_one_with_raw(
        &self,
        path: PathBuf,
        request: PredictRequest,
        blacklist: TagBlacklist,
        model_name: String,
        config: ModelInferenceConfig,
    ) -> AppResult<(Vec<PredictedTag>, Vec<PredictedTag>, String)> {
        self.ensure_loaded_named(&model_name, &config).await?;
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            state.predict_blocking(&path, &request, &blacklist, &model_name, &config)
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?
    }

    fn predict_blocking(
        &self,
        path: &Path,
        request: &PredictRequest,
        blacklist: &TagBlacklist,
        model_name: &str,
        config: &ModelInferenceConfig,
    ) -> AppResult<(Vec<PredictedTag>, Vec<PredictedTag>, String)> {
        let image = load_media_image(path)?;
        self.predict_dynamic_blocking(image, request, blacklist, model_name, config)
    }

    pub fn predict_dynamic_blocking(
        &self,
        image: image::DynamicImage,
        request: &PredictRequest,
        blacklist: &TagBlacklist,
        model_name: &str,
        config: &ModelInferenceConfig,
    ) -> AppResult<(Vec<PredictedTag>, Vec<PredictedTag>, String)> {
        let tensor_data = model_config::prepare_tensor_with_config(&image, config);
        let tensor = Tensor::<f32>::from_array(tensor_data)
            .map_err(|error| AppError::Internal(error.to_string()))?;
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (raw_scores, labels_snapshot, output_name, resolved_activation) = {
            let loaded = runtime
                .loaded
                .as_mut()
                .ok_or_else(|| AppError::Internal("AI model is not loaded".into()))?;
            if loaded.model_name != model_name {
                return Err(AppError::Internal(
                    "AI model changed while predicting".into(),
                ));
            }
            let input_name = loaded.input_name.clone();
            let output_name = loaded
                .output_names
                .get(config.output_index as usize)
                .cloned()
                .or_else(|| loaded.output_names.first().cloned())
                .unwrap_or_else(|| "probs".into());
            let outputs = loaded
                .session
                .run(ort::inputs![input_name.as_str() => tensor])
                .map_err(|error| AppError::Internal(format!("ONNX inference failed: {error}")))?;
            let output = if outputs.contains_key(output_name.as_str()) {
                &outputs[output_name.as_str()]
            } else {
                &outputs[0]
            };
            let raw: Vec<f32> = output
                .try_extract_array::<f32>()
                .map_err(|error| AppError::Internal(error.to_string()))?
                .iter()
                .copied()
                .collect();
            let expected = loaded.labels.num_labels();
            if raw.len() < expected {
                return Err(AppError::Internal(format!(
                    "Model returned {} scores, expected at least {expected}",
                    raw.len()
                )));
            }
            let (processed, resolved) = model_config::apply_output_postprocessing(
                &raw,
                &config.output_activation,
                config.temperature,
            );
            (processed, loaded.labels.clone(), output_name, resolved)
        };
        runtime.last_used = Some(Instant::now());
        let _ = output_name;
        let _ = &labels_snapshot;
        let tags = labels_snapshot.extract(&raw_scores, request, blacklist);
        // Top raw tags (before thresholds) for diagnostics in the Test Model UI.
        let mut raw_tags: Vec<PredictedTag> = labels_snapshot
            .names
            .iter()
            .enumerate()
            .filter_map(|(index, name)| {
                let score = *raw_scores.get(index)?;
                if !score.is_finite() || name.is_empty() {
                    return None;
                }
                let category = labels_snapshot
                    .categories
                    .iter()
                    .find(|(_, indices)| indices.contains(&index))
                    .map(|(category, _)| category.clone())
                    .unwrap_or_else(|| "general".into());
                Some(PredictedTag {
                    name: name.clone(),
                    category,
                    confidence: score,
                    rating: "none".into(),
                })
            })
            .collect();
        raw_tags.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| a.name.cmp(&b.name))
        });
        raw_tags.truncate(20);
        Ok((tags, raw_tags, resolved_activation))
    }
}

fn requested_device() -> String {
    std::env::var("BLOMBOORU_WD_TAGGER_DEVICE")
        .unwrap_or_else(|_| "auto".into())
        .trim()
        .to_lowercase()
}

pub fn cuda_available() -> bool {
    *CUDA_AVAILABLE.get_or_init(|| {
        // Probing CUDA touches the ONNX Runtime environment, which is optional.
        if !runtime_available() {
            return false;
        }
        ep::CUDA::is_available().unwrap_or(false)
    })
}

/// Reported by `/api/ai-tagger/status` so the UI can show which device will
/// be used for inference.
pub fn device_info() -> Value {
    DEVICE_INFO
        .get_or_init(|| {
            let requested = requested_device();
            let active = if requested != "cpu" && cuda_available() {
                "cuda"
            } else {
                "cpu"
            };
            json!({
                "requested": requested,
                "cuda_available": cuda_available(),
                "active": active
            })
        })
        .clone()
}

fn apply_execution_providers(mut builder: SessionBuilder) -> AppResult<SessionBuilder> {
    let requested = requested_device();
    if requested == "cpu" {
        return Ok(builder);
    }
    if !cuda_available() {
        if requested == "cuda" {
            return Err(AppError::Internal(
                "BLOMBOORU_WD_TAGGER_DEVICE=cuda was set, but this ONNX Runtime build has no \
                 CUDAExecutionProvider. Use the GPU image and expose the NVIDIA GPU to the container."
                    .into(),
            ));
        }
        // auto: fall back silently to CPU, matching upstream behaviour.
        return Ok(builder);
    }

    let device_id = std::env::var("BLOMBOORU_WD_TAGGER_DEVICE_ID")
        .ok()
        .and_then(|value| value.trim().parse::<i32>().ok())
        .unwrap_or(0);
    let mut cuda = ep::CUDA::default()
        .with_device_id(device_id)
        .with_arena_extend_strategy(ep::ArenaExtendStrategy::SameAsRequested)
        .with_conv_algorithm_search(ep::cuda::ConvAlgorithmSearch::Heuristic);
    if let Some(megabytes) = std::env::var("BLOMBOORU_WD_TAGGER_CUDA_MEM_MB")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
    {
        cuda = cuda.with_memory_limit(megabytes.saturating_mul(1024 * 1024));
    }
    builder = builder
        .with_execution_providers([cuda.build()])
        .map_err(|error| {
            AppError::Internal(format!(
                "Failed to enable the CUDA execution provider: {error}"
            ))
        })?;
    tracing::info!("AI tagger using CUDA execution provider on device {device_id}");
    Ok(builder)
}

pub fn runtime_available() -> bool {
    ort_environment().is_ok()
}

pub fn runtime_error() -> Option<String> {
    ort_environment().err().map(|error| error.to_string())
}

pub(crate) fn ort_environment() -> AppResult<Arc<Environment>> {
    ORT_ENVIRONMENT
        .get_or_init(|| {
            let path = std::env::var("ORT_DYLIB_PATH").ok().or_else(|| {
                if cfg!(target_os = "linux") {
                    Some("/usr/lib/libonnxruntime.so.1".into())
                } else if cfg!(target_os = "windows") {
                    Some("onnxruntime.dll".into())
                } else {
                    None
                }
            });
            let path = path.ok_or_else(|| "ORT_DYLIB_PATH is not set".to_string())?;
            // ONNX Runtime is optional: a missing library must report
            // "unavailable" rather than take the process down. `init_from`
            // panics when the dylib cannot be loaded, so check absolute paths
            // up front and contain any remaining panic.
            if Path::new(&path).is_absolute() && !Path::new(&path).exists() {
                return Err(format!("ONNX Runtime library not found at {path}"));
            }
            let init =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ort::init_from(&path)));
            match init {
                Ok(Ok(builder)) => builder
                    .build()
                    .map(Arc::new)
                    .map_err(|error| error.to_string()),
                Ok(Err(error)) => Err(format!("failed to load ONNX Runtime from {path}: {error}")),
                Err(_) => Err(format!("failed to load ONNX Runtime from {path}")),
            }
        })
        .clone()
        .map_err(AppError::Internal)
}

static ORT_ENVIRONMENT: OnceLock<Result<Arc<Environment>, String>> = OnceLock::new();

pub fn start_download(state: &AiTaggerState) -> Option<DownloadTask> {
    let mut downloads = state
        .inner
        .downloads
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if downloads.contains_key(MODEL_NAME) {
        return None;
    }
    let (sender, _) = tokio::sync::broadcast::channel(256);
    let task = DownloadTask {
        sender,
        token: tokio_util::sync::CancellationToken::new(),
    };
    downloads.insert(MODEL_NAME.to_owned(), task.clone());
    Some(task)
}

pub fn take_download(state: &AiTaggerState) -> Option<DownloadTask> {
    state
        .inner
        .downloads
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(MODEL_NAME)
        .cloned()
}

pub fn finish_download(state: &AiTaggerState) {
    state
        .inner
        .downloads
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(MODEL_NAME);
}

pub fn cancel_download(state: &AiTaggerState) {
    if let Some(task) = take_download(state) {
        task.token.cancel();
    }
}
