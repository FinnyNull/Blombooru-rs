use crate::ai_tagger::{
    downloader, model_info,
    runtime::{cancel_download, device_info, runtime_available, runtime_error},
    unload_after_predict, AiTaggerState, BatchPredictRequest, PredictRequest, PredictTagsResponse,
    TagBlacklist, TaggerSettings, TaggerSettingsUpdate, MODEL_NAME, MODEL_REPO, MODEL_SIZE_MB,
};
use crate::auth::require_admin_or_demo;
use crate::db;
use crate::demo;
use crate::error::{AppError, AppResult};
use crate::media::resolve_media_path;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Uri};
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

const MAX_BATCH_IDS: usize = 5000;
const DEFAULT_CONCURRENCY: usize = 4;
const MAX_CONCURRENCY: usize = 8;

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
        .route("/settings", get(get_settings).put(update_settings))
        .route("/model-status/{model_name}", get(model_status))
        .route("/download/{model_name}", post(download_model))
        .route("/download/{model_name}/cancel", post(cancel_model_download))
        .route("/cancel-download", post(cancel_all_downloads))
        .route("/model/{model_name}", delete(delete_model))
        .route("/load", post(load_model))
        .route("/predict/{media_id}", post(predict_tags))
        .route("/predict-batch", post(predict_batch))
        .route("/predict-stream", post(predict_stream))
}

fn tagger(state: &AppState) -> AppResult<&AiTaggerState> {
    state
        .inner
        .ai_tagger
        .as_ref()
        .ok_or_else(|| AppError::Internal("AI tagger is not initialized".into()))
}

async fn status(State(state): State<AppState>) -> Json<Value> {
    let error = runtime_error();
    let available = error.is_none();
    let loaded = available && tagger(&state).is_ok_and(|tagger| tagger.is_loaded());
    Json(json!({
        "available": available,
        "error": error,
        "loaded": loaded,
        "device": device_info(),
        "current_model": loaded.then_some(MODEL_NAME),
        "available_models": [MODEL_NAME]
    }))
}

async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let tagger = tagger(&state)?;
    let available = runtime_available();
    Ok(Json(json!([model_info(tagger, available)])))
}

async fn get_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    let mut value = tagger_settings.to_json();
    let error = runtime_error();
    value["available"] = json!(error.is_none());
    if let Some(error) = error {
        value["error"] = json!(error);
    }
    value["available_models"] = json!([MODEL_NAME]);
    value["repo_id"] = json!(MODEL_REPO);
    value["download_size_mb"] = json!(MODEL_SIZE_MB);
    Ok(Json(value))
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
    tagger_settings.apply_update(update)?;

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

    let mut value = tagger_settings.to_json();
    value["success"] = json!(true);
    value["available"] = json!(runtime_available());
    value["available_models"] = json!([MODEL_NAME]);
    Ok(Json(value))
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
    validate_model(&model_name)?;
    let tagger = tagger(&state)?;
    Ok(Json(model_info(tagger, runtime_available())))
}

async fn download_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(model_name): Path<String>,
) -> AppResult<Response> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    validate_model(&model_name)?;
    let tagger = tagger(&state)?;
    if tagger.is_downloaded() {
        tagger.ensure_loaded().await?;
        let event = Event::default().data(
            json!({
                "type": "complete",
                "model": MODEL_NAME,
                "optimal_batch_size": 1,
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
    validate_model(&model_name)?;
    tagger(&state)?.delete_model()?;
    Ok(Json(json!({ "success": true, "model_name": model_name })))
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
    let model_name = query.model_name.unwrap_or_else(|| MODEL_NAME.into());
    validate_model(&model_name)?;
    tagger(&state)?.ensure_loaded().await?;
    Ok(Json(json!({
        "success": true,
        "model": model_name,
        "optimal_batch_size": 1,
        "message": format!("Model {model_name} loaded successfully")
    })))
}

async fn source_path(state: &AppState, media_id: i64) -> AppResult<std::path::PathBuf> {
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

async fn prediction_context(
    state: &AppState,
    mut request: PredictRequest,
) -> AppResult<(AiTaggerState, PredictRequest, TagBlacklist)> {
    request.validate()?;
    let settings = state.inner.settings.read().await.clone();
    let tagger_settings = TaggerSettings::from_settings(&settings);
    request.merge_settings(&tagger_settings);
    Ok((
        tagger(state)?.clone(),
        request,
        TagBlacklist::new(&tagger_settings),
    ))
}

async fn predict_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(media_id): Path<i64>,
    Json(request): Json<PredictRequest>,
) -> AppResult<Json<PredictTagsResponse>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let (tagger, request, blacklist) = prediction_context(&state, request).await?;
    let path = source_path(&state, media_id).await?;
    let tags = tagger.predict_one(path, request, blacklist).await?;
    if unload_after_predict() {
        tagger.unload();
    }
    Ok(Json(PredictTagsResponse {
        media_id,
        tags,
        model_used: MODEL_NAME.into(),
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
    let (tagger, options, blacklist) = prediction_context(&state, request.options).await?;
    let concurrency = tagger_concurrency();
    let work_state = state.clone();
    let work_tagger = tagger.clone();
    let completed = stream::iter(request.media_ids)
        .map(|media_id| {
            let state = work_state.clone();
            let tagger = work_tagger.clone();
            let options = options.clone();
            let blacklist = blacklist.clone();
            async move {
                let tags = match source_path(&state, media_id).await {
                    Ok(path) => tagger.predict_one(path, options, blacklist).await.ok(),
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
                model_used: MODEL_NAME.into(),
            }),
            None => failed_ids.push(media_id),
        }
    }
    if unload_after_predict() {
        tagger.unload();
    }
    Ok(Json(json!({
        "results": results,
        "failed_ids": failed_ids,
        "model_used": MODEL_NAME,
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
    let (tagger, options, blacklist) = prediction_context(&state, request.options).await?;
    let media_ids = request.media_ids;
    let total = media_ids.len();
    let concurrency = tagger_concurrency();
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();

    tokio::spawn(async move {
        let work_tagger = tagger.clone();
        let mut items = stream::iter(media_ids)
            .map(|media_id| {
                let state = state.clone();
                let tagger = work_tagger.clone();
                let options = options.clone();
                let blacklist = blacklist.clone();
                async move {
                    let outcome = match source_path(&state, media_id).await {
                        Ok(path) => tagger
                            .predict_one(path, options, blacklist)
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
            tagger.unload();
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
