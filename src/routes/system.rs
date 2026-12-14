use crate::auth::authenticate;
use crate::db;
use crate::error::{AppError, AppResult};
use crate::search;
use crate::state::AppState;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

pub const FORMATS_JSON: &str = r#"{
  ".jpg":{"category":"image","mime_type":"image/jpeg","aliases":[".jpeg"]},
  ".png":{"category":"image","mime_type":"image/png","aliases":[]},
  ".webp":{"category":"image","mime_type":"image/webp","aliases":[]},
  ".gif":{"category":"image","mime_type":"image/gif","aliases":[]},
  ".bmp":{"category":"image","mime_type":"image/bmp","aliases":[]},
  ".tiff":{"category":"image","mime_type":"image/tiff","aliases":[".tif"]},
  ".jxl":{"category":"image","mime_type":"image/jxl","aliases":[]},
  ".heic":{"category":"image","mime_type":"image/heic","aliases":[".heif"]},
  ".avif":{"category":"image","mime_type":"image/avif","aliases":[]},
  ".mp4":{"category":"video","mime_type":"video/mp4","aliases":[]},
  ".webm":{"category":"video","mime_type":"video/webm","aliases":[]},
  ".mov":{"category":"video","mime_type":"video/quicktime","aliases":[]},
  ".m4v":{"category":"video","mime_type":"video/x-m4v","aliases":[]},
  ".mkv":{"category":"video","mime_type":"video/x-matroska","aliases":[]},
  ".avi":{"category":"video","mime_type":"video/x-msvideo","aliases":[]}
}"#;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/instance-info", get(instance_info))
        .route("/search", get(search_media))
        .route("/search/random", get(random_media))
        .route(
            "/search/qualifier-autocomplete",
            get(qualifier_autocomplete),
        )
        .route("/search/syntax-guide", get(syntax_guide))
        .route("/shared/{uuid}", get(shared_media))
        .route("/shared/{uuid}/file", get(shared_file))
        .route("/shared/{uuid}/thumbnail", get(shared_thumbnail))
        .route("/shared/{uuid}/status", get(shared_status))
        .route("/shared/{uuid}/metadata", get(shared_metadata))
        .route("/custom-background/file", get(public_custom_background_file))
        .route(
            "/admin/custom-background/upload",
            post(upload_custom_background),
        )
        .route(
            "/admin/custom-background/file",
            get(admin_custom_background_file),
        )
        .route("/admin/scan-media", post(scan_media))
        .route("/admin/stats", get(stats))
        .route("/admin/translations", get(admin_translations))
        .route("/admin/maintenance/status", get(maintenance_status))
        .route("/admin/themes", get(admin_themes))
        .route("/admin/languages", get(admin_languages))
        .route("/changelog", get(changelog))
        .route("/changelog/acknowledge", post(acknowledge_changelog))
        .route("/acknowledgements", get(acknowledgements))
        .route("/health", get(health))
}

async fn instance_info(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: Uri,
) -> Json<Value> {
    let settings = state.inner.settings.read().await.clone();
    let auth = authenticate(&state, &headers, &uri)
        .await
        .unwrap_or(crate::auth::AuthContext {
            user: None,
            permission: "read".into(),
        });
    let access_level = if auth.user.is_some() {
        "admin"
    } else if settings.require_auth {
        "none"
    } else {
        "read"
    };
    Json(json!({
        "app_name": settings.app_name,
        "app_version": env!("CARGO_PKG_VERSION"),
        "auth_required": settings.require_auth,
        "access_level": access_level,
        "theme": { "id": settings.theme, "css_path": format!("/static/css/themes/{}.css", settings.theme) },
        "language": { "id": settings.language, "name": "English", "native_name": "English" },
        "keybindings": { "bindings": {} },
        "supported_formats": serde_json::from_str::<Value>(FORMATS_JSON).unwrap_or(Value::Null)
    }))
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: Option<String>,
    page: Option<i64>,
    limit: Option<i64>,
    rating: Option<String>,
    sort: Option<String>,
    order: Option<String>,
}

async fn search_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SearchQuery>,
) -> AppResult<Response> {
    if let Some(sort) = &query.sort {
        search::validate_sort(sort)?;
    }
    let mut combined = query.q.clone().unwrap_or_default();
    if let Some(sort) = &query.sort {
        combined.push_str(&format!(" sort:{sort}"));
    }
    if let Some(order) = &query.order {
        combined.push_str(&format!(" order:{order}"));
    }
    if let Some(limit) = query.limit {
        combined.push_str(&format!(" limit:{limit}"));
    }
    if let Some(page) = query.page {
        combined.push_str(&format!(" page:{page}"));
    }
    let key = format!(
        "search:{}:{}",
        combined,
        query.rating.as_deref().unwrap_or("")
    );
    let pool = state.pool()?;
    let rev = db::catalog_revision(pool).await?;
    state
        .inner
        .caches
        .respond_json(rev, &key, &headers, || async {
            let (response, canonical) =
                search::search_media(&state, &combined, query.rating.as_deref()).await?;
            let mut value = serde_json::to_value(response)?;
            value["query"] = json!(canonical);
            Ok(value)
        })
        .await
}

async fn random_media(
    State(state): State<AppState>,
    Query(query): Query<RandomQuery>,
) -> AppResult<Json<Value>> {
    let media = search::random(&state, query.rating.as_deref()).await?;
    Ok(Json(json!({ "id": media.as_ref().map(|item| item.id) })))
}

#[derive(Debug, Deserialize)]
struct RandomQuery {
    rating: Option<String>,
}

async fn qualifier_autocomplete(Query(query): Query<QualifierQuery>) -> Json<Value> {
    let qualifier = query.qualifier.unwrap_or_default().to_lowercase();
    let values = match qualifier.as_str() {
        "rating" => vec![
            ("safe", "Safe"),
            ("questionable", "Questionable"),
            ("explicit", "Explicit"),
        ],
        "type" | "filetype" => vec![("image", "Image"), ("gif", "GIF"), ("video", "Video")],
        "sort" | "order" => vec![
            ("uploaded_at", "Upload date"),
            ("custom_date", "Custom date"),
            ("filename", "Filename"),
            ("file_size", "File size"),
            ("random", "Random"),
            ("asc", "Ascending"),
            ("desc", "Descending"),
        ],
        "parent" => vec![("none", "No parent"), ("any", "Has parent")],
        _ => vec![],
    };
    Json(json!(values
        .into_iter()
        .map(|(value, label)| json!({ "value": value, "label": label }))
        .collect::<Vec<_>>()))
}

#[derive(Debug, Deserialize)]
struct QualifierQuery {
    qualifier: Option<String>,
}

async fn syntax_guide(Query(query): Query<LanguageQuery>) -> Json<Value> {
    Json(json!({
        "html": "<p>Search supports tags, <code>-excluded_tag</code>, <code>rating:safe</code>, <code>type:image</code>, <code>sort:uploaded_at</code>, and <code>order:desc</code>.</p>",
        "language": query.lang.unwrap_or_else(|| "en".into())
    }))
}

#[derive(Debug, Deserialize)]
struct LanguageQuery {
    lang: Option<String>,
}

async fn shared_media(
    State(state): State<AppState>,
    Path(uuid): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let media = db::find_shared_media(state.pool()?, uuid)
        .await?
        .ok_or(AppError::NotFound)?;
    let tags = db::media_tags(state.pool()?, media.id).await?;
    Ok(Json(json!({
        "type": "media",
        "data": {
            "filename": media.filename,
            "file_type": media.file_type,
            "mime_type": media.mime_type,
            "file_size": media.file_size,
            "width": media.width,
            "height": media.height,
            "duration": media.duration,
            "uploaded_at": media.uploaded_at,
            "custom_date": media.custom_date,
            "is_shared": media.is_shared,
            "share_uuid": media.share_uuid,
            "share_language": media.share_language,
            "share_ai_metadata": media.share_ai_metadata,
            "rating": media.rating,
            "tags": tags.into_iter().map(|tag| json!({ "name": tag.name, "category": tag.category })).collect::<Vec<_>>()
        }
    })))
}

#[derive(Debug, Deserialize)]
struct SharedFileQuery {
    #[serde(default)]
    download: bool,
}

async fn shared_file(
    State(state): State<AppState>,
    Path(uuid): Path<Uuid>,
    Query(query): Query<SharedFileQuery>,
) -> AppResult<Response> {
    let media = db::find_shared_media(state.pool()?, uuid)
        .await?
        .ok_or(AppError::NotFound)?;
    if !query.download {
        if let Some(relative) = media.transcoded_path.as_deref() {
            let path = crate::media::resolve_media_path(&state, relative)?;
            return Ok(crate::media::serve_file(path).await);
        }
        // Browsers cannot decode JPEG XL (and most cannot decode HEIC);
        // serve the same cached JPEG rendition the owner-facing viewer uses.
        if media.file_type == "image"
            && matches!(
                media.mime_type.as_str(),
                "image/jxl" | "image/heic" | "image/heif"
            )
        {
            let path = crate::media::resolve_media_path(&state, &media.path)?;
            return crate::routes::media::render_image_response(
                &state,
                path,
                Some(media.mime_type.clone()),
                crate::routes::media::ImageQuery {
                    size: None,
                    format: Some("jpeg".into()),
                    q: None,
                },
                Some(format!("{}-orig", media.hash)),
            )
            .await;
        }
        let path = crate::media::shared_file_path(&state, &media).await?;
        return Ok(crate::media::serve_file(path).await);
    }
    let path = crate::media::shared_file_path(&state, &media).await?;
    // Metadata stripping can change the extension (JXL -> jpg), so name the
    // download after the bytes that are actually served.
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let stem = media
        .filename
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(media.filename.as_str());
    let filename = if extension.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{extension}")
    };
    let mut response = crate::media::serve_file(path).await;
    let disposition = axum::http::HeaderValue::from_str(&format!(
        "attachment; filename=\"{}\"",
        crate::media::sanitize_filename(&filename)
    ))
    .unwrap_or_else(|_| axum::http::HeaderValue::from_static("attachment"));
    response
        .headers_mut()
        .insert(axum::http::header::CONTENT_DISPOSITION, disposition);
    // What this URL returns depends on the current sharing mode, so a cached
    // copy could hand out the original after metadata sharing was turned off.
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

async fn shared_thumbnail(
    State(state): State<AppState>,
    Path(uuid): Path<Uuid>,
) -> AppResult<Response> {
    let media = db::find_shared_media(state.pool()?, uuid)
        .await?
        .ok_or(AppError::NotFound)?;
    let relative = media.thumbnail_path.as_deref().ok_or(AppError::NotFound)?;
    let path = crate::media::resolve_media_path(&state, relative)?;
    Ok(crate::media::serve_file(path).await)
}

async fn shared_status(
    State(state): State<AppState>,
    Path(uuid): Path<Uuid>,
) -> AppResult<Json<Value>> {
    db::find_shared_media(state.pool()?, uuid)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(json!({ "status": "ready" })))
}

async fn shared_metadata(
    State(state): State<AppState>,
    Path(uuid): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let media = db::find_shared_media(state.pool()?, uuid)
        .await?
        .ok_or(AppError::NotFound)?;
    if !media.share_ai_metadata {
        return Ok(Json(json!({})));
    }
    Ok(Json(json!({
        "width": media.width,
        "height": media.height,
        "duration": media.duration,
        "file_size": media.file_size,
        "mime_type": media.mime_type,
        "hash": media.hash
    })))
}

async fn scan_media(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    crate::auth::require_admin(&state, &headers, &uri).await?;
    let pool = state.pool()?;
    let media_root = state.inner.media_root.clone();
    let base = media_root.join("original");
    let tracked_hashes = sqlx::query_scalar::<_, String>("SELECT hash FROM media")
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let tracked_paths = sqlx::query_scalar::<_, String>("SELECT path FROM media")
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect::<std::collections::HashSet<_>>();

    // Collect candidates with cheap metadata first; hashing is only done for
    // files whose (size, mtime) is not already in the cache.
    let mut candidates: Vec<(String, std::path::PathBuf, u64, i64)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for folder in ["Images", "Video"] {
        for entry in walkdir::WalkDir::new(base.join(folder))
            .into_iter()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_file())
        {
            let path = entry.path().to_path_buf();
            let filename = path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("");
            if crate::media::media_type(filename, "").is_none() {
                continue;
            }
            let Some((size, mtime)) = crate::hash_index::file_stamp(&path) else {
                continue;
            };
            let relative = path
                .strip_prefix(&media_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            seen.insert(relative.clone());
            candidates.push((relative, path, size, mtime));
        }
    }

    let data_dir = state.inner.config.data_dir.clone();
    let mut index = crate::hash_index::HashIndex::load(&data_dir);
    let mut stamps = std::collections::HashMap::new();
    let mut hashes: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut pending: Vec<(String, std::path::PathBuf)> = Vec::new();
    for (relative, path, size, mtime) in &candidates {
        stamps.insert(relative.clone(), (*size, *mtime));
        match index.lookup(relative, *size, *mtime) {
            Some(hash) => {
                hashes.insert(relative.clone(), hash.to_owned());
            }
            None => pending.push((relative.clone(), path.clone())),
        }
    }
    let hashed = pending.len();
    for (relative, hash) in crate::hash_index::sha256_many(pending).await {
        if let Some((size, mtime)) = stamps.get(&relative) {
            index.insert(relative.clone(), *size, *mtime, hash.clone());
            hashes.insert(relative, hash);
        }
    }
    index.retain_seen(&seen);
    index.save(&data_dir);

    let mut files = Vec::new();
    for (relative, path, _, _) in &candidates {
        let Some(hash) = hashes.get(relative) else {
            continue;
        };
        if !tracked_hashes.contains(hash) {
            files.push(path.to_string_lossy().into_owned());
        }
    }
    files.sort();

    // Rows whose original file no longer exists. These are the "ghosts" that
    // keep showing up in the gallery after files are deleted or converted.
    let missing = tracked_paths
        .iter()
        .filter(|relative| !media_root.join(relative).is_file())
        .cloned()
        .collect::<Vec<_>>();

    Ok(Json(json!({
        "new_files": files.len(),
        "files": files,
        "missing": missing.len(),
        "missing_files": missing,
        "scanned": candidates.len(),
        "hashed": hashed,
        "cached": candidates.len().saturating_sub(hashed),
    })))
}

async fn stats(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    crate::auth::require_admin(&state, &headers, &uri).await?;
    let pool = state.pool()?;
    let rev = db::catalog_revision(pool).await?;
    let key = "admin-stats";
    if let Some(cached) = state.inner.caches.get(rev, key).await {
        return Ok(cached.respond(&headers).await);
    }

    // Single scan over media for every media-derived number.
    let (
        media_total,
        storage_total,
        images,
        gifs,
        videos,
        safe,
        questionable,
        explicit,
        children,
        parents,
    ) = sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64)>(
        "SELECT count(*), COALESCE(sum(file_size), 0)::bigint, \
                    count(*) FILTER (WHERE file_type = 'image'), \
                    count(*) FILTER (WHERE file_type = 'gif'), \
                    count(*) FILTER (WHERE file_type = 'video'), \
                    count(*) FILTER (WHERE rating = 'safe'), \
                    count(*) FILTER (WHERE rating = 'questionable'), \
                    count(*) FILTER (WHERE rating = 'explicit'), \
                    count(*) FILTER (WHERE parent_id IS NOT NULL), \
                    (SELECT count(DISTINCT parent_id) FROM media WHERE parent_id IS NOT NULL) \
             FROM media",
    )
    .fetch_one(pool)
    .await?;
    let by_type = json!({ "image": images, "gif": gifs, "video": videos });
    let by_rating = json!({ "safe": safe, "questionable": questionable, "explicit": explicit });

    let (tags_total, aliases_total, tags_with_aliases) = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT (SELECT count(*) FROM tags), \
                    (SELECT count(*) FROM tag_aliases), \
                    (SELECT count(DISTINCT target_tag_id) FROM tag_aliases)",
    )
    .fetch_one(pool)
    .await?;
    let top_tags = sqlx::query_as::<_, (String, i32)>(
        "SELECT name, post_count FROM tags ORDER BY post_count DESC, name LIMIT 10",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(name, count)| json!({ "name": name, "count": count }))
    .collect::<Vec<_>>();
    let category_rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT category::text, count(*) FROM tags GROUP BY category",
    )
    .fetch_all(pool)
    .await?;
    let mut tag_categories =
        json!({ "general": 0, "artist": 0, "character": 0, "copyright": 0, "meta": 0 });
    for (category, count) in category_rows {
        tag_categories[category.as_str()] = json!(count);
    }
    let top_by_category_rows = sqlx::query_as::<_, (String, String, i32)>(
        "SELECT c.category::text, t.name, t.post_count \
         FROM unnest(ARRAY['general','artist','character','copyright','meta']::tag_category_enum[]) AS c(category) \
         CROSS JOIN LATERAL ( \
             SELECT name, post_count FROM tags \
             WHERE category = c.category \
             ORDER BY post_count DESC, name \
             LIMIT 5 \
         ) t \
         ORDER BY c.category::text, t.post_count DESC, t.name",
    )
    .fetch_all(pool)
    .await?;
    let mut top_by_category = json!({
        "general": [], "artist": [], "character": [], "copyright": [], "meta": []
    });
    for (category, name, count) in top_by_category_rows {
        top_by_category[category.as_str()]
            .as_array_mut()
            .expect("top-by-category buckets are arrays")
            .push(json!({ "name": name, "count": count }));
    }
    // Ensure every chart category exists, even when there are no tags in it.
    for category in ["general", "artist", "character", "copyright", "meta"] {
        if top_by_category.get(category).is_none() {
            top_by_category[category] = json!([]);
        }
    }

    let albums_total = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM albums")
        .fetch_one(pool)
        .await?;
    let size_rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT CASE WHEN cached_media_count = 0 THEN '0' \
                    WHEN cached_media_count <= 10 THEN '1-10' \
                    WHEN cached_media_count <= 50 THEN '11-50' \
                    WHEN cached_media_count <= 100 THEN '51-100' ELSE '100+' END AS bucket, \
                count(*) FROM albums GROUP BY bucket",
    )
    .fetch_all(pool)
    .await?;
    let mut size_distribution = json!({ "0": 0, "1-10": 0, "11-50": 0, "51-100": 0, "100+": 0 });
    for (bucket, count) in size_rows {
        size_distribution[bucket.as_str()] = json!(count);
    }
    let upload_trends = sqlx::query_as::<_, (String, i64)>(
        "SELECT to_char(uploaded_at, 'YYYY-MM-DD') AS day, count(*) FROM media GROUP BY day ORDER BY day DESC LIMIT 30",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(date, count)| json!({ "date": date, "count": count }))
    .collect::<Vec<_>>();

    let value = json!({
        "media": {
            "total": media_total,
            "by_type": by_type,
            "by_rating": by_rating,
            "relationships": { "total_parents": parents, "total_children": children }
        },
        "tags": {
            "total": tags_total,
            "total_aliases": aliases_total,
            "total_with_aliases": tags_with_aliases,
            "top_tags": top_tags,
            "by_category": tag_categories,
            "top_tags_by_category": top_by_category
        },
        "albums": {
            "total": albums_total,
            "size_distribution": size_distribution
        },
        "storage": { "total_bytes": storage_total },
        "upload_trends": upload_trends
    });
    let body = serde_json::to_vec(&value)?;
    let tag = crate::cache::etag(rev, key);
    state
        .inner
        .caches
        .insert(rev, key.to_string(), tag, body)
        .await;
    let cached = state
        .inner
        .caches
        .get(rev, key)
        .await
        .ok_or_else(|| AppError::Internal("response cache lost an insert".into()))?;
    Ok(cached.respond(&headers).await)
}

async fn maintenance_status(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    crate::auth::require_admin(&state, &headers, &uri).await?;
    Ok(Json(json!({
        "running": false,
        "jobs": crate::job_registry::all()
    })))
}

async fn changelog(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let settings = state.inner.settings.read().await.clone();
    let seen = settings
        .extra
        .get("last_seen_version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let version = env!("CARGO_PKG_VERSION");
    Ok(Json(json!({
        "needs_modal": seen != version,
        "current_version": version,
        "html": format!("<p>Blombooru Rust port {} is ready. See the repository CHANGELOG for details.</p>", version)
    })))
}

async fn acknowledge_changelog(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let mut settings = state.inner.settings.read().await.clone();
    settings
        .extra
        .insert("last_seen_version".into(), json!(env!("CARGO_PKG_VERSION")));
    if state.inner.demo_mode {
        crate::demo::save_settings(&state.inner.config.data_dir, &settings)?;
    } else {
        db::save_settings(state.pool()?, &settings).await?;
    }
    *state.inner.settings.write().await = settings;
    Ok(Json(json!({ "success": true })))
}

async fn acknowledgements(State(state): State<AppState>) -> Json<Value> {
    let path = state
        .inner
        .config
        .frontend_dir
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("ACKNOWLEDGEMENTS.md");
    let html = std::fs::read_to_string(path)
        .map(|text| {
            format!(
                "<pre class=\"whitespace-pre-wrap\">{}</pre>",
                crate::media::html_escape(&text)
            )
        })
        .unwrap_or_else(|_| "<p>Acknowledgements are unavailable.</p>".into());
    Json(json!({ "html": html }))
}

fn theme_name(id: &str) -> String {
    id.split(['_', '-'])
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

async fn admin_themes(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    crate::auth::require_admin_or_demo(&state, &headers, &uri).await?;
    let mut themes = Vec::new();
    let builtins = state.inner.config.frontend_dir.join("static/css/themes");
    if let Ok(entries) = std::fs::read_dir(builtins) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("css") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let id = id.to_owned();
            themes.push(json!({
                "id": id,
                "name": theme_name(&id),
                "is_dark": id.contains("dark"),
                "css_path": format!("/static/css/themes/{id}.css")
            }));
        }
    }
    let custom = state.inner.config.data_dir.join("custom_themes");
    if let Ok(entries) = std::fs::read_dir(custom) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("css") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let id = id.to_owned();
            themes.push(json!({
                "id": id,
                "name": theme_name(&id),
                "is_dark": id.contains("dark"),
                "css_path": format!("/data/themes/{id}.css")
            }));
        }
    }
    themes.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let current = state.inner.settings.read().await.theme.clone();
    Ok(Json(json!({ "themes": themes, "current_theme": current })))
}

async fn admin_languages(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<Value>> {
    crate::auth::require_admin_or_demo(&state, &headers, &uri).await?;
    let mut languages = Vec::new();
    if let Ok(entries) = std::fs::read_dir(state.inner.config.frontend_dir.join("static/locales")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let native_name = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| {
                    value
                        .get("meta")
                        .and_then(|meta| meta.get("native_name"))
                        .or_else(|| value.get("_meta").and_then(|meta| meta.get("native_name")))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| id.to_owned());
            languages.push(json!({ "id": id, "native_name": native_name }));
        }
    }
    languages.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    if languages.is_empty() {
        languages.push(json!({ "id": "en", "native_name": "English" }));
    }
    let current = state.inner.settings.read().await.language.clone();
    Ok(Json(
        json!({ "languages": languages, "current_language": current }),
    ))
}

#[derive(Debug, Deserialize)]
struct TranslationsQuery {
    lang: Option<String>,
}

async fn admin_translations(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(query): Query<TranslationsQuery>,
) -> AppResult<Json<Value>> {
    crate::auth::require_admin(&state, &headers, &uri).await?;
    let requested = query.lang.unwrap_or_default().to_lowercase();
    // Whitelist rather than trusting the query string as a path component.
    let lang = match requested.as_str() {
        "en" | "ru" | "sv" | "zh-cn" => requested,
        _ => "en".to_string(),
    };
    let path = state
        .inner
        .config
        .frontend_dir
        .join("static/locales")
        .join(format!("{lang}.json"));
    let bytes = std::fs::read(&path).map_err(|_| AppError::NotFound)?;
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Json(value))
}

#[derive(Debug, Deserialize)]
pub struct BackgroundFileQuery {
    v: Option<String>,
}

/// GET /api/custom-background/file — serve the enabled standalone uploaded
/// wallpaper (public when the instance allows public reads).
pub async fn public_custom_background_file(
    State(state): State<AppState>,
    Query(query): Query<BackgroundFileQuery>,
) -> Response {
    use crate::custom_background::{
        background_file_response, background_version_token, get_background_file_path,
        sanitize_custom_background,
    };
    let settings = state.inner.settings.read().await.clone();
    let bg = sanitize_custom_background(
        settings
            .extra
            .get("custom_background")
            .unwrap_or(&Value::Null),
    );
    if !bg.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        return crate::custom_background::not_found_json("Custom background not enabled");
    }
    let Some(filename) = bg
        .get("uploaded_filename")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return crate::custom_background::not_found_json(
            "No uploaded custom background configured",
        );
    };
    let Some(path) =
        get_background_file_path(&state.inner.config.data_dir, &filename)
    else {
        return crate::custom_background::not_found_json("Custom background file not found");
    };
    let scope = if settings.require_auth {
        "private"
    } else {
        "public"
    };
    let expected = background_version_token(&filename);
    let version_matches = query
        .v
        .as_deref()
        .is_some_and(|value| !value.is_empty() && value == expected);
    let cache_control = if version_matches {
        format!("{scope}, max-age=31536000, immutable")
    } else {
        format!("{scope}, no-cache")
    };
    background_file_response(path, &filename, &cache_control).await
}

/// GET /api/admin/custom-background/file — serve the saved uploaded wallpaper
/// to authenticated admins even while it is disabled.
pub async fn admin_custom_background_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    use crate::custom_background::{
        background_file_response, get_background_file_path, sanitize_custom_background,
    };
    if let Err(error) = crate::auth::require_admin_or_demo(&state, &headers, &uri).await {
        return error.into_response();
    }
    let settings = state.inner.settings.read().await.clone();
    let bg = sanitize_custom_background(
        settings
            .extra
            .get("custom_background")
            .unwrap_or(&Value::Null),
    );
    let Some(filename) = bg
        .get("uploaded_filename")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return crate::custom_background::not_found_json("Custom background file not found");
    };
    let Some(path) =
        get_background_file_path(&state.inner.config.data_dir, &filename)
    else {
        return crate::custom_background::not_found_json("Custom background file not found");
    };
    background_file_response(path, &filename, "private, no-cache").await
}

/// POST /api/admin/custom-background/upload — validate, sanitize and store a
/// standalone wallpaper image.
pub async fn upload_custom_background(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    mut multipart: Multipart,
) -> AppResult<Response> {
    use crate::custom_background::{
        validate_and_store_uploaded_background, MAX_WALLPAPER_BYTES,
    };
    crate::auth::require_admin_or_demo(&state, &headers, &uri).await?;
    let mut raw: Option<Vec<u8>> = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::BadRequest(format!("Invalid upload: {error}")))?
    {
        if field.name() != Some("file") {
            continue;
        }
        let mut data = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|error| AppError::BadRequest(format!("Invalid upload: {error}")))?
        {
            if data.len().saturating_add(chunk.len()) > MAX_WALLPAPER_BYTES {
                return Err(AppError::PayloadTooLarge);
            }
            data.extend_from_slice(&chunk);
        }
        raw = Some(data);
        break;
    }
    let Some(raw) = raw else {
        return Ok(crate::custom_background::bad_request_json(
            "No file was uploaded",
        ));
    };
    if raw.is_empty() {
        return Ok(crate::custom_background::bad_request_json(
            "Uploaded file is empty",
        ));
    }
    let data_dir = state.inner.config.data_dir.clone();
    let active = {
        let settings = state.inner.settings.read().await.clone();
        crate::custom_background::active_uploaded_filename(&settings)
    };
    let stored = tokio::task::spawn_blocking(move || {
        validate_and_store_uploaded_background(&data_dir, &raw, active.as_deref())
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?;
    match stored {
        Ok(stored) => Ok(Json(json!({
            "filename": stored.filename,
            "size_bytes": stored.size_bytes
        }))
        .into_response()),
        Err(detail) => Ok(crate::custom_background::bad_request_json(&detail)),
    }
}

async fn health(State(state): State<AppState>) -> Response {
    match &state.inner.pool {
        Some(pool) if sqlx::query("SELECT 1").fetch_one(pool).await.is_err() => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "database unavailable",
        )
            .into_response(),
        None => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "database not configured",
        )
            .into_response(),
        Some(_) => (axum::http::StatusCode::OK, "ok").into_response(),
    }
}
