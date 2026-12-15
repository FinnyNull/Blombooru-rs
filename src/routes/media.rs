use crate::auth::require_write;
use crate::db;
use crate::error::{AppError, AppResult};
use crate::media::{
    delete_media_files, detail_response, load_tags_for_response, normalize_rating, process_upload,
    resolve_media_path, sanitize_filename, serve_file, update_media,
};
use crate::models::{MediaDetailResponse, MediaUpdate};
use crate::search;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use image::ImageEncoder;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
pub struct ImageQuery {
    pub size: Option<u32>,
    pub format: Option<String>,
    pub q: Option<u8>,
}

pub(crate) async fn render_image_response(
    state: &AppState,
    path: std::path::PathBuf,
    mime_type: Option<String>,
    query: ImageQuery,
    cache_key: Option<String>,
) -> AppResult<Response> {
    let size = query.size.filter(|value| *value >= 16 && *value <= 4096);
    let requested = query.format.unwrap_or_default().to_lowercase();
    if size.is_none() && requested.is_empty() {
        return Ok(serve_file(path).await);
    }
    let target = if requested.is_empty() {
        match mime_type.as_deref() {
            Some("image/png") => "png",
            Some("image/avif") => "webp",
            _ => "jpeg",
        }
    } else {
        match requested.as_str() {
            "png" => "png",
            "avif" => "avif",
            "webp" => "webp",
            "jpeg" | "jpg" => "jpeg",
            _ => return Err(AppError::BadRequest("Unsupported image format".into())),
        }
    };
    let quality = query
        .q
        .unwrap_or(match target {
            "avif" => 60,
            "webp" => 85,
            _ => 92,
        })
        .clamp(30, 100);
    let cache_path = cache_key.map(|key| {
        let extension = match target {
            "png" => "png",
            "avif" => "avif",
            "webp" => "webp",
            _ => "jpg",
        };
        let size_part = size
            .map(|value| value.to_string())
            .unwrap_or_else(|| "orig".into());
        state
            .inner
            .config
            .media_dir
            .join("cache")
            .join(format!("{key}-{size_part}-q{quality}.{extension}"))
    });
    if let Some(cache_path) = &cache_path {
        if cache_path.exists() {
            let mut response = serve_file(cache_path.clone()).await;
            insert_private_cache_header(&mut response);
            return Ok(response);
        }
    }
    // Bound concurrent decodes so a gallery of large originals cannot
    // exhaust the blocking pool or spike memory.
    static RENDER_GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let _permit = RENDER_GATE
        .get_or_init(|| tokio::sync::Semaphore::new(8))
        .acquire()
        .await
        .map_err(|_| AppError::Internal("image renderer is shutting down".into()))?;
    let bytes = tokio::task::spawn_blocking(move || -> AppResult<Vec<u8>> {
        // Best-effort decompression-bomb guard; formats without a cheap
        // header reader skip it.
        if let Ok((width, height)) = crate::media::image_dimensions(&path) {
            if u64::from(width) * u64::from(height) > 100_000_000 {
                return Err(AppError::PayloadTooLarge);
            }
        }
        let image = crate::ai_tagger::preprocess::load_media_image(&path)?;
        let image = match size {
            Some(value) => image.thumbnail(value, value),
            None => image,
        };
        let mut out = Vec::new();
        match target {
            "avif" => {
                return crate::media::encode_avif(&image, quality);
            }
            "webp" => {
                return crate::media::encode_webp(&image, f32::from(quality));
            }
            "png" => {
                let rgba = image.to_rgba8();
                let (width, height) = rgba.dimensions();
                image::codecs::png::PngEncoder::new(&mut out).write_image(
                    rgba.as_raw(),
                    width,
                    height,
                    image::ColorType::Rgba8.into(),
                )?;
            }
            _ => {
                let rgb = image.to_rgb8();
                let (width, height) = rgb.dimensions();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode(
                    rgb.as_raw(),
                    width,
                    height,
                    image::ColorType::Rgb8.into(),
                )?;
            }
        }
        Ok(out)
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))??;
    if let Some(cache_path) = &cache_path {
        if let Some(parent) = cache_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let file_name = cache_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("variant");
        let temporary =
            cache_path.with_file_name(format!("{file_name}.tmp-{}", uuid::Uuid::new_v4().simple()));
        if tokio::fs::write(&temporary, &bytes).await.is_ok() {
            let _ = tokio::fs::rename(&temporary, cache_path).await;
        } else {
            let _ = tokio::fs::remove_file(&temporary).await;
        }
    }
    let mut response = Response::builder()
        .header(
            header::CONTENT_TYPE,
            match target {
                "png" => "image/png",
                "avif" => "image/avif",
                "webp" => "image/webp",
                _ => "image/jpeg",
            },
        )
        .body(Body::from(bytes))
        .unwrap();
    insert_private_cache_header(&mut response);
    Ok(response)
}

fn insert_private_cache_header(response: &mut Response) {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_media).post(upload_media))
        .route("/batch", get(batch_media_get).post(batch_media))
        // Static path is registered before the /{id} catch-all.
        .route("/children", get(children_media))
        .route("/albums", get(media_albums_batch))
        .route("/download-zip", post(download_selection_zip))
        .route(
            "/batch-metadata",
            post(crate::routes::compat::batch_metadata_route),
        )
        .route("/batch-scan-dates", post(batch_scan_dates))
        .route("/bulk-update-tags", post(bulk_tags))
        .route("/bulk-update-ratings", post(bulk_ratings))
        .route("/bulk-update-metadata", post(bulk_update_metadata))
        .route("/bulk-tags", patch(bulk_tags))
        .route("/bulk-ratings", patch(bulk_ratings))
        .route("/preview-description", post(preview_description))
        .nest("/url-import", crate::routes::url_import::router())
        .route(
            "/{id}",
            get(get_media)
                .patch(update_media_handler)
                .delete(delete_media_handler),
        )
        .route("/{id}/file", get(media_file))
        .route("/{id}/thumbnail", get(media_thumbnail))
        .route("/{id}/convert", get(media_convert))
        .route("/{id}/related", get(related_media))
        .route("/{id}/adjacent", get(adjacent_media))
        .route("/{id}/album-context", get(album_context))
        .route("/{id}/albums", get(media_albums))
        .route("/{id}/metadata", get(media_metadata))
        .route("/{id}/share", post(share_media).delete(unshare_media))
        .route("/{id}/update-from-source", patch(update_from_source))
        .route("/{id}/share-settings", patch(share_settings))
        .route(
            "/{id}/children/reorder",
            put(reorder_children).delete(clear_children_order),
        )
        .layer(DefaultBodyLimit::max(512 * 1024 * 1024))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    page: Option<i64>,
    limit: Option<i64>,
    rating: Option<String>,
    sort: Option<String>,
    order: Option<String>,
    q: Option<String>,
    #[serde(default, rename = "custom_filter")]
    _custom_filter: Vec<String>,
}

pub(crate) async fn list_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> AppResult<Response> {
    let pool = state.pool()?;
    let rev = db::catalog_revision(pool).await?;
    let key = format!(
        "media:{}:{}:{}:{}:{}:{}",
        query.page.unwrap_or(1),
        query.limit.unwrap_or(0),
        query.rating.as_deref().unwrap_or("-"),
        query.sort.as_deref().unwrap_or("-"),
        query.order.as_deref().unwrap_or("-"),
        query.q.as_deref().unwrap_or("-"),
    );
    if let Some(cached) = state.inner.caches.get(rev, &key).await {
        return Ok(cached.respond(&headers).await);
    }
    let response = search::browse_media(
        &state,
        query.rating.as_deref(),
        query.sort.as_deref(),
        query.order.as_deref(),
        query.page.unwrap_or(1),
        query.limit,
        query.q.as_deref(),
    )
    .await?;
    let body = serde_json::to_vec(&response)?;
    let tag = crate::cache::etag(rev, &key);
    state.inner.caches.insert(rev, key.clone(), tag, body).await;
    let cached = state
        .inner
        .caches
        .get(rev, &key)
        .await
        .ok_or_else(|| AppError::Internal("response cache lost an insert".into()))?;
    Ok(cached.respond(&headers).await)
}

async fn get_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let pool = state.pool()?;
    let rev = db::catalog_revision(pool).await?;
    let key = format!("media-detail:{id}");
    if let Some(cached) = state.inner.caches.get(rev, &key).await {
        return Ok(cached.respond(&headers).await);
    }
    let media = db::find_media(pool, id).await?.ok_or(AppError::NotFound)?;
    let response = detail_response(&state, media).await?;
    let body = serde_json::to_vec(&response)?;
    let tag = crate::cache::etag(rev, &key);
    state.inner.caches.insert(rev, key.clone(), tag, body).await;
    let cached = state
        .inner
        .caches
        .get(rev, &key)
        .await
        .ok_or_else(|| AppError::Internal("response cache lost an insert".into()))?;
    Ok(cached.respond(&headers).await)
}

pub(crate) async fn upload_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    mut multipart: Multipart,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    let mut file = None;
    let mut filename = String::new();
    let mut rating = "safe".to_owned();
    let mut tags = Vec::new();
    let mut source = None;
    let mut description = None;
    let mut album_ids = Vec::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::BadRequest(error.to_string()))?
    {
        let name = field.name().unwrap_or("").to_owned();
        match name.as_str() {
            "file" => {
                filename = field.file_name().unwrap_or("upload").to_owned();
                file = Some(
                    field
                        .bytes()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?,
                );
            }
            "rating" => {
                rating = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?
            }
            "tags" => {
                let value = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                tags = value
                    .split(|ch: char| ch == ',' || ch.is_whitespace())
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "source" => {
                source = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?,
                )
            }
            "description" => {
                description = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| AppError::BadRequest(error.to_string()))?,
                )
            }
            "album_ids" => {
                let value = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                album_ids = serde_json::from_str::<Vec<i64>>(&value).unwrap_or_default();
            }
            _ => {
                let _ = field.bytes().await;
            }
        }
    }

    let file = file.ok_or_else(|| AppError::BadRequest("A file is required".into()))?;
    let response = process_upload(
        &state,
        file,
        &filename,
        None,
        &rating,
        &tags,
        source.as_deref(),
        description.as_deref(),
        None,
    )
    .await?;
    for album_id in album_ids {
        db::add_media_to_album(state.pool()?, album_id, response.id).await?;
    }
    let mut value = serde_json::to_value(&response)?;
    value["near_duplicates"] = json!([]);
    Ok(Json(value))
}

async fn update_media_handler(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(update): Json<MediaUpdate>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    let response = update_media(
        &state,
        id,
        update.rating.as_deref(),
        update.star_rating,
        update.tags.as_deref(),
        update.source.as_ref().map(|value| value.as_deref()),
        update.description.as_ref().map(|value| value.as_deref()),
        update.parent_id,
        update.custom_date,
    )
    .await?;
    let detail = detail_response(
        &state,
        db::find_media(state.pool()?, id)
            .await?
            .ok_or(AppError::NotFound)?,
    )
    .await?;
    let _ = response;
    Ok(Json(serde_json::to_value(detail)?))
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub(crate) struct UpdateFromSource {
    update_tags: bool,
    tags: Option<Vec<String>>,
    merge_tags: bool,
    category_hints: Option<std::collections::HashMap<String, String>>,
    update_rating: bool,
    rating: Option<String>,
    update_source: bool,
    source: Option<String>,
    update_description: bool,
    description: Option<String>,
    update_filename: bool,
    filename: Option<String>,
    update_custom_date: bool,
    custom_date: Option<String>,
    update_file: bool,
    file_url: Option<String>,
    staged_file: Option<serde_json::Value>,
    update_albums: bool,
    album_ids: Option<Vec<i64>>,
    album_path: Option<String>,
}

impl Default for UpdateFromSource {
    fn default() -> Self {
        Self {
            update_tags: false,
            tags: None,
            merge_tags: true,
            category_hints: None,
            update_rating: false,
            rating: None,
            update_source: false,
            source: None,
            update_description: false,
            description: None,
            update_filename: false,
            filename: None,
            update_custom_date: false,
            custom_date: None,
            update_file: false,
            file_url: None,
            staged_file: None,
            update_albums: false,
            album_ids: None,
            album_path: None,
        }
    }
}

fn parse_custom_date(value: Option<&str>) -> AppResult<Option<chrono::DateTime<chrono::Utc>>> {
    match value {
        None => Err(AppError::BadRequest(
            "custom_date is required when update_custom_date is true".into(),
        )),
        Some(value) if value.trim().is_empty() => Err(AppError::BadRequest(
            "custom_date is required when update_custom_date is true".into(),
        )),
        Some(value) => chrono::DateTime::parse_from_rfc3339(value)
            .map(|date| Some(date.with_timezone(&chrono::Utc)))
            .map_err(|_| AppError::BadRequest("Invalid custom_date format".into())),
    }
}

async fn download_replacement(url: &str) -> AppResult<bytes::Bytes> {
    let fetched = crate::safe_fetch::fetch(url, crate::safe_fetch::MAX_REMOTE_BYTES).await?;
    if !fetched.status.is_success() {
        return Err(AppError::BadRequest(format!(
            "File download returned HTTP {}",
            fetched.status.as_u16()
        )));
    }
    Ok(fetched.bytes)
}

fn replacement_metadata(
    bytes: &bytes::Bytes,
) -> AppResult<(i64, Option<i32>, Option<i32>, &'static str)> {
    let mime = infer::get(bytes)
        .map(|kind| kind.mime_type())
        .unwrap_or("application/octet-stream");
    let file_type = if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("image/") {
        "image"
    } else {
        return Err(AppError::BadRequest(
            "Unsupported replacement media type".into(),
        ));
    };
    let (width, height) = if file_type == "image" {
        let image = image::load_from_memory(bytes)
            .map_err(|_| AppError::BadRequest("Replacement image could not be decoded".into()))?;
        (Some(image.width() as i32), Some(image.height() as i32))
    } else {
        (None, None)
    };
    Ok((bytes.len() as i64, width, height, file_type))
}

async fn update_from_source_demo(
    state: &AppState,
    id: i64,
    payload: UpdateFromSource,
) -> AppResult<Json<serde_json::Value>> {
    let library = state
        .inner
        .demo
        .as_ref()
        .ok_or_else(|| AppError::Internal("Local gallery is not initialized".into()))?;
    let mut item = library.get(id).await.ok_or(AppError::NotFound)?;

    if payload.update_rating {
        if let Some(rating) = payload.rating.as_deref() {
            item.media.rating = normalize_rating(rating)?.to_owned();
        }
    }
    if payload.update_tags {
        if let Some(names) = &payload.tags {
            let hints = payload.category_hints.as_ref();
            let mut new_tags = names
                .iter()
                .map(|name| name.trim().replace(' ', "_"))
                .filter(|name| !name.is_empty())
                .enumerate()
                .map(|(index, name)| {
                    let category = hints
                        .and_then(|hints| hints.get(&name.to_lowercase()))
                        .cloned()
                        .unwrap_or_else(|| "general".into());
                    crate::models::Tag {
                        id: index as i64 + 1,
                        name,
                        category,
                        rating: None,
                        post_count: 0,
                    }
                })
                .collect::<Vec<_>>();
            if payload.merge_tags {
                let new_names = new_tags
                    .iter()
                    .map(|tag| tag.name.to_lowercase())
                    .collect::<Vec<_>>();
                item.tags
                    .retain(|tag| !new_names.contains(&tag.name.to_lowercase()));
                for tag in &mut new_tags {
                    tag.id = item.tags.len() as i64 + 1;
                }
                item.tags.extend(new_tags);
            } else {
                item.tags = new_tags;
            }
        }
    }
    if payload.update_source {
        item.media.source = payload.source.filter(|value| !value.is_empty());
    }
    if payload.update_description {
        item.media.description = payload.description.filter(|value| !value.is_empty());
    }
    if payload.update_custom_date {
        if let Some(date) = parse_custom_date(payload.custom_date.as_deref())? {
            item.media.custom_date = date;
        }
    }
    if payload.update_filename {
        if let Some(filename) = payload.filename.as_deref() {
            let filename = sanitize_filename(filename);
            if !filename.is_empty() {
                item.media.filename = filename;
            }
        }
    }
    if payload.update_file {
        let url = payload.file_url.as_deref().ok_or_else(|| {
            AppError::BadRequest("file_url is required when update_file is true".into())
        })?;
        let bytes = download_replacement(url).await?;
        if bytes.len() as u64 > state.inner.config.max_upload_mb.saturating_mul(1024 * 1024) {
            return Err(AppError::PayloadTooLarge);
        }
        let hash = hex::encode(Sha256::digest(&bytes));
        if hash == item.media.hash {
            return Err(AppError::Conflict(
                "The replacement file is identical to the current file".into(),
            ));
        }
        tokio::fs::write(&item.source_path, &bytes).await?;
        let (size, width, height, file_type) = replacement_metadata(&bytes)?;
        item.media.hash = hash.clone();
        item.media.file_size = size;
        item.media.width = width;
        item.media.height = height;
        item.media.file_type = file_type.to_owned();
        item.media.mime_type = infer::get(&bytes)
            .map(|kind| kind.mime_type().to_owned())
            .unwrap_or_else(|| "application/octet-stream".into());
        if let Some(thumbnail) = crate::media::regenerate_thumbnail(state, &hash, &bytes) {
            item.media.thumbnail_path = Some(thumbnail);
        }
    }

    let response = item.response();
    let media = item.media.clone();
    library.replace(item).await;
    let description_html = media
        .description
        .as_ref()
        .map(|text| format!("<p>{}</p>", crate::media::html_escape(text)));
    let share_ai_metadata = media.share_ai_metadata;
    Ok(Json(serde_json::to_value(MediaDetailResponse {
        media: response,
        description_html,
        hierarchy: Vec::new(),
        share_ai_metadata,
    })?))
}

pub(crate) async fn update_from_source(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<UpdateFromSource>,
) -> AppResult<Json<serde_json::Value>> {
    if state.inner.demo_mode {
        return update_from_source_demo(&state, id, payload).await;
    }
    require_write(&state, &headers, &uri).await?;
    let pool = state.pool()?;
    let existing = db::find_media(pool, id).await?.ok_or(AppError::NotFound)?;

    if payload.update_tags {
        if let Some(names) = &payload.tags {
            let merged = if payload.merge_tags {
                let mut merged = db::media_tags(pool, id)
                    .await?
                    .into_iter()
                    .map(|tag| tag.name)
                    .collect::<Vec<_>>();
                for name in names {
                    if !merged.iter().any(|value| value.eq_ignore_ascii_case(name)) {
                        merged.push(name.clone());
                    }
                }
                merged
            } else {
                names.clone()
            };
            db::set_media_tags(pool, id, &merged).await?;
        }
    }

    let rating = if payload.update_rating {
        payload
            .rating
            .as_deref()
            .map(normalize_rating)
            .transpose()?
    } else {
        None
    };
    let custom_date = if payload.update_custom_date {
        parse_custom_date(payload.custom_date.as_deref())?
    } else {
        None
    };

    let mut file_change: Option<(bytes::Bytes, String)> = None;
    if payload.update_file {
        let url = payload.file_url.as_deref().ok_or_else(|| {
            AppError::BadRequest("file_url is required when update_file is true".into())
        })?;
        let bytes = download_replacement(url).await?;
        if bytes.len() as u64 > state.inner.config.max_upload_mb.saturating_mul(1024 * 1024) {
            return Err(AppError::PayloadTooLarge);
        }
        let hash = hex::encode(Sha256::digest(&bytes));
        if hash == existing.hash {
            return Err(AppError::Conflict(
                "The replacement file is identical to the current file".into(),
            ));
        }
        if let Some(duplicate) = db::find_media_by_hash(pool, &hash).await? {
            if duplicate.id != id {
                return Err(AppError::Conflict(format!(
                    "Media already exists (duplicate of {})",
                    duplicate.filename
                )));
            }
        }
        file_change = Some((bytes, hash));
    }

    let source = if payload.update_source {
        Some(payload.source.filter(|value| !value.is_empty()))
    } else {
        None
    };
    let description = if payload.update_description {
        Some(payload.description.filter(|value| !value.is_empty()))
    } else {
        None
    };
    let filename = if payload.update_filename {
        payload
            .filename
            .as_deref()
            .map(sanitize_filename)
            .filter(|value| !value.is_empty())
    } else {
        None
    };
    let rating_value = rating.unwrap_or(existing.rating.as_str());
    sqlx::query(
        "UPDATE media SET rating = $1::rating_enum, \
         source = CASE WHEN $2 THEN $3 ELSE source END, \
         description = CASE WHEN $4 THEN $5 ELSE description END, \
         filename = CASE WHEN $6 THEN $7 ELSE filename END, \
         custom_date = CASE WHEN $8 THEN $9 ELSE custom_date END, \
         updated_at = now() WHERE id = $10",
    )
    .bind(rating_value)
    .bind(payload.update_source)
    .bind(source)
    .bind(payload.update_description)
    .bind(description)
    .bind(filename.is_some())
    .bind(filename)
    .bind(payload.update_custom_date)
    .bind(custom_date)
    .bind(id)
    .execute(pool)
    .await?;

    if let Some((bytes, hash)) = file_change {
        let (size, width, height, file_type) = replacement_metadata(&bytes)?;
        let mime = infer::get(&bytes)
            .map(|kind| kind.mime_type().to_owned())
            .unwrap_or_else(|| "application/octet-stream".into());
        let path = resolve_media_path(&state, &existing.path)?;
        tokio::fs::write(&path, &bytes).await?;
        sqlx::query(
            "UPDATE media SET hash = $1, file_size = $2, width = $3, height = $4, \
             file_type = $5, mime_type = $6, transcoded_path = NULL, updated_at = now() WHERE id = $7",
        )
        .bind(&hash)
        .bind(size)
        .bind(width)
        .bind(height)
        .bind(file_type)
        .bind(mime)
        .bind(id)
        .execute(pool)
        .await?;
        if let Some(thumbnail) = crate::media::regenerate_thumbnail(&state, &hash, &bytes) {
            sqlx::query("UPDATE media SET thumbnail_path = $1 WHERE id = $2")
                .bind(thumbnail)
                .bind(id)
                .execute(pool)
                .await?;
        }
    }

    if payload.update_albums {
        if let Some(album_ids) = payload.album_ids {
            for album_id in album_ids {
                let _ = db::add_media_to_album(pool, album_id, id).await;
            }
        }
    }

    let media = db::find_media(pool, id).await?.ok_or(AppError::NotFound)?;
    let detail = detail_response(&state, media).await?;
    Ok(Json(serde_json::to_value(detail)?))
}

async fn delete_media_handler(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<StatusCode> {
    require_write(&state, &headers, &uri).await?;
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    // Deleting a parent deletes its children: the model is two levels deep, so
    // this is the whole subtree.
    let child_ids =
        sqlx::query_scalar::<_, i64>("SELECT id FROM media WHERE parent_id = $1 ORDER BY id")
            .bind(id)
            .fetch_all(state.pool()?)
            .await?;
    for child_id in child_ids {
        if let Some(child) = db::find_media(state.pool()?, child_id).await? {
            db::delete_media(state.pool()?, child_id).await?;
            delete_media_files(&state, &child).await?;
        }
    }
    db::delete_media(state.pool()?, id).await?;
    delete_media_files(&state, &media).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Pre-generate the renditions the gallery, viewer and download button ask
/// for. Best effort: runs in the background and never affects the upload.
pub(crate) async fn prewarm_renditions(state: &AppState, media: &crate::models::Media) {
    if media.file_type != "image"
        || state
            .inner
            .config
            .data_dir
            .join("prewarm.disabled")
            .exists()
    {
        return;
    }
    // Queue behind a small gate so a bulk upload cannot occupy every render
    // slot needed by people browsing the gallery.
    static PREWARM_GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let Ok(_permit) = PREWARM_GATE
        .get_or_init(|| tokio::sync::Semaphore::new(2))
        .acquire()
        .await
    else {
        return;
    };
    let Ok(path) = crate::media::resolve_media_path(state, &media.path) else {
        return;
    };
    let key = format!("{}-orig", media.hash);
    let mime = Some(media.mime_type.clone());
    let mut jobs: Vec<(Option<u32>, &str, u8)> = Vec::new();
    for size in [360u32, 450, 600, 1600] {
        jobs.push((Some(size), "webp", 85));
    }
    if media.mime_type == "image/jxl" {
        jobs.push((None, "webp", 90));
    }
    for (size, format, quality) in jobs {
        let query = ImageQuery {
            size,
            format: Some(format.to_string()),
            q: Some(quality),
        };
        if let Err(error) =
            render_image_response(state, path.clone(), mime.clone(), query, Some(key.clone())).await
        {
            tracing::warn!(media_id = media.id, error = %error, "rendition prewarm failed");
        }
    }
}

#[derive(Debug, Deserialize)]
struct ZipSelectionRequest {
    #[serde(default)]
    ids: Vec<i64>,
}

/// Bundle the selected media (and every child of a selected parent) into a ZIP
/// using the original files, not transcoded renditions.
async fn download_selection_zip(
    State(state): State<AppState>,
    Json(request): Json<ZipSelectionRequest>,
) -> AppResult<Response> {
    if request.ids.is_empty() {
        return Err(AppError::BadRequest("No media selected".into()));
    }
    if request.ids.len() > 500 {
        return Err(AppError::BadRequest("Too many media selected".into()));
    }
    let pool = state.pool()?;
    let mut seen = std::collections::HashSet::new();
    let mut selected: Vec<crate::models::Media> = Vec::new();
    for id in request.ids {
        if !seen.insert(id) {
            continue;
        }
        let Some(media) = db::find_media(pool, id).await? else {
            continue;
        };
        selected.push(media.clone());
        // Selecting a parent includes its whole hierarchy.
        if media.parent_id.is_none() {
            let child_ids = sqlx::query_scalar::<_, i64>(
                "SELECT id FROM media WHERE parent_id = $1 ORDER BY parent_sort_position NULLS LAST, id",
            )
            .bind(id)
            .fetch_all(pool)
            .await?;
            for child_id in child_ids {
                if seen.insert(child_id) {
                    if let Some(child) = db::find_media(pool, child_id).await? {
                        selected.push(child);
                    }
                }
            }
        }
    }
    if selected.is_empty() {
        return Err(AppError::NotFound);
    }
    let total: i64 = selected.iter().map(|media| media.file_size.max(0)).sum();
    if total > 512 * 1024 * 1024 {
        return Err(AppError::BadRequest(
            "Selection is larger than 512 MB".into(),
        ));
    }
    let state = state.clone();
    let bytes = tokio::task::spawn_blocking(move || -> AppResult<Vec<u8>> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut used = std::collections::HashSet::new();
        for media in &selected {
            let path = resolve_media_path(&state, &media.path)?;
            let data = std::fs::read(&path)?;
            let mut name = sanitize_filename(&media.filename);
            if name.is_empty() {
                name = format!("media-{}.bin", media.id);
            }
            if !used.insert(name.clone()) {
                let mut candidate = format!("{}-{}", media.id, name);
                while !used.insert(candidate.clone()) {
                    candidate.insert(0, '_');
                }
                name = candidate;
            }
            zip.start_file(name, options)
                .map_err(|error| AppError::Internal(format!("Unable to create ZIP: {error}")))?;
            zip.write_all(&data)?;
        }
        let cursor = zip
            .finish()
            .map_err(|error| AppError::Internal(format!("Unable to finish ZIP: {error}")))?;
        Ok(cursor.into_inner())
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))??;
    let filename = format!(
        "blombooru-selection-{}.zip",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    );
    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/zip"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        header::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .map_err(|_| AppError::Internal("Invalid download filename".into()))?,
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

async fn media_file(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<FileQuery>,
) -> AppResult<Response> {
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let relative = if query.download {
        media.path.as_str()
    } else {
        media.transcoded_path.as_deref().unwrap_or(&media.path)
    };
    let path = resolve_media_path(&state, relative)?;
    // Browsers cannot decode JPEG XL; serve a cached WebP for viewing while
    // keeping the original for downloads.
    if !query.download && media.transcoded_path.is_none() && media.mime_type == "image/jxl" {
        return render_image_response(
            &state,
            path,
            Some(media.mime_type.clone()),
            ImageQuery {
                size: None,
                format: Some("webp".into()),
                q: Some(90),
            },
            Some(format!("{}-orig", media.hash)),
        )
        .await;
    }
    let mut response = serve_file(path).await;
    if !query.download {
        insert_private_cache_header(&mut response);
    }
    if query.download {
        let filename = sanitize_filename(&media.filename);
        let disposition =
            header::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
                .unwrap_or_else(|_| header::HeaderValue::from_static("attachment"));
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, disposition);
    }
    Ok(response)
}

#[derive(Debug, Deserialize)]
struct FileQuery {
    #[serde(default)]
    download: bool,
}

async fn media_thumbnail(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(mut query): Query<ImageQuery>,
) -> AppResult<Response> {
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    if query
        .format
        .as_deref()
        .is_some_and(|format| format.eq_ignore_ascii_case("avif"))
    {
        return Err(AppError::BadRequest(
            "AVIF thumbnails are not supported".into(),
        ));
    }
    if query.format.is_none() && query.size.is_some() {
        query.format = Some("webp".into());
    }
    if query.size.is_some() || query.format.is_some() {
        // AVIF thumbnails are not decodable in-process; render requested
        // sizes from the original (or its JPEG transcode), which is sharper
        // than upscaling the stored thumbnail anyway.
        let thumb_is_avif = media
            .thumbnail_path
            .as_deref()
            .is_some_and(|relative| relative.to_ascii_lowercase().ends_with(".avif"));
        let use_thumbnail = query.size.map(|value| value <= 400).unwrap_or(false) && !thumb_is_avif;
        let fallback = if matches!(
            media.mime_type.as_str(),
            "image/avif" | "image/heic" | "image/heif"
        ) {
            media.transcoded_path.as_deref().unwrap_or(&media.path)
        } else {
            &media.path
        };
        let (source, tag) = match (use_thumbnail, media.thumbnail_path.as_deref()) {
            (true, Some(relative)) => match resolve_media_path(&state, relative) {
                Ok(path) => (path, "thumb"),
                Err(_) => (resolve_media_path(&state, fallback)?, "orig"),
            },
            _ => (resolve_media_path(&state, fallback)?, "orig"),
        };
        return render_image_response(
            &state,
            source,
            Some(media.mime_type.clone()),
            query,
            Some(format!("{}-{tag}", media.hash)),
        )
        .await;
    }
    // A stored thumbnail can be missing (legacy import, deleted cache, lost
    // media file). Render a variant from the source instead of returning 500,
    // and surface a missing original as 404.
    if let Some(relative) = media.thumbnail_path.as_deref() {
        if let Ok(path) = resolve_media_path(&state, relative) {
            let mut response = serve_file(path).await;
            insert_private_cache_header(&mut response);
            return Ok(response);
        }
    }
    let source = match media
        .transcoded_path
        .as_deref()
        .and_then(|relative| resolve_media_path(&state, relative).ok())
    {
        Some(path) => path,
        None => resolve_media_path(&state, &media.path).map_err(|_| AppError::NotFound)?,
    };
    render_image_response(
        &state,
        source,
        Some(media.mime_type.clone()),
        ImageQuery {
            size: Some(400),
            format: Some("jpeg".into()),
            q: None,
        },
        Some(format!("{}-thumb", media.hash)),
    )
    .await
}

async fn media_convert(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<ImageQuery>,
) -> AppResult<Response> {
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let path = resolve_media_path(&state, &media.path)?;
    render_image_response(
        &state,
        path,
        Some(media.mime_type.clone()),
        query,
        Some(format!("{}-orig", media.hash)),
    )
    .await
}

async fn media_metadata(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(json!({
        "width": media.width,
        "height": media.height,
        "duration": media.duration,
        "file_size": media.file_size,
        "mime_type": media.mime_type,
        "hash": media.hash
    })))
}

async fn related_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let tags = db::media_tags(state.pool()?, id).await?;
    let mut items = Vec::new();
    if let Some(tag) = tags.first() {
        let rows = sqlx::query_as::<_, crate::models::Media>(
            "SELECT m.id, m.filename, m.path, m.transcoded_path, m.thumbnail_path, m.hash, m.file_type::text AS file_type, \
             m.mime_type, m.file_size, m.width, m.height, m.duration, m.rating::text AS rating, m.star_rating, m.uploaded_at, m.custom_date, \
             m.is_shared, m.share_uuid, m.share_ai_metadata, m.share_language, m.source, m.description, m.parent_id, \
             m.parent_sort_position FROM media m JOIN media_tags mt ON mt.media_id = m.id WHERE mt.tag_id = $1 AND m.id <> $2 LIMIT 200",
        )
        .bind(tag.id)
        .bind(id)
        .fetch_all(state.pool()?)
        .await?;
        // Only suggest one member per parent-child family and exclude the
        // current item's own family, mirroring the upstream similarity index.
        let target_group = media.parent_id.unwrap_or(media.id);
        let mut seen_groups = std::collections::HashSet::new();
        let mut filtered = Vec::new();
        for row in rows {
            let group_id = row.parent_id.unwrap_or(row.id);
            if group_id == target_group || !seen_groups.insert(group_id) {
                continue;
            }
            filtered.push(row);
            if filtered.len() >= 20 {
                break;
            }
        }
        items = load_tags_for_response(state.pool()?, filtered).await?;
    }
    Ok(Json(json!({ "items": items, "status": "ready" })))
}

async fn adjacent_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let prev = sqlx::query_as::<_, (i64, String, String)>(
        "SELECT id, hash, rating::text FROM media WHERE id < $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(state.pool()?)
    .await?;
    let next = sqlx::query_as::<_, (i64, String, String)>(
        "SELECT id, hash, rating::text FROM media WHERE id > $1 ORDER BY id ASC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(state.pool()?)
    .await?;
    Ok(Json(json!({
        "prev_id": prev.as_ref().map(|row| row.0), "prev_hash": prev.as_ref().map(|row| row.1.clone()), "prev_rating": prev.as_ref().map(|row| row.2.clone()),
        "next_id": next.as_ref().map(|row| row.0), "next_hash": next.as_ref().map(|row| row.1.clone()), "next_rating": next.as_ref().map(|row| row.2.clone())
    })))
}

async fn media_albums(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let rows = sqlx::query_as::<_, (i64, String)>("SELECT a.id, a.name FROM albums a JOIN album_media am ON am.album_id = a.id WHERE am.media_id = $1")
        .bind(id).fetch_all(state.pool()?).await?;
    let albums = rows
        .into_iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect::<Vec<_>>();
    Ok(Json(json!({ "albums": albums })))
}

#[derive(Debug, Deserialize)]
struct AlbumsQuery {
    ids: String,
}

/// Album membership for many media items in one round trip. Media with no
/// albums are omitted; callers treat omission as "not in any album".
async fn media_albums_batch(
    State(state): State<AppState>,
    Query(query): Query<AlbumsQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let mut ids = query
        .ids
        .split(',')
        .filter_map(|value| value.trim().parse::<i64>().ok())
        .collect::<Vec<_>>();
    if ids.len() > 500 {
        return Err(AppError::BadRequest("Too many media IDs".into()));
    }
    ids.sort_unstable();
    ids.dedup();
    let rows = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT am.media_id, a.id, a.name FROM album_media am \
         JOIN albums a ON a.id = am.album_id \
         WHERE am.media_id = ANY($1) ORDER BY am.media_id, a.name",
    )
    .bind(&ids)
    .fetch_all(state.pool()?)
    .await?;
    let mut grouped: std::collections::BTreeMap<i64, Vec<serde_json::Value>> = Default::default();
    for (media_id, album_id, name) in rows {
        grouped
            .entry(media_id)
            .or_default()
            .push(json!({ "id": album_id, "name": name }));
    }
    let items = grouped
        .into_iter()
        .map(|(media_id, albums)| json!({ "media_id": media_id, "albums": albums }))
        .collect::<Vec<_>>();
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
struct BatchRequest {
    ids: Vec<i64>,
    projection: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BatchQuery {
    ids: String,
    projection: Option<String>,
}

async fn batch_media_get(
    State(state): State<AppState>,
    Query(query): Query<BatchQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let ids = query
        .ids
        .split(',')
        .filter_map(|value| value.parse::<i64>().ok())
        .collect::<Vec<_>>();
    batch_media(
        State(state),
        Json(BatchRequest {
            ids,
            projection: query.projection,
        }),
    )
    .await
}

async fn batch_media(
    State(state): State<AppState>,
    Json(payload): Json<BatchRequest>,
) -> AppResult<Json<serde_json::Value>> {
    if payload.ids.len() > 500 {
        return Err(AppError::BadRequest("Too many media IDs".into()));
    }
    if payload.projection.as_deref() == Some("info") {
        let rows = sqlx::query_as::<
            _,
            (
                i64,
                String,
                String,
                chrono::DateTime<chrono::Utc>,
                chrono::DateTime<chrono::Utc>,
                Option<String>,
            ),
        >(
            "SELECT id, filename, file_type::text, uploaded_at, \
             COALESCE(custom_date, uploaded_at), source \
             FROM media WHERE id = ANY($1)",
        )
        .bind(&payload.ids)
        .fetch_all(state.pool()?)
        .await?;
        let items = rows
            .into_iter()
            .map(
                |(id, filename, file_type, uploaded_at, custom_date, source)| {
                    json!({
                        "id": id,
                        "filename": filename,
                        "file_type": file_type,
                        "uploaded_at": uploaded_at,
                        "custom_date": custom_date,
                        "source": source,
                    })
                },
            )
            .collect::<Vec<_>>();
        return Ok(Json(json!({ "items": items })));
    }
    let items = sqlx::query_as::<_, crate::models::Media>(
        "SELECT id, filename, path, transcoded_path, thumbnail_path, hash, \
         file_type::text AS file_type, mime_type, file_size, width, height, duration, rating::text AS rating, star_rating, \
         uploaded_at, custom_date, is_shared, share_uuid, share_ai_metadata, share_language, source, description, \
         parent_id, parent_sort_position FROM media WHERE id = ANY($1)",
    )
    .bind(&payload.ids)
    .fetch_all(state.pool()?)
    .await?;
    let items = load_tags_for_response(state.pool()?, items).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
struct ChildrenQuery {
    ids: String,
}

// GET /api/media/children?ids=1,2,3 -> { "items": [ { "parent_id": 1, "id": 4 }, ... ] }
// One query covers every requested parent. More than 500 ids is rejected rather
// than silently truncated so callers can detect an oversized request.
async fn children_media(
    State(state): State<AppState>,
    Query(query): Query<ChildrenQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let mut ids = query
        .ids
        .split(',')
        .filter_map(|value| value.trim().parse::<i64>().ok())
        .collect::<Vec<_>>();
    if ids.len() > 500 {
        return Err(AppError::BadRequest("Too many media IDs".into()));
    }
    ids.sort_unstable();
    ids.dedup();
    let rows = sqlx::query_as::<_, (i64, i64)>(
        "SELECT parent_id, id FROM media WHERE parent_id = ANY($1) ORDER BY parent_id, id",
    )
    .bind(&ids)
    .fetch_all(state.pool()?)
    .await?;
    let items = rows
        .into_iter()
        .map(|(parent_id, id)| json!({ "parent_id": parent_id, "id": id }))
        .collect::<Vec<_>>();
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
struct BulkTagItem {
    id: i64,
    tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct BulkTagsRequest {
    items: Vec<BulkTagItem>,
}

async fn bulk_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<BulkTagsRequest>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    if payload.items.len() > 500 {
        return Err(AppError::BadRequest("Too many items (max 500)".into()));
    }
    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::new();
    for item in payload.items {
        if !seen.insert(item.id) {
            continue;
        }
        db::set_media_tags(state.pool()?, item.id, &item.tags).await?;
        ids.push(item.id);
    }
    Ok(Json(
        json!({ "status": "success", "updated_count": ids.len(), "updated_media_ids": ids }),
    ))
}

#[derive(Debug, Deserialize)]
struct BulkRatingItem {
    id: i64,
    rating: String,
}

#[derive(Debug, Deserialize)]
struct BulkRatingsRequest {
    items: Vec<BulkRatingItem>,
}

async fn bulk_ratings(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<BulkRatingsRequest>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    if payload.items.len() > 500 {
        return Err(AppError::BadRequest("Too many items (max 500)".into()));
    }
    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::new();
    for item in payload.items {
        if !seen.insert(item.id) {
            continue;
        }
        sqlx::query("UPDATE media SET rating = $1::rating_enum, updated_at = now() WHERE id = $2")
            .bind(normalize_rating(&item.rating)?)
            .bind(item.id)
            .execute(state.pool()?)
            .await?;
        ids.push(item.id);
    }
    Ok(Json(
        json!({ "status": "success", "updated_count": ids.len(), "updated_media_ids": ids }),
    ))
}

#[derive(Debug, Deserialize)]
struct BatchIdsRequest {
    ids: Vec<i64>,
}

async fn booru_source_date(source: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let url = url::Url::parse(source.trim()).ok()?;
    let id = crate::routes::url_import::booru_post_id(&url)?;
    let mut api_url = url.clone();
    api_url.set_path(&format!("/posts/{id}.json"));
    api_url.set_query(None);
    api_url.set_fragment(None);
    let fetched = crate::safe_fetch::fetch(api_url.as_str(), 16 * 1024 * 1024)
        .await
        .ok()?;
    if !fetched.status.is_success() {
        return None;
    }
    let data: Value = serde_json::from_slice(&fetched.bytes).ok()?;
    let raw = data["created_at"]
        .as_str()
        .or_else(|| data["uploaded_at"].as_str())?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|date| date.with_timezone(&chrono::Utc))
}

async fn batch_scan_dates(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<BatchIdsRequest>,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    if payload.ids.len() > 500 {
        return Err(AppError::BadRequest("Too many media IDs".into()));
    }
    if payload.ids.is_empty() {
        return Ok(Json(json!({ "items": {} })));
    }
    let pool = state.pool()?;
    let rows = sqlx::query_as::<_, (i64, String, Option<String>)>(
        "SELECT id, path, source FROM media WHERE id = ANY($1)",
    )
    .bind(&payload.ids)
    .fetch_all(pool)
    .await?;
    let mut items = serde_json::Map::new();
    for (id, relative_path, source) in rows {
        let mut resolved_date = None;
        let mut origin = None;
        if let Some(source) = source.as_deref() {
            if let Some(date) = booru_source_date(source).await {
                resolved_date = Some(date);
                origin = Some("booru".to_owned());
            }
        }
        if resolved_date.is_none() {
            if let Ok(path) = resolve_media_path(&state, &relative_path) {
                let parsed = crate::metadata::parse(&path);
                if let Some(date) = parsed
                    .date
                    .as_deref()
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                {
                    resolved_date = Some(date.with_timezone(&chrono::Utc));
                    origin = Some(parsed.confidence.to_owned());
                }
            }
        }
        items.insert(
            id.to_string(),
            json!({
                "custom_date": resolved_date.map(|date| date.to_rfc3339()),
                "origin": origin,
            }),
        );
    }
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
struct BulkMetadataItem {
    id: i64,
    #[serde(default)]
    custom_date: Option<Value>,
    #[serde(default)]
    source: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct BulkMetadataRequest {
    items: Vec<BulkMetadataItem>,
}

async fn bulk_update_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<BulkMetadataRequest>,
) -> AppResult<Json<Value>> {
    require_write(&state, &headers, &uri).await?;
    if payload.items.len() > 500 {
        return Err(AppError::BadRequest("Too many items (max 500)".into()));
    }
    if payload.items.is_empty() {
        return Ok(Json(json!({
            "status": "success",
            "updated_count": 0,
            "updated_media_ids": [],
        })));
    }
    let mut seen = std::collections::HashSet::new();
    for item in &payload.items {
        if !seen.insert(item.id) {
            return Err(AppError::BadRequest(
                "Duplicate media IDs in update request".into(),
            ));
        }
    }
    let mut parsed = Vec::with_capacity(payload.items.len());
    for item in payload.items {
        let custom_date = match item.custom_date {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(value)) if value.trim().is_empty() => Some(None),
            Some(Value::String(value)) => {
                let parsed = chrono::DateTime::parse_from_rfc3339(value.trim())
                    .map_err(|_| {
                        AppError::BadRequest(format!(
                            "Invalid custom_date format for media ID {}",
                            item.id
                        ))
                    })?
                    .with_timezone(&chrono::Utc);
                Some(Some(parsed))
            }
            Some(_) => {
                return Err(AppError::BadRequest(format!(
                    "Invalid custom_date format for media ID {}",
                    item.id
                )))
            }
        };
        let source = match item.source {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(value)) => {
                let trimmed = value.trim();
                Some(if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                })
            }
            Some(_) => {
                return Err(AppError::BadRequest(format!(
                    "Invalid source value for media ID {}",
                    item.id
                )))
            }
        };
        parsed.push((item.id, custom_date, source));
    }
    let ids = parsed.iter().map(|(id, _, _)| *id).collect::<Vec<_>>();
    let mut tx = state.pool()?.begin().await?;
    let rows = sqlx::query_as::<
        _,
        (
            i64,
            chrono::DateTime<chrono::Utc>,
            Option<chrono::DateTime<chrono::Utc>>,
            Option<String>,
        ),
    >(
        "SELECT id, uploaded_at, custom_date, source FROM media WHERE id = ANY($1) FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut existing = std::collections::HashMap::new();
    for (id, uploaded_at, custom_date, source) in rows {
        existing.insert(id, (uploaded_at, custom_date, source));
    }
    let missing = ids
        .iter()
        .copied()
        .filter(|id| !existing.contains_key(id))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        let sample = missing.into_iter().take(10).collect::<Vec<_>>();
        return Err(AppError::BadRequest(format!(
            "Media items not found: {sample:?}"
        )));
    }
    let mut updated_ids = Vec::new();
    for (id, custom_date, source) in parsed {
        let (uploaded_at, current_date, current_source) = existing
            .get(&id)
            .cloned()
            .ok_or_else(|| AppError::BadRequest(format!("Media item not found: {id}")))?;
        let mut changed = false;
        let mut target_date = current_date;
        let mut target_source = current_source;
        if let Some(value) = custom_date {
            let target = value.unwrap_or(uploaded_at);
            if target_date != Some(target) {
                target_date = Some(target);
                changed = true;
            }
        }
        if let Some(value) = source {
            if target_source != value {
                target_source = value;
                changed = true;
            }
        }
        if changed {
            sqlx::query(
                "UPDATE media SET custom_date = $1, source = $2, updated_at = now() WHERE id = $3",
            )
            .bind(target_date)
            .bind(target_source)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            updated_ids.push(id);
        }
    }
    tx.commit().await?;
    Ok(Json(json!({
        "status": "success",
        "updated_count": updated_ids.len(),
        "updated_media_ids": updated_ids,
    })))
}

#[derive(Debug, Deserialize)]
struct DescriptionRequest {
    text: String,
}

async fn preview_description(Json(payload): Json<DescriptionRequest>) -> Json<serde_json::Value> {
    Json(
        json!({ "html": format!("<p>{}</p>", crate::media::html_escape(&payload.text).replace('\n', "<br>" )) }),
    )
}

#[derive(Debug, Deserialize)]
struct AlbumContextQuery {
    album_id: i64,
}

async fn album_context(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<AlbumContextQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let pool = state.pool()?;
    let album = db::find_album(pool, query.album_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let (media, _) = db::album_media(pool, query.album_id, 1, 500).await?;
    let items = load_tags_for_response(pool, media).await?;
    let _ = id;
    Ok(Json(json!({
        "album": { "id": album.id, "name": album.name },
        "items": items
    })))
}

#[derive(Debug, Deserialize)]
struct ReorderMedia {
    media_ids: Vec<i64>,
}

async fn reorder_children(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<ReorderMedia>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    for (position, child_id) in payload.media_ids.into_iter().enumerate() {
        sqlx::query(
            "UPDATE media SET parent_sort_position = $1, updated_at = now() \
             WHERE id = $2 AND parent_id = $3",
        )
        .bind(position as i32)
        .bind(child_id)
        .bind(id)
        .execute(state.pool()?)
        .await?;
    }
    Ok(Json(json!({ "message": "Child order updated" })))
}

async fn clear_children_order(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    sqlx::query(
        "UPDATE media SET parent_sort_position = NULL, updated_at = now() WHERE parent_id = $1",
    )
    .bind(id)
    .execute(state.pool()?)
    .await?;
    Ok(Json(json!({ "message": "Child order cleared" })))
}

#[derive(Debug, Deserialize, Default)]
struct ShareSettings {
    share_ai_metadata: Option<bool>,
    share_language: Option<String>,
}

async fn share_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    payload: Option<Json<ShareSettings>>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    let payload = payload.map(|Json(value)| value).unwrap_or_default();
    let share_uuid = Uuid::new_v4();
    let media = sqlx::query_as::<_, crate::models::Media>(
        "UPDATE media SET is_shared = true, share_uuid = COALESCE(share_uuid, $1), \
         share_ai_metadata = COALESCE($2, share_ai_metadata), share_language = COALESCE($3, share_language), updated_at = now() \
         WHERE id = $4 RETURNING id, filename, path, transcoded_path, thumbnail_path, hash, \
         file_type::text AS file_type, mime_type, file_size, width, height, duration, rating::text AS rating, star_rating, \
         uploaded_at, custom_date, is_shared, share_uuid, share_ai_metadata, share_language, source, description, \
         parent_id, parent_sort_position",
    )
    .bind(share_uuid)
    .bind(payload.share_ai_metadata)
    .bind(payload.share_language)
    .bind(id)
    .fetch_optional(state.pool()?)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(Json(json!({
        "share_uuid": media.share_uuid,
        "share_url": format!("/shared/{}", media.share_uuid.unwrap_or(share_uuid)),
        "share_ai_metadata": media.share_ai_metadata
    })))
}

async fn share_settings(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<ShareSettings>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let share_ai_metadata = payload.share_ai_metadata.unwrap_or(media.share_ai_metadata);
    let share_language = match payload.share_language {
        Some(language) => Some(language),
        None => media.share_language.clone(),
    };
    sqlx::query(
        "UPDATE media SET share_ai_metadata = $1, share_language = $2, updated_at = now() WHERE id = $3",
    )
    .bind(share_ai_metadata)
    .bind(&share_language)
    .bind(id)
    .execute(state.pool()?)
    .await?;
    Ok(Json(json!({
        "share_ai_metadata": share_ai_metadata,
        "share_language": share_language
    })))
}

async fn unshare_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<StatusCode> {
    require_write(&state, &headers, &uri).await?;
    sqlx::query(
        "UPDATE media SET is_shared = false, share_uuid = NULL, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(state.pool()?)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
