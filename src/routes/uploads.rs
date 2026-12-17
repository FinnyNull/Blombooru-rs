use crate::auth::require_write;
use crate::db;
use crate::error::{AppError, AppResult};
use crate::media::{
    extension, load_image, media_type, normalize_rating, sanitize_filename, serve_file,
    upload_extension,
};
use crate::metadata::{self, ParsedMetadata};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path as FsPath, PathBuf};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/sessions", post(create_session))
        .route(
            "/sessions/{session_id}",
            get(get_session).delete(delete_session),
        )
        .route("/sessions/{session_id}/files", post(stage_file))
        .route(
            "/sessions/{session_id}/untracked-files",
            post(add_untracked_file),
        )
        .route(
            "/sessions/{session_id}/untracked-files/batch",
            post(add_untracked_files_batch),
        )
        .route(
            "/sessions/{session_id}/near-duplicates",
            get(near_duplicates),
        )
        .route("/sessions/{session_id}/pending", get(pending))
        .route("/sessions/{session_id}/commit", post(commit))
        .route(
            "/sessions/{session_id}/items/bulk-update",
            post(bulk_update).patch(bulk_update),
        )
        .route(
            "/sessions/{session_id}/items/{item_id}",
            get(get_item).patch(update_item).delete(delete_item),
        )
        .route(
            "/sessions/{session_id}/items/{item_id}/thumbnail",
            get(item_thumbnail),
        )
        .route(
            "/sessions/{session_id}/items/{item_id}/file",
            get(item_file),
        )
        .layer(DefaultBodyLimit::max(512 * 1024 * 1024))
}

async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let session_id = Uuid::new_v4();
    sqlx::query("INSERT INTO upload_sessions (session_id) VALUES ($1)")
        .bind(session_id)
        .execute(state.pool()?)
        .await?;
    Ok(Json(json!({ "session_id": session_id })))
}

async fn get_session(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let session = sqlx::query_as::<_, (DateTime<Utc>, DateTime<Utc>)>(
        "SELECT created_at, updated_at FROM upload_sessions WHERE session_id = $1",
    )
    .bind(session_id)
    .fetch_optional(state.pool()?)
    .await?
    .ok_or(AppError::NotFound)?;
    let items = load_items(state.pool()?, session_id).await?;
    Ok(Json(
        json!({ "session_id": session_id, "created_at": session.0, "updated_at": session.1, "items": items }),
    ))
}

async fn delete_session(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    // Only remove files copied into the session staging area. Untracked
    // in-place imports set `source_path` and point `staged_path` at the
    // original library file, which must survive cancelling/reloading the scan.
    let paths = sqlx::query_scalar::<_, String>(
        "SELECT staged_path FROM upload_items WHERE session_id = $1 AND source_path IS NULL",
    )
    .bind(session_id)
    .fetch_all(state.pool()?)
    .await?;
    sqlx::query("DELETE FROM upload_sessions WHERE session_id = $1")
        .bind(session_id)
        .execute(state.pool()?)
        .await?;
    for path in paths {
        let _ = tokio::fs::remove_file(path).await;
    }
    let _ = tokio::fs::remove_dir_all(
        state
            .inner
            .config
            .data_dir
            .join("uploads")
            .join(session_id.to_string()),
    )
    .await;
    Ok(Json(
        json!({ "status": "deleted", "session_id": session_id }),
    ))
}

async fn stage_file(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
    mut multipart: Multipart,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM upload_sessions WHERE session_id = $1)",
    )
    .bind(session_id)
    .fetch_one(state.pool()?)
    .await?;
    if !exists {
        return Err(AppError::NotFound);
    }

    let mut file = None;
    let mut filename = String::new();
    let mut rating = None;
    let mut source = None;
    let mut description = None;
    let mut relative_path = None;
    let mut base_tags = Vec::new();
    let mut album_ids = Vec::new();
    let mut custom_date = None;
    let mut sidecar = None;
    let mut sidecar_name = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::BadRequest(error.to_string()))?
    {
        match field.name().unwrap_or("") {
            "file" => {
                filename = field.file_name().unwrap_or("upload").to_owned();
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                if bytes.len() as u64 > state.inner.config.max_upload_mb.saturating_mul(1024 * 1024)
                {
                    return Err(AppError::PayloadTooLarge);
                }
                file = Some(bytes);
            }
            "sidecar" => {
                let name = field.file_name().unwrap_or("sidecar.json").to_owned();
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                if bytes.len() as u64 > 5 * 1024 * 1024 {
                    return Err(AppError::PayloadTooLarge);
                }
                sidecar = Some(bytes);
                sidecar_name = Some(name);
            }
            "rating" | "base_rating" => {
                rating = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?,
                )
            }
            "source" | "base_source" => {
                source = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?,
                )
            }
            "description" | "base_description" => {
                description = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?,
                )
            }
            "relative_path" => {
                relative_path = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?,
                )
            }
            "tags" | "base_tags" => {
                let value = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                base_tags = value
                    .split(|ch: char| ch == ',' || ch.is_whitespace())
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "album_ids" | "base_album_ids" => {
                let value = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                album_ids = value
                    .split(',')
                    .filter_map(|value| value.trim().parse::<i64>().ok())
                    .collect();
            }
            "custom_date" => {
                let value = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                custom_date = DateTime::parse_from_rfc3339(&value)
                    .ok()
                    .map(|value| value.with_timezone(&Utc));
            }
            _ => {
                let _ = field.bytes().await;
            }
        }
    }
    let bytes = file.ok_or_else(|| AppError::BadRequest("A file is required".into()))?;
    let filename = sanitize_filename(&filename);
    let detected = infer::get(&bytes)
        .map(|kind| kind.mime_type())
        .unwrap_or("application/octet-stream");
    let (file_type, mime_type) = media_type(&filename, detected)
        .ok_or_else(|| AppError::BadRequest("Unsupported media type".into()))?;
    let hash = hex::encode(Sha256::digest(&bytes));
    if db::find_media_by_hash(state.pool()?, &hash)
        .await?
        .is_some()
    {
        return Err(AppError::Conflict("This media already exists".into()));
    }
    let item_id = Uuid::new_v4();
    let dir = state
        .inner
        .config
        .data_dir
        .join("uploads")
        .join(session_id.to_string());
    tokio::fs::create_dir_all(&dir).await?;
    let ext = upload_extension(&filename, mime_type);
    let staged_name = format!("{item_id}.{ext}");
    let staged_path = dir.join(&staged_name);
    tokio::fs::write(&staged_path, &bytes).await?;
    let sidecar_path = match (sidecar, sidecar_name) {
        (Some(bytes), Some(name)) => {
            let path = dir.join(format!("{item_id}_{}", sanitize_filename(&name)));
            tokio::fs::write(&path, &bytes).await?;
            Some(path)
        }
        _ => None,
    };
    let thumb_ext = if file_type == "video" { "jpg" } else { "png" };
    // Keep the thumbnail name distinct from the staged original. Otherwise a
    // PNG upload (`{item_id}.png`) is overwritten by its own thumbnail before
    // metadata is parsed.
    let thumb_path = dir.join(format!("{item_id}_thumb.{thumb_ext}"));
    let inspected = tokio::task::spawn_blocking({
        let path = staged_path.clone();
        let thumb = thumb_path.clone();
        let file_type = file_type.to_owned();
        let sidecar = sidecar_path.clone();
        move || inspect_with_metadata(&path, &thumb, &file_type, sidecar.as_deref())
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?;
    let (metadata, parsed) = match inspected {
        Ok(value) => value,
        Err(error) => {
            let _ = tokio::fs::remove_file(&staged_path).await;
            if let Some(sidecar) = &sidecar_path {
                let _ = tokio::fs::remove_file(sidecar).await;
            }
            return Err(error);
        }
    };
    let mut tag_entries = Vec::new();
    for name in base_tags {
        merge_tag_entry(&mut tag_entries, &name, None);
    }
    for (name, category) in &parsed.tags {
        merge_tag_entry(&mut tag_entries, name, Some(category));
    }
    let tags = tag_entries
        .into_iter()
        .map(|(name, category)| {
            json!({ "name": name, "category": category, "rating": "none", "is_new": true, "source": "user", "user_assigned": true, "implied": false, "implied_by": [] })
        })
        .collect::<Vec<_>>();
    // Explicit form fields win; parsed metadata only fills the gaps.
    let rating = rating
        .filter(|value| !value.trim().is_empty())
        .or_else(|| parsed.rating.clone())
        .unwrap_or_else(|| "safe".to_owned());
    let source = source
        .filter(|value| !value.is_empty())
        .or_else(|| parsed.source.clone());
    let description = description
        .filter(|value| !value.is_empty())
        .or_else(|| parsed.description.clone());
    let custom_date = custom_date.or_else(|| parse_metadata_date(parsed.date.as_deref()));
    sqlx::query(
        "INSERT INTO upload_items (item_id, session_id, filename, staged_path, thumbnail_path, hash, file_size, file_type, mime_type, \
         width, height, duration, rating, source, description, tags, album_ids, relative_path, custom_date, metadata_source) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13::rating_enum,$14,$15,$16,$17,$18,$19,$20)",
    )
    .bind(item_id).bind(session_id).bind(&filename).bind(staged_path.to_string_lossy().to_string())
    .bind(if metadata.has_thumbnail {
        Some(thumb_path.to_string_lossy().to_string())
    } else {
        None
    }).bind(&hash).bind(bytes.len() as i64).bind(file_type).bind(mime_type)
    .bind(metadata.width).bind(metadata.height).bind(metadata.duration).bind(normalize_rating(&rating)?)
    .bind(source).bind(description).bind(json!(tags)).bind(json!(album_ids)).bind(relative_path).bind(custom_date)
    .bind(parsed.confidence)
    .execute(state.pool()?).await?;
    touch_session(state.pool()?, session_id).await?;
    get_item(State(state), Path((session_id, item_id)), headers, uri).await
}

#[derive(Debug, Deserialize)]
struct UntrackedFileRequest {
    file_path: String,
    relative_path: Option<String>,
    base_rating: Option<String>,
    base_source: Option<String>,
    base_description: Option<String>,
    base_tags: Option<String>,
    base_album_ids: Option<String>,
    custom_date: Option<String>,
    booru_date: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UntrackedBatchRequest {
    files: Vec<UntrackedFileRequest>,
}

async fn add_untracked_file(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<UntrackedFileRequest>,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    Ok(Json(
        add_untracked_file_for_session(&state, session_id, payload).await?,
    ))
}

async fn add_untracked_files_batch(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<UntrackedBatchRequest>,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM upload_sessions WHERE session_id = $1)",
    )
    .bind(session_id)
    .fetch_one(state.pool()?)
    .await?;
    if !exists {
        return Err(AppError::NotFound);
    }
    if payload.files.len() > 200 {
        return Err(AppError::BadRequest(
            "Too many files in batch (maximum 200)".into(),
        ));
    }
    if payload.files.is_empty() {
        return Ok(Json(json!({ "results": [], "items": [] })));
    }
    let results = stream::iter(payload.files.into_iter().map(|file| {
        let state = &state;
        async move {
            let file_path = file.file_path.clone();
            match add_untracked_file_for_session(state, session_id, file).await {
                Ok(item) => json!({ "file_path": file_path, "status": "added", "item": item }),
                Err(AppError::Conflict(detail)) => {
                    json!({ "file_path": file_path, "status": "duplicate", "error": detail })
                }
                Err(error) => {
                    json!({ "file_path": file_path, "status": "failed", "error": error.detail() })
                }
            }
        }
    }))
    .buffered(4)
    .collect::<Vec<_>>()
    .await;
    let items = results
        .iter()
        .filter(|result| result["status"] == "added")
        .filter_map(|result| result.get("item").cloned())
        .collect::<Vec<_>>();
    Ok(Json(json!({ "results": results, "items": items })))
}

async fn add_untracked_file_for_session(
    state: &AppState,
    session_id: Uuid,
    payload: UntrackedFileRequest,
) -> AppResult<Value> {
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM upload_sessions WHERE session_id = $1)",
    )
    .bind(session_id)
    .fetch_one(state.pool()?)
    .await?;
    if !exists {
        return Err(AppError::NotFound);
    }

    let root = state.inner.media_root.clone();
    let candidate = PathBuf::from(&payload.file_path);
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    let path = candidate.canonicalize().map_err(|_| AppError::NotFound)?;
    if !path.starts_with(&root) {
        return Err(AppError::Forbidden);
    }

    // Untracked files already live in the library: hash and preview them in
    // place instead of copying the bytes into a staging folder.
    let file_meta = tokio::fs::metadata(&path).await?;
    if file_meta.len() > state.inner.config.max_upload_mb.saturating_mul(1024 * 1024) {
        return Err(AppError::PayloadTooLarge);
    }
    let raw_filename = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("upload");
    let filename = sanitize_filename(raw_filename);
    let (file_type, mime_type) = media_type(&filename, "")
        .ok_or_else(|| AppError::BadRequest("Unsupported media type".into()))?;
    let hash = tokio::task::spawn_blocking({
        let path = path.clone();
        move || crate::hash_index::sha256_file(&path)
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?
    .map_err(|error| AppError::Internal(format!("Unable to hash media: {error}")))?;
    if db::find_media_by_hash(state.pool()?, &hash)
        .await?
        .is_some()
    {
        return Err(AppError::Conflict("This media already exists".into()));
    }

    let base_tags = payload.base_tags.unwrap_or_default();
    let album_ids = payload
        .base_album_ids
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter_map(|value| value.trim().parse::<i64>().ok())
        .collect::<Vec<_>>();
    let relative_path = payload
        .relative_path
        .filter(|value| !value.is_empty())
        .or_else(|| {
            path.strip_prefix(&root)
                .ok()
                .map(|value| value.to_string_lossy().replace('\\', "/"))
        });

    let item_id = Uuid::new_v4();
    let dir = state
        .inner
        .config
        .data_dir
        .join("uploads")
        .join(session_id.to_string());
    tokio::fs::create_dir_all(&dir).await?;
    let thumb_ext = if file_type == "video" { "jpg" } else { "png" };
    let thumb_path = dir.join(format!("{item_id}_thumb.{thumb_ext}"));
    let inspected = tokio::task::spawn_blocking({
        let source = path.clone();
        let thumb = thumb_path.clone();
        let file_type = file_type.to_owned();
        move || inspect_with_metadata(&source, &thumb, &file_type, None)
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?;
    let (metadata, parsed) = match inspected {
        Ok(value) => value,
        Err(error) => {
            let _ = tokio::fs::remove_file(&thumb_path).await;
            return Err(error);
        }
    };
    // `staged_path` points at the user's file; `source_path` marks the item
    // as an in-place import so commit never writes or deletes the original.
    let staged_path = path.to_string_lossy().to_string();

    // Explicit fields win; metadata parsed from the file only fills the gaps.
    let rating = match payload
        .base_rating
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        Some(value) => normalize_rating(value)?,
        None => normalize_rating(parsed.rating.as_deref().unwrap_or("safe")).unwrap_or("safe"),
    };
    let source = payload
        .base_source
        .filter(|value| !value.is_empty())
        .or_else(|| parsed.source.clone());
    let description = payload
        .base_description
        .filter(|value| !value.is_empty())
        .or_else(|| parsed.description.clone());
    let custom_date = payload
        .custom_date
        .as_deref()
        .or(payload.booru_date.as_deref())
        .and_then(|value| parse_metadata_date(Some(value)))
        .or_else(|| parse_metadata_date(parsed.date.as_deref()));
    let mut tag_entries = Vec::new();
    for name in base_tags
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|value| !value.is_empty())
    {
        merge_tag_entry(&mut tag_entries, name, None);
    }
    for (name, category) in &parsed.tags {
        merge_tag_entry(&mut tag_entries, name, Some(category));
    }
    let tags = tag_entries
        .into_iter()
        .map(|(name, category)| {
            json!({ "name": name, "category": category, "rating": "none", "is_new": true, "source": "user", "user_assigned": true, "implied": false, "implied_by": [] })
        })
        .collect::<Vec<_>>();

    sqlx::query(
        "INSERT INTO upload_items (item_id, session_id, filename, staged_path, thumbnail_path, hash, file_size, file_type, mime_type, \
         width, height, duration, rating, source, description, tags, album_ids, relative_path, custom_date, source_path, metadata_source) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13::rating_enum,$14,$15,$16,$17,$18,$19,$20,$21)",
    )
    .bind(item_id).bind(session_id).bind(&filename).bind(&staged_path)
    .bind(if metadata.has_thumbnail {
        Some(thumb_path.to_string_lossy().to_string())
    } else {
        None
    }).bind(&hash).bind(file_meta.len() as i64).bind(file_type).bind(mime_type)
    .bind(metadata.width).bind(metadata.height).bind(metadata.duration).bind(rating)
    .bind(source).bind(description).bind(json!(tags)).bind(json!(album_ids)).bind(relative_path).bind(custom_date)
    .bind(Some(staged_path.clone()))
    .bind(parsed.confidence)
    .execute(state.pool()?).await?;
    touch_session(state.pool()?, session_id).await?;
    load_item(state.pool()?, session_id, item_id)
        .await?
        .ok_or(AppError::NotFound)
}

fn inspect_with_metadata(
    path: &FsPath,
    thumb: &FsPath,
    file_type: &str,
    sidecar: Option<&FsPath>,
) -> AppResult<(StagedMetadata, ParsedMetadata)> {
    let staged = inspect_staged(path, thumb, file_type)?;
    let parsed = match sidecar {
        Some(sidecar) => metadata::parse_with_sidecar(path, Some(sidecar)),
        None => metadata::parse(path),
    };
    Ok((staged, parsed))
}

fn parse_metadata_date(value: Option<&str>) -> Option<DateTime<Utc>> {
    value
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

/// Add a tag to the upload item, keeping explicit category prefixes and
/// upgrading a general category when parsed metadata is more specific.
fn merge_tag_entry(entries: &mut Vec<(String, String)>, raw: &str, parsed_category: Option<&str>) {
    let (explicit_category, name) = match parsed_category {
        Some(category) => (category, raw.to_owned()),
        None => db::split_category(raw),
    };
    if let Some(existing) = entries
        .iter_mut()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(&name))
    {
        if existing.1 == "general" && explicit_category != "general" {
            existing.1 = explicit_category.to_owned();
        }
    } else {
        entries.push((name, explicit_category.to_owned()));
    }
}

fn inspect_staged(path: &FsPath, thumb: &FsPath, file_type: &str) -> AppResult<StagedMetadata> {
    if file_type == "video" {
        let output = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height,duration",
                "-of",
                "json",
                path.to_str().unwrap_or(""),
            ])
            .output()
            .map_err(|error| AppError::Internal(format!("ffprobe is required: {error}")))?;
        if !output.status.success() {
            return Err(AppError::BadRequest("Invalid video".into()));
        }
        let value: Value = serde_json::from_slice(&output.stdout)?;
        let stream = &value["streams"][0];
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-i",
                path.to_str().unwrap_or(""),
                "-frames:v",
                "1",
                "-vf",
                "scale=400:400:force_original_aspect_ratio=decrease",
                thumb.to_str().unwrap_or(""),
            ])
            .status()
            .map_err(|error| AppError::Internal(format!("ffmpeg is required: {error}")))?;
        return Ok(StagedMetadata {
            width: stream["width"]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok()),
            height: stream["height"]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok()),
            duration: stream["duration"]
                .as_str()
                .and_then(|value| value.parse().ok()),
            has_thumbnail: status.success(),
        });
    }
    let mut converted: Option<PathBuf> = None;
    let image = match load_image(path) {
        Ok(image) => image,
        Err(error) => {
            let ext = extension(path.to_string_lossy().as_ref());
            if matches!(ext.as_str(), "heic" | "heif" | "avif") {
                let temporary = thumb.with_extension("heic.jpg");
                crate::media::transcode_heic(path, &temporary)?;
                let image = load_image(&temporary)
                    .map_err(|error| AppError::BadRequest(format!("Invalid image: {error}")))?;
                converted = Some(temporary);
                image
            } else {
                return Err(AppError::BadRequest(format!("Invalid image: {error}")));
            }
        }
    };
    let width = i32::try_from(image.width()).ok();
    let height = i32::try_from(image.height()).ok();
    image
        .thumbnail(400, 400)
        .save_with_format(thumb, image::ImageFormat::Png)?;
    if let Some(converted) = converted {
        let _ = std::fs::remove_file(converted);
    }
    Ok(StagedMetadata {
        width,
        height,
        duration: None,
        has_thumbnail: true,
    })
}

struct StagedMetadata {
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<f64>,
    has_thumbnail: bool,
}

async fn get_item(
    State(state): State<AppState>,
    Path((session_id, item_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let item = load_item(state.pool()?, session_id, item_id)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(item))
}

async fn update_item(
    State(state): State<AppState>,
    Path((session_id, item_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    uri: Uri,
    Json(update): Json<Value>,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let existing = load_item_rows(state.pool()?, session_id)
        .await?
        .into_iter()
        .find(|row| row.item_id == item_id)
        .ok_or(AppError::NotFound)?;
    let current_rating = existing.rating.clone();
    let rating = update
        .get("rating")
        .and_then(Value::as_str)
        .map(normalize_rating)
        .transpose()?
        .unwrap_or(&current_rating);
    let has_source = update.get("source").is_some();
    let source = update
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let has_description = update.get("description").is_some();
    let description = update
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let tags = update.get("tags").cloned().unwrap_or(existing.tags);
    let album_ids = update
        .get("album_ids")
        .cloned()
        .unwrap_or(existing.album_ids);
    let has_parent_media = update.get("parent_media_id").is_some();
    let parent_media_id = update.get("parent_media_id").and_then(Value::as_i64);
    let has_parent_item = update.get("parent_item_id").is_some();
    let parent_item_id = update
        .get("parent_item_id")
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok());
    let child_media_ids = update
        .get("child_media_ids")
        .cloned()
        .unwrap_or(existing.child_media_ids);
    let has_custom_date = update.get("custom_date").is_some();
    let custom_date = update
        .get("custom_date")
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc));
    sqlx::query(
        "UPDATE upload_items SET rating = $1::rating_enum, \
         source = CASE WHEN $2 THEN $3 ELSE source END, \
         description = CASE WHEN $4 THEN $5 ELSE description END, \
         tags = $6, album_ids = $7, \
         custom_date = CASE WHEN $8 THEN COALESCE($9, now()) ELSE custom_date END, \
         parent_media_id = CASE WHEN $12 THEN $13 ELSE parent_media_id END, \
         parent_item_id = CASE WHEN $14 THEN $15::uuid ELSE parent_item_id END, \
         child_media_ids = $16, \
         updated_at = now() WHERE session_id = $10 AND item_id = $11",
    )
    .bind(rating)
    .bind(has_source)
    .bind(source)
    .bind(has_description)
    .bind(description)
    .bind(tags)
    .bind(album_ids)
    .bind(has_custom_date)
    .bind(custom_date)
    .bind(session_id)
    .bind(item_id)
    .bind(has_parent_media)
    .bind(parent_media_id)
    .bind(has_parent_item)
    .bind(parent_item_id)
    .bind(child_media_ids)
    .execute(state.pool()?)
    .await?;
    touch_session(state.pool()?, session_id).await?;
    get_item(State(state), Path((session_id, item_id)), headers, uri).await
}

async fn delete_item(
    State(state): State<AppState>,
    Path((session_id, item_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let (path, source_path, thumbnail_path) =
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT staged_path, source_path, thumbnail_path FROM upload_items WHERE session_id = $1 AND item_id = $2",
        )
    .bind(session_id)
    .bind(item_id)
    .fetch_optional(state.pool()?)
    .await?
    .ok_or(AppError::NotFound)?;
    sqlx::query("DELETE FROM upload_items WHERE session_id = $1 AND item_id = $2")
        .bind(session_id)
        .bind(item_id)
        .execute(state.pool()?)
        .await?;
    if let Some(thumbnail_path) = thumbnail_path {
        let _ = tokio::fs::remove_file(thumbnail_path).await;
    }
    if source_path.is_none() {
        let _ = tokio::fs::remove_file(path).await;
    }
    let empty = sqlx::query_scalar::<_, bool>(
        "SELECT NOT EXISTS(SELECT 1 FROM upload_items WHERE session_id = $1)",
    )
    .bind(session_id)
    .fetch_one(state.pool()?)
    .await?;
    Ok(Json(
        json!({ "status": "deleted", "item_id": item_id, "session_empty": empty }),
    ))
}

async fn item_thumbnail(
    State(state): State<AppState>,
    Path((session_id, item_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    // Staged files are unpublished, so this endpoint must stay write-only.
    require_write(&state, &headers, &uri).await?;
    let path = sqlx::query_scalar::<_, String>(
        "SELECT thumbnail_path FROM upload_items WHERE session_id = $1 AND item_id = $2",
    )
    .bind(session_id)
    .bind(item_id)
    .fetch_optional(state.pool()?)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(serve_file(PathBuf::from(path)).await)
}

async fn item_file(
    State(state): State<AppState>,
    Path((session_id, item_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    // Staged files are unpublished, so this endpoint must stay write-only.
    require_write(&state, &headers, &uri).await?;
    let path = sqlx::query_scalar::<_, String>(
        "SELECT staged_path FROM upload_items WHERE session_id = $1 AND item_id = $2",
    )
    .bind(session_id)
    .bind(item_id)
    .fetch_optional(state.pool()?)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(serve_file(PathBuf::from(path)).await)
}

async fn commit(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    let items = load_item_rows(state.pool()?, session_id).await?;
    let mut results = Vec::new();
    let mut created = 0;
    let mut duplicates = 0;
    let mut failed = 0;
    let mut created_relations: Vec<CreatedRelation> = Vec::new();
    for item in items {
        let tags = item
            .tags
            .as_array()
            .map(|tags| {
                tags.iter()
                    .filter_map(|tag| tag.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let album_ids = item
            .album_ids
            .as_array()
            .map(|ids| ids.iter().filter_map(Value::as_i64).collect::<Vec<_>>())
            .unwrap_or_default();
        let preview = || {
            item.thumbnail_path
                .as_ref()
                .map(|thumb| crate::media::PreviewSource {
                    thumbnail: PathBuf::from(thumb),
                    width: item.width,
                    height: item.height,
                    duration: item.duration,
                })
        };
        let outcome = match item.source_path.as_deref() {
            // Untracked files already live in the library: register them where
            // they are instead of writing a second copy under original/.
            Some(source) => {
                crate::media::import_existing(
                    &state,
                    std::path::Path::new(source),
                    &item.filename,
                    &item.rating,
                    &tags,
                    item.source.as_deref(),
                    item.description.as_deref(),
                    preview(),
                )
                .await
            }
            None => match tokio::fs::read(&item.staged_path).await {
                Ok(bytes) => {
                    crate::media::process_upload(
                        &state,
                        Bytes::from(bytes),
                        &item.filename,
                        item.relative_path.as_deref(),
                        &item.rating,
                        &tags,
                        item.source.as_deref(),
                        item.description.as_deref(),
                        preview(),
                    )
                    .await
                }
                Err(_) => {
                    failed += 1;
                    results.push(json!({ "item_id": item.item_id, "filename": item.filename, "status": "failed", "error": "Staged file missing" }));
                    continue;
                }
            },
        };
        match outcome {
            Ok(media) => {
                for album_id in album_ids {
                    let _ = db::add_media_to_album(state.pool()?, album_id, media.id).await;
                }
                created += 1;
                created_relations.push((
                    item.item_id,
                    media.id,
                    item.parent_media_id,
                    item.parent_item_id,
                    item.child_media_ids.clone(),
                ));
                results.push(json!({ "item_id": item.item_id, "filename": item.filename, "media_id": media.id, "status": "created" }));
                // Never delete an in-place import: staged_path is the user's
                // original file, not a copy owned by the upload session.
                if item.source_path.is_none() {
                    let _ = tokio::fs::remove_file(&item.staged_path).await;
                }
                if let Some(thumb) = &item.thumbnail_path {
                    let _ = tokio::fs::remove_file(thumb).await;
                }
                sqlx::query("DELETE FROM upload_items WHERE item_id = $1")
                    .bind(item.item_id)
                    .execute(state.pool()?)
                    .await?;
            }
            Err(AppError::Conflict(_)) => {
                duplicates += 1;
                results.push(json!({ "item_id": item.item_id, "filename": item.filename, "status": "duplicate" }));
            }
            Err(error) => {
                failed += 1;
                results.push(json!({ "item_id": item.item_id, "filename": item.filename, "status": "failed", "error": error.to_string() }));
            }
        }
    }
    // Apply the hierarchy chosen in the upload editor. Parents can be existing
    // media or another item from the same session; two levels only.
    let created_media: std::collections::HashMap<Uuid, i64> = created_relations
        .iter()
        .map(|(item_id, media_id, ..)| (*item_id, *media_id))
        .collect();
    for (_, media_id, parent_media, parent_item, children) in &created_relations {
        let parent = parent_media
            .or_else(|| parent_item.and_then(|item_id| created_media.get(&item_id).copied()));
        let mut has_parent = false;
        if let Some(parent_id) = parent {
            if parent_id != *media_id {
                let parent_ok = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM media WHERE id = $1 AND parent_id IS NULL)",
                )
                .bind(parent_id)
                .fetch_one(state.pool()?)
                .await?;
                if parent_ok {
                    sqlx::query("UPDATE media SET parent_id = $1 WHERE id = $2")
                        .bind(parent_id)
                        .bind(media_id)
                        .execute(state.pool()?)
                        .await?;
                    has_parent = true;
                }
            }
        }
        if !has_parent {
            if let Some(child_list) = children.as_array() {
                for child in child_list.iter().filter_map(Value::as_i64) {
                    if child == *media_id {
                        continue;
                    }
                    let adoptable = sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM media c WHERE c.id = $1 AND c.parent_id IS NULL \
                         AND NOT EXISTS (SELECT 1 FROM media g WHERE g.parent_id = c.id))",
                    )
                    .bind(child)
                    .fetch_one(state.pool()?)
                    .await?;
                    if adoptable {
                        sqlx::query("UPDATE media SET parent_id = $1 WHERE id = $2")
                            .bind(media_id)
                            .bind(child)
                            .execute(state.pool()?)
                            .await?;
                    }
                }
            }
        }
    }
    sqlx::query("DELETE FROM upload_sessions WHERE session_id = $1 AND NOT EXISTS (SELECT 1 FROM upload_items WHERE session_id = $1)").bind(session_id).execute(state.pool()?).await?;
    Ok(Json(
        json!({ "results": results, "total_created": created, "total_duplicates": duplicates, "total_failed": failed }),
    ))
}

async fn near_duplicates(
    State(_state): State<AppState>,
    Path(_session_id): Path<Uuid>,
) -> Json<Value> {
    Json(json!({ "enabled": false, "max_distance": 0, "items": {} }))
}

async fn pending(State(_state): State<AppState>, Path(_session_id): Path<Uuid>) -> Json<Value> {
    Json(json!({ "pending_tags": [], "pending_albums": [] }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct BulkUpdate {
    pub(crate) item_ids: Vec<Uuid>,
    pub(crate) rating: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) description: Option<String>,
    // The UI sends `null` for untouched array fields; Option<Vec<_>> accepts that.
    #[serde(default)]
    pub(crate) add_tags: Option<Vec<Value>>,
    #[serde(default)]
    pub(crate) remove_tag_names: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) album_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub(crate) add_album_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub(crate) remove_album_ids: Option<Vec<i64>>,
    pub(crate) custom_date: Option<String>,
    #[serde(default)]
    pub(crate) suggested_album_path: Option<String>,
}

async fn bulk_update(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
    Json(update): Json<BulkUpdate>,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    // Album path suggestions are advisory metadata sent by the UI.
    let _ = &update.suggested_album_path;
    let custom_date = update
        .custom_date
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc));
    let has_custom_date = update.custom_date.is_some();
    for item_id in &update.item_ids {
        let mut item = load_item(state.pool()?, session_id, *item_id)
            .await?
            .ok_or(AppError::NotFound)?;
        if let Some(rating) = &update.rating {
            item["rating"] = json!(normalize_rating(rating)?);
        }
        let mut tags = item["tags"].as_array().cloned().unwrap_or_default();
        let remove_tags = update.remove_tag_names.as_deref().unwrap_or_default();
        tags.retain(|tag| {
            !remove_tags
                .iter()
                .any(|name| tag.get("name").and_then(Value::as_str) == Some(name))
        });
        for tag in update.add_tags.as_deref().unwrap_or_default() {
            let name = tag
                .as_str()
                .or_else(|| tag.get("name").and_then(Value::as_str));
            if let Some(name) = name {
                let (category, name) = db::split_category(name);
                tags.push(json!({ "name": name, "category": category, "rating": "none", "is_new": true, "source": "user", "user_assigned": true, "implied": false, "implied_by": [] }));
            }
        }
        item["tags"] = json!(tags);

        let mut album_ids = match &update.album_ids {
            Some(ids) => ids.clone(),
            None => item["album_ids"]
                .as_array()
                .map(|ids| ids.iter().filter_map(Value::as_i64).collect::<Vec<_>>())
                .unwrap_or_default(),
        };
        if let Some(add) = &update.add_album_ids {
            for id in add {
                if !album_ids.contains(id) {
                    album_ids.push(*id);
                }
            }
        }
        if let Some(remove) = &update.remove_album_ids {
            album_ids.retain(|id| !remove.contains(id));
        }
        item["album_ids"] = json!(album_ids);

        sqlx::query(
            "UPDATE upload_items SET rating = $1::rating_enum, \
             source = CASE WHEN $2 THEN $3 ELSE source END, \
             description = CASE WHEN $4 THEN $5 ELSE description END, \
             tags = $6, album_ids = $7, \
             custom_date = CASE WHEN $8 THEN COALESCE($9, now()) ELSE custom_date END, \
             updated_at = now() WHERE session_id = $10 AND item_id = $11",
        )
        .bind(item["rating"].as_str().unwrap_or("safe"))
        .bind(update.source.is_some())
        .bind(update.source.as_deref())
        .bind(update.description.is_some())
        .bind(update.description.as_deref())
        .bind(json!(tags))
        .bind(json!(album_ids))
        .bind(has_custom_date)
        .bind(custom_date)
        .bind(session_id)
        .bind(item_id)
        .execute(state.pool()?)
        .await?;
    }
    touch_session(state.pool()?, session_id).await?;
    let items = load_items(state.pool()?, session_id).await?;
    Ok(Json(
        json!({ "updated_count": update.item_ids.len(), "items": items }),
    ))
}

async fn touch_session(pool: &sqlx::PgPool, session_id: Uuid) -> AppResult<()> {
    sqlx::query("UPDATE upload_sessions SET updated_at = now() WHERE session_id = $1")
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

type CreatedRelation = (Uuid, i64, Option<i64>, Option<Uuid>, Value);

#[derive(Debug, sqlx::FromRow)]
struct ItemRow {
    item_id: Uuid,
    filename: String,
    staged_path: String,
    thumbnail_path: Option<String>,
    hash: String,
    file_size: i64,
    file_type: Option<String>,
    mime_type: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<f64>,
    rating: String,
    source: Option<String>,
    description: Option<String>,
    tags: Value,
    album_ids: Value,
    parent_media_id: Option<i64>,
    parent_item_id: Option<Uuid>,
    child_media_ids: Value,
    relative_path: Option<String>,
    custom_date: Option<DateTime<Utc>>,
    source_path: Option<String>,
    metadata_source: Option<String>,
}

async fn load_item_rows(pool: &sqlx::PgPool, session_id: Uuid) -> AppResult<Vec<ItemRow>> {
    Ok(sqlx::query_as::<_, ItemRow>(
        "SELECT item_id, filename, staged_path, thumbnail_path, hash, file_size, file_type, mime_type, width, height, \
         duration, rating::text AS rating, source, description, tags, album_ids, parent_media_id, parent_item_id, child_media_ids, relative_path, custom_date, source_path, metadata_source FROM upload_items WHERE session_id = $1 ORDER BY created_at",
    ).bind(session_id).fetch_all(pool).await?)
}

async fn load_items(pool: &sqlx::PgPool, session_id: Uuid) -> AppResult<Vec<Value>> {
    Ok(load_item_rows(pool, session_id)
        .await?
        .into_iter()
        .map(item_to_json)
        .collect())
}

async fn load_item(
    pool: &sqlx::PgPool,
    session_id: Uuid,
    item_id: Uuid,
) -> AppResult<Option<Value>> {
    Ok(sqlx::query_as::<_, ItemRow>(
        "SELECT item_id, filename, staged_path, thumbnail_path, hash, file_size, file_type, mime_type, width, height, \
         duration, rating::text AS rating, source, description, tags, album_ids, parent_media_id, parent_item_id, child_media_ids, relative_path, custom_date, source_path, metadata_source FROM upload_items WHERE session_id = $1 AND item_id = $2",
    ).bind(session_id).bind(item_id).fetch_optional(pool).await?.map(item_to_json))
}

fn item_to_json(item: ItemRow) -> Value {
    let is_untracked = item.source_path.is_some();
    json!({
        "item_id": item.item_id,
        "filename": item.filename,
        "staged_filename": PathBuf::from(&item.staged_path).file_name().and_then(|value| value.to_str()),
        "source_path": item.source_path,
        "is_untracked": is_untracked,
        "relative_path": item.relative_path,
        "file_size": item.file_size,
        "width": item.width,
        "height": item.height,
        "duration": item.duration,
        "file_type": item.file_type,
        "mime_type": item.mime_type,
        "hash": item.hash,
        "parent_media_id": item.parent_media_id,
        "parent_item_id": item.parent_item_id,
        "child_media_ids": item.child_media_ids,
        "rating": item.rating,
        "source": item.source,
        "description": item.description,
        "tags": item.tags,
        "album_ids": item.album_ids,
        "custom_date": item.custom_date,
        "metadata_source": item.metadata_source,
        "tags_reviewed": false,
        "is_duplicate": false,
        "duplicate_of": null
    })
}
