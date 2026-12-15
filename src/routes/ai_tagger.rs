use crate::ai_tagger::{
    custom_models, downloader,
    external::{self, ExternalSettings},
    frames::{self, MultiFrameConfig},
    model_config::{self, ModelInferenceConfig},
    runtime::{cancel_download, device_info, runtime_available, runtime_error},
    unload_after_predict, AiTaggerState, BatchPredictRequest, PredictRequest, PredictTagsResponse,
    PredictedTag, TagBlacklist, TaggerSettings, TaggerSettingsUpdate, MODEL_NAME, MODEL_REPO,
    MODEL_SIZE_MB,
};
use crate::auth::require_admin_or_demo;
use crate::db;
use crate::demo;
use crate::error::{AppError, AppResult};
use crate::media::resolve_media_path;
use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{
    sse::{Event, KeepAlive},
    IntoResponse, Response, Sse,
};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{stream, Stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

const MAX_BATCH_IDS: usize = 5000;
const DEFAULT_CONCURRENCY: usize = 4;
const MAX_CONCURRENCY: usize = 8;
const MAX_CUSTOM_MODEL_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

fn tagger_concurrency() -> usize {
    std::env::var("BLOMBOORU_AI_TAGGER_CONCURRENCY")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_CONCURRENCY)
        .clamp(1, MAX_CONCURRENCY)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/status", get(status))
        .route("/models", get(models))
        .route(
            "/settings",
            get(get_settings).put(update_settings).post(update_settings),
        )
        .route("/external/test-connection", post(test_external_connection))
        .route(
            "/custom-models",
            post(upload_custom_model).layer(DefaultBodyLimit::max(
                MAX_CUSTOM_MODEL_UPLOAD_BYTES as usize,
            )),
        )
        .route("/test", post(test_model))
        .route("/model-status/{model_name}", get(model_status))
        .route("/download/{model_name}", post(download_model))
        .route("/download/{model_name}/cancel", post(cancel_model_download))
        .route("/cancel-download", post(cancel_all_downloads))
        .route("/model/{model_name}", delete(delete_model))
        .route("/load", post(load_model))
        .route("/predict/{media_id}", post(predict_tags))
        .route("/predict-batch", post(predict_batch))
        .route("/predict-stream", post(predict_stream))
        .route("/jobs", get(list_jobs).post(create_job))
        .route("/jobs/promote/{stream_id}", post(promote_job))
        .route("/jobs/{job_id}", get(get_job).delete(delete_job))
        .route("/jobs/{job_id}/results", get(job_results))
        .route("/jobs/{job_id}/cancel", post(cancel_job))
        .route("/jobs/{job_id}/resume", post(resume_job))
        .route("/jobs/{job_id}/dismiss-banner", post(dismiss_job_banner))
}

async fn list_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(state.inner.ai_tagger_jobs.list().await))
}

async fn create_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<Value>,
) -> AppResult<(StatusCode, Json<Value>)> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let result = state.inner.ai_tagger_jobs.create(&state, &body).await?;
    Ok((StatusCode::CREATED, Json(result)))
}

async fn promote_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(_stream_id): Path<String>,
) -> AppResult<(StatusCode, Json<Value>)> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Err(AppError::External(
        StatusCode::NOT_FOUND,
        "admin.ai_tagger.error_session_not_found".into(),
    ))
}

async fn get_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(job_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(state.inner.ai_tagger_jobs.get(&job_id).await?))
}

async fn delete_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(job_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(state.inner.ai_tagger_jobs.delete(&job_id).await?))
}

async fn job_results(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(job_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(state.inner.ai_tagger_jobs.results(&job_id).await?))
}

async fn cancel_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(job_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(state.inner.ai_tagger_jobs.cancel(&job_id).await?))
}

async fn resume_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(job_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(state.inner.ai_tagger_jobs.resume(&job_id).await?))
}

async fn dismiss_job_banner(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(job_id): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(
        state.inner.ai_tagger_jobs.dismiss_banner(&job_id).await?,
    ))
}

fn tagger(state: &AppState) -> AppResult<&AiTaggerState> {
    state
        .inner
        .ai_tagger
        .as_ref()
        .ok_or_else(|| AppError::Internal("AI tagger is not initialized".into()))
}

fn local_model_exists(state: &AppState, model_name: &str) -> bool {
    if model_name == MODEL_NAME {
        return true;
    }
    custom_models::is_custom_model_id(model_name)
        && custom_models::get_model(&state.inner.config.data_dir, model_name).is_some()
}

fn resolve_local_model(state: &AppState, requested: &str, configured: &str) -> AppResult<String> {
    let requested = requested.trim();
    let configured = configured.trim();
    if !requested.is_empty() && local_model_exists(state, requested) {
        return Ok(requested.to_string());
    }
    if !configured.is_empty() && local_model_exists(state, configured) {
        return Ok(configured.to_string());
    }
    if requested.is_empty() || requested == MODEL_NAME {
        return Ok(MODEL_NAME.to_string());
    }
    Err(AppError::BadRequest(format!("Unknown model: {requested}")))
}

fn local_model_config(
    state: &AppState,
    tagger_settings: &TaggerSettings,
    model_name: &str,
) -> ModelInferenceConfig {
    custom_models::local_model_config(
        &state.inner.config.data_dir,
        &tagger_settings.model_settings,
        model_name,
    )
}

fn local_model_descriptors(
    state: &AppState,
    tagger_settings: &TaggerSettings,
    tagger: &AiTaggerState,
) -> Vec<Value> {
    let loaded = tagger.loaded_model_name();
    let pixai_config = local_model_config(state, tagger_settings, MODEL_NAME);
    let mut models = vec![json!({
        "id": MODEL_NAME,
        "name": MODEL_NAME,
        "display_name": MODEL_NAME,
        "is_custom": false,
        "is_downloaded": tagger.is_downloaded(),
        "is_loaded": loaded.as_deref() == Some(MODEL_NAME),
        "is_downloading": tagger.is_downloading(),
        "download_size_mb": MODEL_SIZE_MB,
        "optimal_batch_size": pixai_config.batch_size,
        "fixed_batch_one": true,
        "speed_rank": 6,
        "accuracy_rank": 1,
        "default_config": model_config::config_json(&ModelInferenceConfig::pixai_default()),
        "effective_config": model_config::config_json(&pixai_config)
    })];
    for entry in custom_models::list_models(&state.inner.config.data_dir) {
        models.push(custom_models::descriptor(&entry, loaded.as_deref()));
    }
    models
}

async fn status(State(state): State<AppState>) -> Json<Value> {
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    let ext_enabled = tagger_settings.external.enabled;
    let ext_provider = tagger_settings.external.provider_or_default().to_string();
    let error = runtime_error();
    let available = error.is_none() || ext_enabled;
    let loaded_model = if runtime_available() {
        tagger(&state)
            .ok()
            .and_then(|tagger| tagger.loaded_model_name())
    } else {
        None
    };
    let mut available_models = vec![MODEL_NAME.to_string()];
    for entry in custom_models::list_models(&state.inner.config.data_dir) {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            available_models.push(id.to_string());
        }
    }
    Json(json!({
        "available": available,
        "error": error,
        "loaded": loaded_model.is_some(),
        "device": device_info(),
        "current_model": loaded_model,
        "available_models": available_models,
        "external_enabled": ext_enabled,
        "external_provider": ext_provider
    }))
}

async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    if tagger_settings.external.enabled {
        if tagger_settings.external.provider_or_default() != external::PROVIDER_BLOMBOORU_TAGGER {
            return Ok(Json(json!([])));
        }
        let remote = external::fetch_external_model_list(&tagger_settings.external)
            .await
            .map_err(|error| error.into_app_error())?;
        return Ok(Json(json!(remote)));
    }
    let tagger = tagger(&state)?;
    Ok(Json(json!(local_model_descriptors(
        &state,
        &tagger_settings,
        tagger
    ))))
}

async fn settings_payload(
    state: &AppState,
    tagger_settings: &TaggerSettings,
    success: bool,
) -> AppResult<Value> {
    let tagger = tagger(state)?;
    let mut value = tagger_settings.to_json();
    value["external"] = tagger_settings.external.masked_json();
    let error = runtime_error();
    let available = error.is_none() || tagger_settings.external.enabled;
    value["available"] = json!(available);
    if let Some(error) = error {
        value["error"] = json!(error);
    }
    let local_models = local_model_descriptors(state, tagger_settings, tagger);
    let available_models: Vec<Value> = local_models
        .iter()
        .filter_map(|model| model.get("id").cloned())
        .collect();
    value["models"] = json!(local_models);
    value["available_models"] = json!(available_models);
    value["repo_id"] = json!(MODEL_REPO);
    value["download_size_mb"] = json!(MODEL_SIZE_MB);
    let (external_models, external_offline, external_error) =
        external::fetch_external_models(&tagger_settings.external).await;
    value["external_models"] = json!(external_models);
    value["external_offline"] = json!(external_offline);
    value["external_error"] = match external_error {
        Some(error) => json!(error),
        None => Value::Null,
    };
    if success {
        value["success"] = json!(true);
    }
    Ok(value)
}

async fn get_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    Ok(Json(
        settings_payload(&state, &tagger_settings, false).await?,
    ))
}

async fn update_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(update): Json<TaggerSettingsUpdate>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let current = state.inner.settings.read().await.clone();
    let mut tagger_settings = TaggerSettings::from_settings(&current);
    let inference_config = update.inference_config.clone();
    tagger_settings.apply_update(update)?;
    if !tagger_settings.external.enabled && !local_model_exists(&state, &tagger_settings.model_name)
    {
        return Err(AppError::BadRequest(format!(
            "Unknown model: {}",
            tagger_settings.model_name
        )));
    }

    if let Some(config) = inference_config.filter(|value| value.is_object()) {
        let data_dir = state.inner.config.data_dir.clone();
        if tagger_settings.external.enabled {
            if tagger_settings.external.provider_or_default() == external::PROVIDER_BLOMBOORU_TAGGER
            {
                let target = tagger_settings.external.model_name.trim().to_string();
                if !target.is_empty() {
                    let base = ModelInferenceConfig::default();
                    let existing = tagger_settings
                        .external
                        .model_settings
                        .get(&target)
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let merged = model_config::merge_model_config(&base, &existing);
                    let mut merged_value = model_config::config_json(&merged);
                    if let (Some(target_map), Some(source)) =
                        (merged_value.as_object_mut(), config.as_object())
                    {
                        for (key, value) in source {
                            target_map.insert(key.clone(), value.clone());
                        }
                    }
                    let clamped = model_config::clamp_model_config(Some(&merged_value), &base);
                    tagger_settings
                        .external
                        .model_settings
                        .insert(target, model_config::config_json(&clamped));
                }
            }
        } else {
            let target = tagger_settings.model_name.clone();
            let data_dir_for_config = data_dir.clone();
            let _ = data_dir_for_config;
            if target == MODEL_NAME {
                let base = ModelInferenceConfig::pixai_default();
                let current_cfg = local_model_config(&state, &tagger_settings, MODEL_NAME);
                let merged = model_config::merge_model_config(&current_cfg, &config);
                if merged == base {
                    tagger_settings.model_settings.remove(MODEL_NAME);
                } else {
                    tagger_settings
                        .model_settings
                        .insert(MODEL_NAME.to_string(), model_config::config_json(&merged));
                }
            } else if custom_models::is_custom_model_id(&target) {
                custom_models::update_config(&data_dir, &target, &config)
                    .map_err(AppError::BadRequest)?;
            }
        }
    }

    let mut settings = current;
    settings
        .extra
        .insert("wd_tagger".into(), tagger_settings.to_json());
    if state.inner.demo_mode {
        demo::save_settings(&state.inner.config.data_dir, &settings)?;
    } else {
        db::save_settings(state.pool()?, &settings).await?;
    }
    *state.inner.settings.write().await = settings;
    Ok(Json(
        settings_payload(&state, &tagger_settings, true).await?,
    ))
}

async fn test_external_connection(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    let saved = tagger_settings.external.clone();
    let provider_hint = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(saved.provider_or_default())
        .to_string();
    let merged = match external::merge_external_settings(&saved, &body) {
        Ok(merged) => merged,
        Err(error) => {
            return Ok(Json(json!({
                "success": false,
                "provider": provider_hint,
                "message_key": error.message_key,
                "error": error.detail
            })));
        }
    };
    if let Err(error) = external::validate_external_url(&merged.url) {
        return Ok(Json(json!({
            "success": false,
            "provider": merged.provider_or_default(),
            "message_key": error.message_key,
            "error": error.detail
        })));
    }
    match external::test_connection(&merged).await {
        Ok(result) => Ok(Json(result)),
        Err(error) => Ok(Json(json!({
            "success": false,
            "provider": merged.provider_or_default(),
            "message_key": error.message_key,
            "error": error.detail
        }))),
    }
}

fn validate_model(model_name: &str) -> AppResult<()> {
    if model_name == MODEL_NAME {
        Ok(())
    } else {
        Err(AppError::BadRequest(format!("Unknown model: {model_name}")))
    }
}

async fn model_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(model_name): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    if tagger_settings.external.enabled
        && tagger_settings.external.provider_or_default() == external::PROVIDER_BLOMBOORU_TAGGER
    {
        let status = external::fetch_external_model_status(&tagger_settings.external, &model_name)
            .await
            .map_err(|error| error.into_app_error())?;
        return Ok(Json(status));
    }
    if model_name == MODEL_NAME {
        let tagger = tagger(&state)?;
        let config = local_model_config(&state, &tagger_settings, MODEL_NAME);
        return Ok(Json(json!({
            "id": MODEL_NAME,
            "name": MODEL_NAME,
            "display_name": MODEL_NAME,
            "is_custom": false,
            "is_downloaded": tagger.is_downloaded(),
            "is_loaded": tagger.loaded_model_name().as_deref() == Some(MODEL_NAME),
            "is_downloading": tagger.is_downloading(),
            "download_size_mb": MODEL_SIZE_MB,
            "optimal_batch_size": config.batch_size,
            "fixed_batch_one": true,
            "speed_rank": 6,
            "accuracy_rank": 1,
            "default_config": model_config::config_json(&ModelInferenceConfig::pixai_default()),
            "effective_config": model_config::config_json(&config)
        })));
    }
    if custom_models::is_custom_model_id(&model_name) {
        let entry = custom_models::get_model(&state.inner.config.data_dir, &model_name)
            .ok_or_else(|| AppError::BadRequest(format!("Unknown model: {model_name}")))?;
        let loaded = tagger(&state)
            .ok()
            .and_then(|tagger| tagger.loaded_model_name());
        return Ok(Json(custom_models::descriptor(&entry, loaded.as_deref())));
    }
    Err(AppError::BadRequest(format!("Unknown model: {model_name}")))
}

async fn download_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(model_name): Path<String>,
) -> AppResult<Response> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    if custom_models::is_custom_model_id(&model_name) {
        return Err(AppError::BadRequest(
            external::MSG_UNSUPPORTED_ACTION.into(),
        ));
    }
    validate_model(&model_name)?;
    let tagger = tagger(&state)?;
    if tagger.is_downloaded() {
        let settings = state.inner.settings.read().await.clone();
        let tagger_settings = TaggerSettings::from_settings(&settings);
        let config = local_model_config(&state, &tagger_settings, MODEL_NAME);
        tagger.ensure_loaded_named(MODEL_NAME, &config).await?;
        let event = Event::default().data(
            json!({
                "type": "complete",
                "model": MODEL_NAME,
                "optimal_batch_size": config.batch_size,
                "message": format!("Model {MODEL_NAME} is already downloaded and loaded")
            })
            .to_string(),
        );
        let stream = futures_util::stream::iter(vec![Ok::<_, Infallible>(event)]);
        return Ok(sse(stream));
    }
    let task = downloader::ensure_download_started(tagger).await?;
    let stream = futures_util::stream::unfold(task.sender.subscribe(), |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(value) => {
                    let event = Event::default().data(value.to_string());
                    return Some((Ok(event), receiver));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Ok(sse(stream))
}

async fn cancel_model_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(model_name): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    validate_model(&model_name)?;
    cancel_download(tagger(&state)?);
    Ok(Json(json!({ "success": true })))
}

async fn cancel_all_downloads(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    cancel_download(tagger(&state)?);
    Ok(Json(json!({ "success": true })))
}

async fn delete_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(model_name): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    if custom_models::is_custom_model_id(&model_name) {
        let tagger = tagger(&state)?;
        if tagger.loaded_model_name().as_deref() == Some(model_name.as_str()) {
            tagger.unload();
        }
        custom_models::delete_model(&state.inner.config.data_dir, &model_name)
            .map_err(AppError::BadRequest)?;
        return Ok(Json(json!({
            "success": true,
            "model_name": model_name,
            "is_custom": true
        })));
    }
    validate_model(&model_name)?;
    tagger(&state)?.delete_model()?;
    Ok(Json(json!({
        "success": true,
        "model_name": model_name,
        "is_custom": false
    })))
}

#[derive(Debug, Deserialize)]
struct LoadQuery {
    model_name: Option<String>,
}

async fn load_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(query): Query<LoadQuery>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    let model_name = query
        .model_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| tagger_settings.model_name.clone());
    if model_name != MODEL_NAME
        && !(custom_models::is_custom_model_id(&model_name)
            && custom_models::get_model(&state.inner.config.data_dir, &model_name).is_some())
    {
        return Err(AppError::BadRequest(format!("Unknown model: {model_name}")));
    }
    let config = local_model_config(&state, &tagger_settings, &model_name);
    tagger(&state)?
        .ensure_loaded_named(&model_name, &config)
        .await?;
    Ok(Json(json!({
        "success": true,
        "model": model_name,
        "optimal_batch_size": config.batch_size,
        "message": format!("Model {model_name} loaded successfully")
    })))
}

/// POST /api/ai-tagger/custom-models — multipart upload of one `.onnx` model,
/// one label file (.csv/.json/.txt) and optional config.json/external weights.
async fn upload_custom_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    mut multipart: Multipart,
) -> AppResult<Response> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    if tagger_settings.external.enabled {
        // Remote custom model upload is not proxied by the Rust port.
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": external::MSG_UNSUPPORTED_ACTION })),
        )
            .into_response());
    }
    let data_dir = state.inner.config.data_dir.clone();
    let staging = custom_models::create_staging_dir(&data_dir).map_err(AppError::Internal)?;
    let display_name = String::new();
    let display_name = std::sync::Arc::new(tokio::sync::Mutex::new(display_name));
    let mut seen_names = std::collections::HashSet::new();
    let mut file_count = 0usize;
    let mut total_written = 0u64;
    let result: AppResult<()> = async {
        while let Some(mut field) = multipart
            .next_field()
            .await
            .map_err(|error| AppError::BadRequest(format!("Invalid upload: {error}")))?
        {
            let field_name = field.name().unwrap_or("").to_string();
            if field.file_name().is_none() {
                if field_name == "name" {
                    let text = field
                        .text()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?;
                    *display_name.lock().await = text.chars().take(200).collect();
                }
                continue;
            }
            let raw_name = field.file_name().unwrap_or("").to_string();
            let (safe_name, _) = custom_models::classify_uploaded_filename(&raw_name)
                .map_err(AppError::BadRequest)?;
            let lower_key = safe_name.to_lowercase();
            if !seen_names.insert(lower_key) {
                return Err(AppError::BadRequest(format!(
                    "Duplicate filename in upload: '{safe_name}'"
                )));
            }
            let dest = staging.join(&safe_name);
            let mut file = tokio::fs::File::create(&dest).await?;
            let mut written = 0u64;
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|error| AppError::BadRequest(format!("Invalid upload: {error}")))?
            {
                written += chunk.len() as u64;
                total_written += chunk.len() as u64;
                if total_written > MAX_CUSTOM_MODEL_UPLOAD_BYTES {
                    return Err(AppError::PayloadTooLarge);
                }
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            drop(file);
            if written == 0 {
                return Err(AppError::BadRequest(format!(
                    "Uploaded file '{safe_name}' is empty."
                )));
            }
            file_count += 1;
        }
        if file_count == 0 {
            return Err(AppError::BadRequest(
                "admin.ai_tagger.select_onnx_and_labels_error".into(),
            ));
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        custom_models::cleanup_staging_dir(&staging);
        return Err(error);
    }
    let display_name = display_name.lock().await.clone();
    let data_dir_for_install = data_dir.clone();
    let staging_for_install = staging.clone();
    let installed = tokio::task::spawn_blocking(move || {
        custom_models::install_from_staging(
            &data_dir_for_install,
            &staging_for_install,
            &display_name,
        )
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?;
    custom_models::cleanup_staging_dir(&staging);
    match installed {
        Ok((entry, warnings)) => {
            let loaded = tagger(&state)
                .ok()
                .and_then(|tagger| tagger.loaded_model_name());
            let descriptor = custom_models::descriptor(&entry, loaded.as_deref());
            Ok((
                StatusCode::CREATED,
                Json(json!({
                    "success": true,
                    "model": descriptor,
                    "warnings": warnings
                })),
            )
                .into_response())
        }
        Err(error) => Err(AppError::BadRequest(error)),
    }
}

#[derive(Debug, Default, Deserialize)]
struct TestModelBody {
    model_name: Option<String>,
    general_threshold: Option<f64>,
    character_threshold: Option<f64>,
    hide_rating_tags: Option<bool>,
    character_tags_first: Option<bool>,
    blacklisted_tags: Option<Vec<String>>,
    blacklisted_categories: Option<Vec<String>>,
    inference_config: Option<Value>,
    external: Option<Value>,
}

fn no_thumbnail_path(state: &AppState) -> std::path::PathBuf {
    let candidate = state
        .inner
        .config
        .frontend_dir
        .join("static/images/no-thumbnail.png");
    // Some deployments ship a placeholder/invalid no-thumbnail file; fall
    // back to a generated white image so Test Model still works.
    if candidate.is_file() && image::open(&candidate).is_ok() {
        return candidate;
    }
    let fallback = std::env::temp_dir().join("blombooru-ai-test-input.png");
    let _ = std::fs::write(&fallback, frames::white_test_png(512));
    fallback
}

async fn test_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<TestModelBody>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let started = Instant::now();
    let settings = state.inner.settings.read().await.clone();
    let mut tagger_settings = TaggerSettings::from_settings(&settings);
    if let Some(tags) = body.blacklisted_tags.clone() {
        tagger_settings.blacklisted_tags = tags;
    }
    if let Some(categories) = body.blacklisted_categories.clone() {
        tagger_settings.blacklisted_categories = categories;
    }
    let general_threshold = body.general_threshold.unwrap_or(0.35).clamp(0.0, 1.0);
    let character_threshold = body.character_threshold.unwrap_or(0.85).clamp(0.0, 1.0);
    let blacklist = TagBlacklist::new(&tagger_settings);
    let request = PredictRequest {
        general_threshold,
        character_threshold,
        copyright_threshold: general_threshold,
        style_threshold: general_threshold,
        meta_threshold: general_threshold,
        rating_threshold: 0.5,
        hide_rating_tags: body.hide_rating_tags.unwrap_or(true),
        character_tags_first: body.character_tags_first.unwrap_or(true),
        model_name: body.model_name.clone().unwrap_or_default(),
    };
    let image_path = no_thumbnail_path(&state);
    let mut effective_external = tagger_settings.external.clone();
    if let Some(override_value) = body.external.as_ref().filter(|value| value.is_object()) {
        effective_external = external::merge_external_settings(&effective_external, override_value)
            .map_err(|error| error.into_app_error())?;
    }
    if effective_external.enabled {
        let model_used =
            external::resolve_external_target_model(&effective_external, &request.model_name)
                .map_err(|error| error.into_app_error())?;
        let context = PredictionContext {
            tagger: tagger(&state)?.clone(),
            request: request.clone(),
            blacklist,
            external: Some(effective_external.clone()),
            model_label: model_used.clone(),
            multi_frame: MultiFrameConfig::default(),
            local_model: tagger_settings.model_name.clone(),
            local_config: local_model_config(&state, &tagger_settings, &tagger_settings.model_name),
        };
        let tags = predict_external_path(
            &state,
            image_path,
            &effective_external,
            &model_used,
            &context,
        )
        .await
        .map_err(|error| error.into_app_error())?;
        let mut top_raw = tags.clone();
        top_raw.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
        top_raw.truncate(20);
        return Ok(Json(json!({
            "success": true,
            "model_used": model_used,
            "display_name": model_used,
            "is_custom": effective_external.provider_or_default() == external::PROVIDER_BLOMBOORU_TAGGER && model_used.starts_with("custom:"),
            "provider": effective_external.provider_or_default(),
            "inference_time_ms": started.elapsed().as_secs_f64() * 1000.0,
            "resolved_activation": "none",
            "model_info": {},
            "effective_settings": {
                "general_threshold": general_threshold,
                "character_threshold": character_threshold,
                "hide_rating_tags": request.hide_rating_tags,
                "character_tags_first": request.character_tags_first,
                "inference_config": effective_external.model_settings.get(&model_used).cloned().unwrap_or_else(|| json!({}))
            },
            "tags": tags,
            "top_raw_tags": top_raw,
            "warnings": []
        })));
    }
    let model_name = body
        .model_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| tagger_settings.model_name.clone());
    if !local_model_exists(&state, &model_name) {
        return Err(AppError::BadRequest(format!("Unknown model: {model_name}")));
    }
    let base_config = local_model_config(&state, &tagger_settings, &model_name);
    let config = match body
        .inference_config
        .as_ref()
        .filter(|value| value.is_object())
    {
        Some(overrides) => model_config::merge_model_config(&base_config, overrides),
        None => base_config.clone(),
    };
    let tagger = tagger(&state)?.clone();
    let (tags, top_raw, resolved_activation) = tagger
        .predict_one_with_raw(
            image_path,
            request.clone(),
            blacklist,
            model_name.clone(),
            config.clone(),
        )
        .await?;
    let is_custom = custom_models::is_custom_model_id(&model_name);
    let display_name = custom_models::get_model(&state.inner.config.data_dir, &model_name)
        .and_then(|entry| {
            entry
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| model_name.clone());
    let model_details = custom_models::get_model(&state.inner.config.data_dir, &model_name)
        .and_then(|entry| entry.get("model_info").cloned())
        .unwrap_or_else(|| json!({}));
    Ok(Json(json!({
        "success": true,
        "model_used": model_name,
        "display_name": display_name,
        "is_custom": is_custom,
        "provider": device_info()["active"],
        "inference_time_ms": started.elapsed().as_secs_f64() * 1000.0,
        "resolved_activation": resolved_activation,
        "model_info": model_details,
        "effective_settings": {
            "general_threshold": general_threshold,
            "character_threshold": character_threshold,
            "hide_rating_tags": request.hide_rating_tags,
            "character_tags_first": request.character_tags_first,
            "inference_config": model_config::config_json(&config)
        },
        "tags": tags,
        "top_raw_tags": top_raw,
        "warnings": []
    })))
}

pub(crate) async fn source_path(state: &AppState, media_id: i64) -> AppResult<std::path::PathBuf> {
    if state.inner.demo_mode {
        let library = state
            .inner
            .demo
            .as_ref()
            .ok_or_else(|| AppError::Internal("Local gallery is not initialized".into()))?;
        library
            .get(media_id)
            .await
            .map(|item| item.source_path)
            .ok_or(AppError::NotFound)
    } else {
        let media = db::find_media(state.pool()?, media_id)
            .await?
            .ok_or(AppError::NotFound)?;
        resolve_media_path(state, &media.path)
    }
}

#[derive(Clone)]
pub(crate) struct PredictionContext {
    tagger: AiTaggerState,
    request: PredictRequest,
    blacklist: TagBlacklist,
    external: Option<ExternalSettings>,
    model_label: String,
    multi_frame: MultiFrameConfig,
    local_model: String,
    local_config: ModelInferenceConfig,
}

pub(crate) async fn prediction_context(
    state: &AppState,
    mut request: PredictRequest,
) -> AppResult<PredictionContext> {
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    let blacklist = TagBlacklist::new(&tagger_settings);
    let dedup_distance = settings
        .extra
        .get("near_duplicates")
        .and_then(|value| value.get("max_distance"))
        .and_then(Value::as_u64)
        .unwrap_or(31) as u32;
    let multi_frame = frames::multi_frame_config(&tagger_settings, dedup_distance);
    let local_model = resolve_local_model(state, &request.model_name, &tagger_settings.model_name)
        .unwrap_or_else(|_| tagger_settings.model_name.clone());
    let local_config = local_model_config(state, &tagger_settings, &local_model);
    if tagger_settings.external.enabled {
        request.merge_settings(&tagger_settings);
        let external_settings = tagger_settings.external.clone();
        let model_label =
            external::resolve_external_target_model(&external_settings, &request.model_name)
                .map_err(|error| error.into_app_error())?;
        return Ok(PredictionContext {
            tagger: tagger(state)?.clone(),
            request,
            blacklist,
            external: Some(external_settings),
            model_label,
            multi_frame,
            local_model,
            local_config,
        });
    }
    request.model_name = local_model.clone();
    if local_model != MODEL_NAME && !local_model_exists(state, &local_model) {
        return Err(AppError::BadRequest(format!(
            "Unknown model: {}",
            request.model_name
        )));
    }
    request.merge_settings(&tagger_settings);
    Ok(PredictionContext {
        tagger: tagger(state)?.clone(),
        request,
        blacklist,
        external: None,
        model_label: local_model.clone(),
        multi_frame,
        local_model,
        local_config,
    })
}

async fn predict_external_path(
    state: &AppState,
    path: std::path::PathBuf,
    ext: &ExternalSettings,
    model_name: &str,
    context: &PredictionContext,
) -> Result<Vec<PredictedTag>, external::ExternalError> {
    let provider = ext.provider_or_default().to_string();
    let inference_config = if provider == external::PROVIDER_BLOMBOORU_TAGGER {
        external::resolve_external_inference_config(ext, model_name)
    } else {
        None
    };
    let max_side = frames::frame_max_side(inference_config);
    let multi = context.multi_frame;
    let png_frames = tokio::task::spawn_blocking(move || {
        frames::prepare_external_frames(&path, &multi, max_side)
    })
    .await
    .map_err(|error| external::ExternalError::unreachable(error.to_string()))?;
    if png_frames.is_empty() {
        return Ok(Vec::new());
    }
    let frame_tags = external::infer_external_frames(
        ext,
        model_name,
        &png_frames,
        context.request.general_threshold,
        context.request.character_threshold,
        context.request.character_tags_first,
        state.inner.pool.as_ref(),
    )
    .await?;
    Ok(external::aggregate_external_frame_tags(
        &frame_tags,
        external::AggregateOptions {
            general_threshold: context.request.general_threshold,
            character_threshold: context.request.character_threshold,
            consistency: context.multi_frame.consistency(),
            hide_rating_tags: context.request.hide_rating_tags,
            character_tags_first: context.request.character_tags_first,
        },
        &context.blacklist,
    ))
}

/// Local multi-frame aggregation for videos/animated images: sample distinct
/// frames, run the local model on each and apply the same consistency rules.
async fn predict_local_frames(
    context: &PredictionContext,
    path: std::path::PathBuf,
) -> AppResult<Vec<PredictedTag>> {
    let multi = context.multi_frame;
    let frames_path = path.clone();
    let images =
        tokio::task::spawn_blocking(move || frames::prepare_local_frames(&frames_path, &multi))
            .await
            .map_err(|error| AppError::Internal(error.to_string()))?;
    if images.len() <= 1 {
        return context
            .tagger
            .predict_one(
                path,
                context.request.clone(),
                context.blacklist.clone(),
                context.local_model.clone(),
                context.local_config.clone(),
            )
            .await;
    }
    context
        .tagger
        .ensure_loaded_named(&context.local_model, &context.local_config)
        .await?;
    let per_frame_request = PredictRequest {
        general_threshold: context.request.general_threshold,
        character_threshold: context.request.character_threshold,
        copyright_threshold: context.request.general_threshold,
        style_threshold: context.request.general_threshold,
        meta_threshold: context.request.general_threshold,
        rating_threshold: 0.5,
        hide_rating_tags: false,
        character_tags_first: context.request.character_tags_first,
        model_name: context.local_model.clone(),
    };
    let mut empty_settings = TaggerSettings::default();
    empty_settings.blacklisted_tags.clear();
    empty_settings.blacklisted_categories.clear();
    let per_frame_blacklist = TagBlacklist::new(&empty_settings);
    let tagger_clone = context.tagger.clone();
    let model_name = context.local_model.clone();
    let config = context.local_config.clone();
    let frame_tag_lists =
        tokio::task::spawn_blocking(move || -> AppResult<Vec<Vec<external::RawExternalTag>>> {
            let mut out = Vec::with_capacity(images.len());
            for image in images {
                let (tags, _, _) = tagger_clone.predict_dynamic_blocking(
                    image,
                    &per_frame_request,
                    &per_frame_blacklist,
                    &model_name,
                    &config,
                )?;
                out.push(
                    tags.into_iter()
                        .map(|tag| external::RawExternalTag {
                            name: tag.name,
                            category: Some(tag.category),
                            confidence: Some(tag.confidence as f64),
                        })
                        .collect(),
                );
            }
            Ok(out)
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))??;
    Ok(external::aggregate_external_frame_tags(
        &frame_tag_lists,
        external::AggregateOptions {
            general_threshold: context.request.general_threshold,
            character_threshold: context.request.character_threshold,
            consistency: context.multi_frame.consistency(),
            hide_rating_tags: context.request.hide_rating_tags,
            character_tags_first: context.request.character_tags_first,
        },
        &context.blacklist,
    ))
}

pub(crate) async fn predict_with_context(
    state: &AppState,
    path: std::path::PathBuf,
    context: &PredictionContext,
) -> AppResult<Vec<PredictedTag>> {
    if let Some(ext) = &context.external {
        match predict_external_path(state, path.clone(), ext, &context.model_label, context).await {
            Ok(tags) => return Ok(tags),
            Err(error) => {
                let connectivity_failure = matches!(
                    error.message_key,
                    external::MSG_UNREACHABLE | external::MSG_TIMEOUT
                );
                if connectivity_failure
                    && ext.fallback_to_local
                    && (context.local_model == MODEL_NAME && context.tagger.is_downloaded()
                        || custom_models::is_custom_model_id(&context.local_model))
                {
                    tracing::warn!(
                        "External AI tagger unavailable ({}); falling back to local model",
                        error.detail
                    );
                } else {
                    return Err(error.into_app_error());
                }
            }
        }
    }
    if context.multi_frame.effective_max_frames() > 1 {
        return predict_local_frames(context, path).await;
    }
    context
        .tagger
        .predict_one(
            path,
            context.request.clone(),
            context.blacklist.clone(),
            context.local_model.clone(),
            context.local_config.clone(),
        )
        .await
}

async fn predict_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(media_id): Path<i64>,
    Json(request): Json<PredictRequest>,
) -> AppResult<Json<PredictTagsResponse>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let context = prediction_context(&state, request).await?;
    let path = source_path(&state, media_id).await?;
    let tags = predict_with_context(&state, path, &context).await?;
    if unload_after_predict() {
        context.tagger.unload();
    }
    Ok(Json(PredictTagsResponse {
        media_id,
        tags,
        model_used: context.model_label,
    }))
}

async fn predict_batch(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(request): Json<BatchPredictRequest>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let started = Instant::now();
    if request.media_ids.len() > MAX_BATCH_IDS {
        return Err(AppError::BadRequest(format!(
            "Maximum batch size is {MAX_BATCH_IDS}"
        )));
    }
    let context = prediction_context(&state, request.options).await?;
    let concurrency = tagger_concurrency();
    let work_state = state.clone();
    let completed = stream::iter(request.media_ids)
        .map(|media_id| {
            let state = work_state.clone();
            let context = context.clone();
            async move {
                let tags = match source_path(&state, media_id).await {
                    Ok(path) => predict_with_context(&state, path, &context).await.ok(),
                    Err(_) => None,
                };
                (media_id, tags)
            }
        })
        .buffer_unordered(concurrency)
        .collect::<Vec<_>>()
        .await;

    let mut results = Vec::new();
    let mut failed_ids = Vec::new();
    for (media_id, tags) in completed {
        match tags {
            Some(tags) => results.push(PredictTagsResponse {
                media_id,
                tags,
                model_used: context.model_label.clone(),
            }),
            None => failed_ids.push(media_id),
        }
    }
    if unload_after_predict() {
        context.tagger.unload();
    }
    Ok(Json(json!({
        "results": results,
        "failed_ids": failed_ids,
        "model_used": context.model_label,
        "processing_time_ms": started.elapsed().as_secs_f64() * 1000.0
    })))
}

async fn predict_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(request): Json<BatchPredictRequest>,
) -> AppResult<Response> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    if request.media_ids.len() > MAX_BATCH_IDS {
        return Err(AppError::BadRequest(format!(
            "Maximum batch size is {MAX_BATCH_IDS}"
        )));
    }
    let context = prediction_context(&state, request.options).await?;
    let media_ids = request.media_ids;
    let total = media_ids.len();
    let concurrency = tagger_concurrency();
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();

    tokio::spawn(async move {
        let mut items = stream::iter(media_ids)
            .map(|media_id| {
                let state = state.clone();
                let context = context.clone();
                async move {
                    let outcome = match source_path(&state, media_id).await {
                        Ok(path) => predict_with_context(&state, path, &context)
                            .await
                            .map_err(|error| error.to_string()),
                        Err(_) => Err("File not found".to_string()),
                    };
                    (media_id, outcome)
                }
            })
            .buffer_unordered(concurrency);

        let mut progress = 0usize;
        while let Some((media_id, outcome)) = items.next().await {
            progress += 1;
            let event = match outcome {
                Ok(tags) => json!({
                    "type": "result",
                    "media_id": media_id,
                    "tags": tags,
                    "progress": progress,
                    "total": total
                }),
                Err(error) => json!({
                    "type": "error",
                    "media_id": media_id,
                    "error": error,
                    "progress": progress,
                    "total": total
                }),
            };
            if sender
                .send(Event::default().data(event.to_string()))
                .is_err()
            {
                return;
            }
        }
        if unload_after_predict() {
            context.tagger.unload();
        }
        let _ = sender
            .send(Event::default().data(json!({ "type": "complete", "total": total }).to_string()));
    });

    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|event| (Ok(event), receiver))
    });
    Ok(sse(stream))
}

fn sse<S>(stream: S) -> Response
where
    S: Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text(": heartbeat"),
        )
        .into_response()
}
