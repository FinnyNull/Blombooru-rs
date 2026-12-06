use super::{
    preprocess::{load_media_image, prepare_image, validate_scores},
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
    runtime.session = None;
    runtime.labels = None;
    runtime.last_used = None;
    // Return pages freed by dropping the ONNX session to the OS.
    // glibc-specific; other platforms rely on the allocator's own release.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0)
    };
}

#[derive(Default)]
pub struct RuntimeState {
    session: Option<Session>,
    labels: Option<TagData>,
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

    pub fn is_downloaded(&self) -> bool {
        self.inner.is_downloaded()
    }

    pub fn is_downloading(&self) -> bool {
        self.inner.is_downloading()
    }

    pub fn model_dir(&self) -> PathBuf {
        self.inner.model_dir()
    }

    pub fn is_loaded(&self) -> bool {
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if runtime.last_used.is_some_and(should_unload) {
            release_runtime(&mut runtime);
        }
        runtime.session.is_some()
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
        self.unload();
        let path = self.model_dir();
        if path.exists() {
            std::fs::remove_dir_all(path)?;
        } else {
            return Err(AppError::NotFound);
        }
        Ok(())
    }

    pub async fn ensure_loaded(&self) -> AppResult<()> {
        if self.is_loaded() {
            return Ok(());
        }
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.load_blocking())
            .await
            .map_err(|error| AppError::Internal(error.to_string()))?
    }

    fn load_blocking(&self) -> AppResult<()> {
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if runtime.session.is_some() {
            runtime.last_used = Some(Instant::now());
            return Ok(());
        }
        if !self.is_downloaded() {
            return Err(AppError::NotFound);
        }

        let config_path = self.model_dir().join("config.json");
        let config: Value = serde_json::from_slice(&std::fs::read(config_path)?)?;
        let labels = TagData::from_config(&config)?;
        let model_path = self.model_dir().join("model.onnx");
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

        runtime.session = Some(session);
        runtime.labels = Some(labels);
        runtime.last_used = Some(Instant::now());
        Ok(())
    }

    pub async fn predict_one(
        &self,
        path: PathBuf,
        request: PredictRequest,
        blacklist: TagBlacklist,
    ) -> AppResult<Vec<PredictedTag>> {
        self.ensure_loaded().await?;
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.predict_blocking(&path, &request, &blacklist))
            .await
            .map_err(|error| AppError::Internal(error.to_string()))?
    }

    fn predict_blocking(
        &self,
        path: &Path,
        request: &PredictRequest,
        blacklist: &TagBlacklist,
    ) -> AppResult<Vec<PredictedTag>> {
        let image = load_media_image(path)?;
        let input = prepare_image(image)?;
        let tensor = Tensor::<f32>::from_array(input)
            .map_err(|error| AppError::Internal(error.to_string()))?;
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scores: Vec<f32> = {
            let session = runtime
                .session
                .as_mut()
                .ok_or_else(|| AppError::Internal("AI model is not loaded".into()))?;
            let outputs = session
                .run(ort::inputs!["pixel_values" => tensor])
                .map_err(|error| AppError::Internal(format!("ONNX inference failed: {error}")))?;
            let output = outputs
                .get("probs")
                .ok_or_else(|| AppError::Internal("ONNX model returned no probs output".into()))?;
            output
                .try_extract_array::<f32>()
                .map_err(|error| AppError::Internal(error.to_string()))?
                .iter()
                .copied()
                .collect()
        };
        validate_scores(&scores)?;
        // The nocturna pixai-tagger ONNX export already includes sigmoid in
        // the graph and returns probabilities, so scores are used as-is.
        runtime.last_used = Some(Instant::now());
        let labels = runtime
            .labels
            .as_ref()
            .ok_or_else(|| AppError::Internal("AI labels are not loaded".into()))?;
        Ok(labels.extract(&scores, request, blacklist))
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

fn ort_environment() -> AppResult<Arc<Environment>> {
    static ENVIRONMENT: OnceLock<Result<Arc<Environment>, String>> = OnceLock::new();
    ENVIRONMENT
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
