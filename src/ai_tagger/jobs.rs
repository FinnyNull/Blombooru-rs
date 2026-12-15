//! Background AI tagging jobs (upstream v2.1.0).
//!
//! Jobs are persisted under `<data_dir>/ai_tagger_jobs/<id>/` (`meta.json`,
//! `media_ids.json`, `results.jsonl`) so progress survives page reloads and
//! interrupted/cancelled jobs can be resumed. A single sequential worker owned
//! by `AppStateInner::ai_tagger_jobs` processes queued jobs.

use crate::error::{AppError, AppResult};
use crate::state::AppState;
use axum::http::StatusCode;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

const JOBS_DIR: &str = "ai_tagger_jobs";

fn now_string() -> String {
    Utc::now().to_rfc3339()
}

fn not_found_key(key: &str) -> AppError {
    AppError::External(StatusCode::NOT_FOUND, key.to_string())
}

fn bad_request_key(key: &str) -> AppError {
    AppError::BadRequest(key.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobMeta {
    pub id: String,
    pub status: String,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub updated_at: String,
    #[serde(default)]
    pub banner_dismissed: bool,
    pub settings_snapshot: Value,
    pub total: usize,
    pub processed: usize,
    pub tagged: usize,
    pub skipped: usize,
    pub failed: usize,
    pub has_predictions: bool,
    #[serde(default)]
    pub current_media_id: Option<i64>,
    #[serde(default)]
    pub current_filename: Option<String>,
    #[serde(default)]
    pub frames_done: usize,
    #[serde(default)]
    pub frames_total: usize,
    #[serde(default)]
    pub error: Option<String>,
}

impl JobMeta {
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "running")
    }

    pub fn is_resumable(&self) -> bool {
        matches!(self.status.as_str(), "interrupted" | "cancelled" | "failed")
    }

    pub fn is_banner(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "failed") && !self.banner_dismissed
    }

    pub fn summary(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

struct ManagerInner {
    jobs: HashMap<String, JobMeta>,
    media_ids: HashMap<String, Vec<i64>>,
    results: HashMap<String, HashMap<i64, Value>>,
    queue: VecDeque<String>,
    cancel_tokens: HashMap<String, CancellationToken>,
}

pub struct JobManager {
    dir: PathBuf,
    inner: Mutex<ManagerInner>,
    notify: Notify,
}

impl JobManager {
    pub fn new(data_dir: PathBuf) -> Self {
        let dir = data_dir.join(JOBS_DIR);
        let _ = std::fs::create_dir_all(&dir);
        let mut jobs = HashMap::new();
        let mut media_ids_map = HashMap::new();
        let mut results_map = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let job_dir = entry.path();
                if !job_dir.is_dir() {
                    continue;
                }
                let Some(id) = job_dir
                    .file_name()
                    .and_then(|v| v.to_str())
                    .map(str::to_string)
                else {
                    continue;
                };
                let Ok(meta_bytes) = std::fs::read(job_dir.join("meta.json")) else {
                    continue;
                };
                let Ok(mut meta) = serde_json::from_slice::<JobMeta>(&meta_bytes) else {
                    continue;
                };
                // Any job that was queued/running when the process stopped is
                // resumable rather than lost.
                if meta.is_active() {
                    meta.status = "interrupted".into();
                    meta.finished_at = Some(now_string());
                    meta.updated_at = now_string();
                    meta.current_media_id = None;
                    let _ = write_meta_file(&job_dir, &meta);
                }
                let media_ids: Vec<i64> = std::fs::read(job_dir.join("media_ids.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or_default();
                let results = load_results_file(&job_dir);
                jobs.insert(id.clone(), meta);
                media_ids_map.insert(id.clone(), media_ids);
                results_map.insert(id, results);
            }
        }
        Self {
            dir,
            inner: Mutex::new(ManagerInner {
                jobs,
                media_ids: media_ids_map,
                results: results_map,
                queue: VecDeque::new(),
                cancel_tokens: HashMap::new(),
            }),
            notify: Notify::new(),
        }
    }

    pub async fn list(&self) -> Value {
        let inner = self.inner.lock().await;
        let mut all: Vec<&JobMeta> = inner.jobs.values().collect();
        all.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        let active_count = all.iter().filter(|job| job.is_active()).count();
        let banner_jobs: Vec<Value> = all
            .iter()
            .filter(|job| job.is_banner())
            .map(|job| job.summary())
            .collect();
        let jobs: Vec<Value> = all.iter().map(|job| job.summary()).collect();
        json!({
            "jobs": jobs,
            "active_count": active_count,
            "banner_jobs": banner_jobs
        })
    }

    pub async fn get(&self, job_id: &str) -> AppResult<Value> {
        let inner = self.inner.lock().await;
        inner
            .jobs
            .get(job_id)
            .map(JobMeta::summary)
            .ok_or_else(|| not_found_key("admin.ai_tagger.error_job_not_found"))
    }

    pub async fn results(&self, job_id: &str) -> AppResult<Value> {
        let inner = self.inner.lock().await;
        let meta = inner
            .jobs
            .get(job_id)
            .ok_or_else(|| not_found_key("admin.ai_tagger.error_job_not_found"))?;
        let media_ids = inner.media_ids.get(job_id).cloned().unwrap_or_default();
        let stored = inner.results.get(job_id).cloned().unwrap_or_default();
        let mut results = Vec::new();
        let mut failed_ids = Vec::new();
        for media_id in media_ids {
            if let Some(entry) = stored.get(&media_id) {
                if entry.get("status").and_then(Value::as_str) == Some("ok") {
                    results.push(json!({
                        "media_id": media_id,
                        "tags": entry.get("tags").cloned().unwrap_or_else(|| json!([]))
                    }));
                } else {
                    failed_ids.push(media_id);
                }
            }
        }
        Ok(json!({
            "job": meta.summary(),
            "results": results,
            "failed_ids": failed_ids
        }))
    }

    pub async fn create(&self, state: &AppState, body: &Value) -> AppResult<Value> {
        let media_ids: Vec<i64> = body
            .get("media_ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.as_i64()
                            .or_else(|| item.as_str().and_then(|text| text.parse().ok()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut seen = HashSet::new();
        let media_ids: Vec<i64> = media_ids
            .into_iter()
            .filter(|id| seen.insert(*id))
            .collect();
        if media_ids.is_empty() {
            return Err(bad_request_key("bulk_modal.manual.empty_message"));
        }
        let settings = state.inner.settings.read().await.clone();
        let tagger_settings = crate::ai_tagger::TaggerSettings::from_settings(&settings);
        let external_enabled = tagger_settings.external.enabled;
        let configured_model = if external_enabled {
            if tagger_settings.external.provider_or_default()
                == crate::ai_tagger::external::PROVIDER_BLOMBOORU_TAGGER
            {
                tagger_settings.external.model_name.clone()
            } else {
                tagger_settings.external.provider_or_default().to_string()
            }
        } else {
            tagger_settings.model_name.clone()
        };
        let model_name = body
            .get("model_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or(configured_model);
        if !external_enabled {
            let local_ok = model_name == crate::ai_tagger::MODEL_NAME
                || (crate::ai_tagger::custom_models::is_custom_model_id(&model_name)
                    && crate::ai_tagger::custom_models::get_model(
                        &state.inner.config.data_dir,
                        &model_name,
                    )
                    .is_some());
            if !local_ok {
                return Err(bad_request_key("admin.ai_tagger.error_unknown_model"));
            }
            if model_name == crate::ai_tagger::MODEL_NAME
                && !state
                    .inner
                    .ai_tagger
                    .as_ref()
                    .is_some_and(|tagger| tagger.is_downloaded())
            {
                return Err(bad_request_key(
                    "admin.ai_tagger.error_model_not_downloaded",
                ));
            }
        }
        let general_threshold = body
            .get("general_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(tagger_settings.general_threshold)
            .clamp(0.0, 1.0);
        let character_threshold = body
            .get("character_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(tagger_settings.character_threshold)
            .clamp(0.0, 1.0);
        let hide_rating_tags = body
            .get("hide_rating_tags")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let character_tags_first = body
            .get("character_tags_first")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        // Never persist the external API key in job metadata on disk.
        let mut external_snapshot = tagger_settings.external.masked_json();
        if let Some(object) = external_snapshot.as_object_mut() {
            object.remove("api_key");
            object.remove("has_api_key");
        }
        let snapshot = json!({
            "model_name": model_name,
            "model_display_name": model_name,
            "general_threshold": general_threshold,
            "character_threshold": character_threshold,
            "hide_rating_tags": hide_rating_tags,
            "character_tags_first": character_tags_first,
            "blacklisted_tags": tagger_settings.blacklisted_tags,
            "blacklisted_categories": tagger_settings.blacklisted_categories,
            "inference_config": crate::ai_tagger::model_config::config_json(
                &crate::ai_tagger::custom_models::local_model_config(
                    &state.inner.config.data_dir,
                    &tagger_settings.model_settings,
                    &tagger_settings.model_name
                )
            ),
            "multi_frame": {
                "enabled": tagger_settings.multi_frame_enabled,
                "max_frames": tagger_settings.multi_frame_max_frames,
                "consistency_percent": tagger_settings.multi_frame_consistency
            },
            "external_enabled": external_enabled,
            "external_provider": tagger_settings.external.provider_or_default(),
            "external_url": tagger_settings.external.url,
            "external": external_snapshot,
            "fallback_to_local": tagger_settings.external.fallback_to_local,
            "local_fallback_model_name": tagger_settings.model_name
        });
        let total = media_ids.len();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let now = now_string();
        let meta = JobMeta {
            id: id.clone(),
            status: "queued".into(),
            created_at: now.clone(),
            started_at: None,
            finished_at: None,
            updated_at: now,
            banner_dismissed: false,
            settings_snapshot: snapshot,
            total,
            processed: 0,
            tagged: 0,
            skipped: 0,
            failed: 0,
            has_predictions: false,
            current_media_id: None,
            current_filename: None,
            frames_done: 0,
            frames_total: 0,
            error: None,
        };
        let job_dir = self.dir.join(&id);
        std::fs::create_dir_all(&job_dir)?;
        write_meta_file(&job_dir, &meta)?;
        std::fs::write(
            job_dir.join("media_ids.json"),
            serde_json::to_vec(&media_ids)?,
        )?;
        let job_summary = meta.summary();
        {
            let mut inner = self.inner.lock().await;
            inner.jobs.insert(id.clone(), meta);
            inner.media_ids.insert(id.clone(), media_ids);
            inner.results.insert(id.clone(), HashMap::new());
            inner.queue.push_back(id);
        }
        self.notify.notify_one();
        Ok(json!({ "success": true, "job": job_summary }))
    }

    pub async fn cancel(&self, job_id: &str) -> AppResult<Value> {
        let mut inner = self.inner.lock().await;
        let Some(status) = inner.jobs.get(job_id).map(|meta| meta.status.clone()) else {
            return Err(not_found_key("admin.ai_tagger.error_job_not_found"));
        };
        if status == "queued" {
            let meta_clone = {
                let meta = inner.jobs.get_mut(job_id).expect("checked above");
                meta.status = "cancelled".into();
                meta.finished_at = Some(now_string());
                meta.updated_at = now_string();
                meta.current_media_id = None;
                meta.clone()
            };
            inner.queue.retain(|id| id != job_id);
            let summary = meta_clone.summary();
            let _ = write_meta_file(&self.dir.join(job_id), &meta_clone);
            return Ok(json!({ "success": true, "job": summary }));
        }
        if status == "running" {
            if let Some(token) = inner.cancel_tokens.get(job_id) {
                token.cancel();
            }
        }
        let summary = inner
            .jobs
            .get(job_id)
            .map(JobMeta::summary)
            .unwrap_or(Value::Null);
        Ok(json!({ "success": true, "job": summary }))
    }

    pub async fn resume(&self, job_id: &str) -> AppResult<Value> {
        let mut inner = self.inner.lock().await;
        let Some(existing) = inner.jobs.get(job_id) else {
            return Err(not_found_key("admin.ai_tagger.error_job_not_found"));
        };
        if !existing.is_resumable() {
            return Err(bad_request_key("admin.ai_tagger.error_job_cannot_resume"));
        }
        let job_dir = self.dir.join(job_id);
        if !job_dir.join("media_ids.json").is_file() || !job_dir.join("meta.json").is_file() {
            return Err(bad_request_key("admin.ai_tagger.error_job_data_missing"));
        }
        let already_complete = existing.processed >= existing.total && existing.total > 0;
        let summary = if already_complete {
            let meta = inner.jobs.get_mut(job_id).expect("checked above");
            meta.status = "completed".into();
            meta.finished_at = Some(now_string());
            meta.updated_at = now_string();
            meta.error = None;
            meta.banner_dismissed = false;
            let summary = meta.summary();
            let meta_clone = meta.clone();
            let _ = write_meta_file(&job_dir, &meta_clone);
            summary
        } else {
            let (summary, meta_clone) = {
                let meta = inner.jobs.get_mut(job_id).expect("checked above");
                meta.status = "queued".into();
                meta.error = None;
                meta.finished_at = None;
                meta.banner_dismissed = false;
                meta.updated_at = now_string();
                meta.current_media_id = None;
                (meta.summary(), meta.clone())
            };
            let _ = write_meta_file(&job_dir, &meta_clone);
            if !inner.queue.iter().any(|queued| queued == job_id) {
                inner.queue.push_back(job_id.to_string());
            }
            summary
        };
        drop(inner);
        self.notify.notify_one();
        Ok(json!({ "success": true, "job": summary }))
    }

    pub async fn dismiss_banner(&self, job_id: &str) -> AppResult<Value> {
        let mut inner = self.inner.lock().await;
        let Some(meta) = inner.jobs.get_mut(job_id) else {
            return Err(not_found_key("admin.ai_tagger.error_job_not_found"));
        };
        meta.banner_dismissed = true;
        meta.updated_at = now_string();
        let summary = meta.summary();
        let meta_clone = meta.clone();
        let _ = write_meta_file(&self.dir.join(job_id), &meta_clone);
        Ok(json!({ "success": true, "job": summary }))
    }

    pub async fn delete(&self, job_id: &str) -> AppResult<Value> {
        let mut inner = self.inner.lock().await;
        let Some(meta) = inner.jobs.get(job_id) else {
            return Err(not_found_key("admin.ai_tagger.error_job_not_found"));
        };
        if meta.is_active() {
            return Err(AppError::Conflict(
                "admin.ai_tagger.error_job_delete_active".into(),
            ));
        }
        inner.jobs.remove(job_id);
        inner.media_ids.remove(job_id);
        inner.results.remove(job_id);
        inner.cancel_tokens.remove(job_id);
        let _ = std::fs::remove_dir_all(self.dir.join(job_id));
        Ok(json!({ "success": true, "job_id": job_id }))
    }

    async fn next_queued(&self) -> String {
        loop {
            {
                let mut inner = self.inner.lock().await;
                while let Some(id) = inner.queue.pop_front() {
                    if inner
                        .jobs
                        .get(&id)
                        .is_some_and(|meta| meta.status == "queued")
                    {
                        return id;
                    }
                }
            }
            self.notify.notified().await;
        }
    }

    async fn record_result(
        &self,
        job_id: &str,
        media_id: i64,
        entry: Value,
        new_tags_present: bool,
        failed_item: bool,
    ) {
        {
            let mut inner = self.inner.lock().await;
            if let Some(results) = inner.results.get_mut(job_id) {
                results.insert(media_id, entry.clone());
            }
            if let Some(meta) = inner.jobs.get_mut(job_id) {
                // Only count each media id once (resume may retry an item
                // that failed to persist earlier).
                if meta.processed < meta.total {
                    meta.processed += 1;
                }
                if failed_item {
                    meta.failed += 1;
                } else if new_tags_present {
                    meta.tagged += 1;
                    meta.has_predictions = true;
                } else {
                    meta.skipped += 1;
                }
                meta.updated_at = now_string();
            }
        }
        let job_dir = self.dir.join(job_id);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(job_dir.join("results.jsonl"))
        {
            use std::io::Write;
            if let Ok(line) = serde_json::to_string(&entry) {
                let _ = writeln!(file, "{line}");
            }
        }
        self.flush_meta(job_id).await;
    }

    async fn flush_meta(&self, job_id: &str) {
        let meta = {
            let inner = self.inner.lock().await;
            inner.jobs.get(job_id).cloned()
        };
        if let Some(meta) = meta {
            let _ = write_meta_file(&self.dir.join(job_id), &meta);
        }
    }

    async fn set_status(&self, job_id: &str, status: &str, error: Option<String>, finished: bool) {
        {
            let mut inner = self.inner.lock().await;
            if let Some(meta) = inner.jobs.get_mut(job_id) {
                meta.status = status.to_string();
                meta.error = error;
                meta.updated_at = now_string();
                if status == "running" && meta.started_at.is_none() {
                    meta.started_at = Some(now_string());
                }
                if finished {
                    meta.finished_at = Some(now_string());
                    meta.current_media_id = None;
                    meta.current_filename = None;
                }
            }
        }
        self.flush_meta(job_id).await;
    }
}

fn write_meta_file(job_dir: &Path, meta: &JobMeta) -> std::io::Result<()> {
    std::fs::create_dir_all(job_dir)?;
    let target = job_dir.join("meta.json");
    let tmp = job_dir.join(format!(".meta.tmp.{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(meta).unwrap_or_default())?;
    std::fs::rename(&tmp, &target)
}

fn load_results_file(job_dir: &Path) -> HashMap<i64, Value> {
    let mut results = HashMap::new();
    let Ok(text) = std::fs::read_to_string(job_dir.join("results.jsonl")) else {
        return results;
    };
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(media_id) = value.get("media_id").and_then(Value::as_i64) {
            results.insert(media_id, value);
        }
    }
    results
}

/// Background worker loop. Runs for the lifetime of the process.
pub async fn worker_loop(state: AppState) {
    loop {
        let manager = state.inner.ai_tagger_jobs.clone();
        let job_id = manager.next_queued().await;
        run_job(&state, &job_id).await;
    }
}

async fn run_job(state: &AppState, job_id: &str) {
    let manager = state.inner.ai_tagger_jobs.clone();
    // Use a fresh token per run so a previous cancellation does not leak.
    let token = CancellationToken::new();
    {
        let mut inner = manager.inner.lock().await;
        inner
            .cancel_tokens
            .insert(job_id.to_string(), token.clone());
    }
    manager.set_status(job_id, "running", None, false).await;

    let (snapshot, media_ids, existing_results) = {
        let inner = manager.inner.lock().await;
        let Some(meta) = inner.jobs.get(job_id) else {
            return;
        };
        let media_ids = inner.media_ids.get(job_id).cloned().unwrap_or_default();
        let existing = inner.results.get(job_id).cloned().unwrap_or_default();
        (meta.settings_snapshot.clone(), media_ids, existing)
    };
    let request = crate::ai_tagger::PredictRequest {
        general_threshold: snapshot
            .get("general_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.35),
        character_threshold: snapshot
            .get("character_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.85),
        hide_rating_tags: snapshot
            .get("hide_rating_tags")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        character_tags_first: snapshot
            .get("character_tags_first")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        model_name: snapshot
            .get("model_name")
            .and_then(Value::as_str)
            .unwrap_or(crate::ai_tagger::MODEL_NAME)
            .to_string(),
        ..crate::ai_tagger::PredictRequest::default()
    };
    let context = match crate::routes::ai_tagger::prediction_context(state, request).await {
        Ok(context) => context,
        Err(error) => {
            let detail = error.detail();
            manager
                .set_status(job_id, "failed", Some(detail), true)
                .await;
            return;
        }
    };
    let mut cancelled = false;
    for media_id in media_ids {
        if existing_results.contains_key(&media_id) {
            continue;
        }
        if token.is_cancelled() {
            cancelled = true;
            break;
        }
        let filename = {
            let mut inner = manager.inner.lock().await;
            if let Some(meta) = inner.jobs.get_mut(job_id) {
                meta.current_media_id = Some(media_id);
                meta.updated_at = now_string();
            }
            media_filename(state, media_id).await
        };
        {
            let mut inner = manager.inner.lock().await;
            if let Some(meta) = inner.jobs.get_mut(job_id) {
                meta.current_filename = filename;
            }
        }
        manager.flush_meta(job_id).await;
        match crate::routes::ai_tagger::source_path(state, media_id).await {
            Ok(path) => {
                match crate::routes::ai_tagger::predict_with_context(state, path, &context).await {
                    Ok(tags) => {
                        let names: Vec<String> = tags.into_iter().map(|tag| tag.name).collect();
                        let has_tags = !names.is_empty();
                        let entry = json!({
                            "media_id": media_id,
                            "status": "ok",
                            "tags": names,
                            "has_new_tags": has_tags
                        });
                        manager
                            .record_result(job_id, media_id, entry, has_tags, false)
                            .await;
                    }
                    Err(error) => {
                        let entry = json!({
                            "media_id": media_id,
                            "status": "error",
                            "error": error.detail()
                        });
                        manager
                            .record_result(job_id, media_id, entry, false, true)
                            .await;
                    }
                }
            }
            Err(error) => {
                let entry = json!({
                    "media_id": media_id,
                    "status": "error",
                    "error": error.detail()
                });
                manager
                    .record_result(job_id, media_id, entry, false, true)
                    .await;
            }
        }
    }
    {
        let mut inner = manager.inner.lock().await;
        inner.cancel_tokens.remove(job_id);
    }
    if cancelled || token.is_cancelled() {
        manager.set_status(job_id, "cancelled", None, true).await;
    } else {
        manager.set_status(job_id, "completed", None, true).await;
    }
}

async fn media_filename(state: &AppState, media_id: i64) -> Option<String> {
    if state.inner.demo_mode {
        state
            .inner
            .demo
            .as_ref()?
            .get(media_id)
            .await
            .map(|item| item.media.filename)
    } else {
        let pool = state.inner.pool.as_ref()?;
        crate::db::find_media(pool, media_id)
            .await
            .ok()
            .flatten()
            .map(|media| media.filename)
    }
}
