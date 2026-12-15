use crate::auth::{admin_mode_cookie, session_cookie};
use crate::demo::{self, DemoLibrary};
use crate::error::{AppError, AppResult};
use crate::media::{resolve_media_path, serve_file};
use crate::models::{ListResponse, MediaResponse};
use crate::search;
use crate::settings::Settings;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use minijinja::Value as TemplateValue;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/settings", get(settings_page))
        .route("/login", get(|| async { Redirect::to("/") }))
        .route("/admin", get(admin_page))
        .route("/media/{id}", get(media_page))
        .route("/tags", get(tags_page))
        .route("/albums", get(albums_page))
        .layer(middleware::from_fn(demo_cookies))
}

pub fn api_router() -> Router<AppState> {
    Router::new()
        .route(
            "/tags/batch-resolve-combined",
            post(crate::routes::compat::batch_resolve_combined_route),
        )
        .route("/instance-info", get(instance_info))
        .route("/health", get(health))
        .route("/media", get(list_media))
        .route("/media/", get(list_media))
        .route("/media/batch", post(batch_media))
        .route(
            "/media/batch-metadata",
            post(crate::routes::compat::batch_metadata_route),
        )
        .route("/media/{id}", get(get_media))
        .route("/media/{id}/file", get(media_file))
        .route("/media/{id}/thumbnail", get(media_thumbnail))
        .route("/media/{id}/metadata", get(media_metadata))
        .route("/media/{id}/adjacent", get(adjacent_media))
        .route("/media/{id}/albums", get(media_albums))
        .route("/media/{id}/related", get(related_media))
        .route(
            "/media/{id}/update-from-source",
            patch(crate::routes::media::update_from_source),
        )
        .nest("/media/url-import", crate::routes::url_import::router())
        .route("/search", get(search_media))
        .route("/search/random", get(random_media))
        .route("/search/syntax-guide", get(syntax_guide))
        .route(
            "/search/qualifier-autocomplete",
            get(qualifier_autocomplete),
        )
        .route("/tags", get(empty_array))
        .route("/tags/", get(empty_array))
        .route("/tags/list", get(empty_tag_page))
        .route("/tags/list/", get(empty_tag_page))
        .route("/tags/autocomplete", get(empty_array))
        .route("/tags/suggested", get(empty_suggested))
        .route("/tags/search-related", get(empty_array))
        .route("/tag-implications/", get(empty_array))
        .route("/albums", get(empty_album_page))
        .route("/albums/", get(empty_album_page))
        .route("/albums/tree", get(empty_album_tree))
        .route("/albums/stats", get(album_stats))
        .route("/albums/autocomplete", get(empty_array))
        .route(
            "/admin/first-run",
            get(|| async { Json(json!({ "first_run": false })) }),
        )
        .route("/admin/settings", get(get_settings).patch(update_settings))
        .route(
            "/custom-background/file",
            get(crate::routes::system::public_custom_background_file),
        )
        .route(
            "/admin/custom-background/upload",
            post(crate::routes::system::upload_custom_background),
        )
        .route(
            "/admin/custom-background/file",
            get(crate::routes::system::admin_custom_background_file),
        )
        .route("/admin/themes", get(themes))
        .route("/admin/languages", get(languages))
        .route("/admin/translations", get(translations))
        .route("/admin/keybindings", get(keybindings))
        .route("/admin/stats", get(stats))
        .route("/admin/media-stats", get(media_stats))
        .route("/admin/tag-stats", get(tag_stats))
        .route("/admin/maintenance/status", get(maintenance_status))
        .route(
            "/admin/maintenance/status/{job_name}",
            get(maintenance_job_status),
        )
        .route(
            "/admin/generate-missing-thumbnails",
            post(generate_missing_thumbnails),
        )
        .route(
            "/admin/regenerate-all-thumbnails",
            post(regenerate_all_thumbnails),
        )
        .route("/admin/scan-media", post(scan_media))
        .route("/admin/near-duplicates", get(near_duplicates))
        .route("/admin/api-keys", get(empty_api_keys))
        .route("/admin/builtin-themes", get(builtin_themes))
        .route("/admin/custom-themes", get(empty_custom_themes))
        .route("/admin/test-redis", post(unsupported))
        .route("/admin/test-shared-tag-db", post(unsupported))
        .route("/admin/shared-tags/status", get(shared_tags_status))
        .route("/admin/shared-tags/sync", post(unsupported))
        .route("/booru-config/", get(empty_array))
        .route("/booru-config/test-proxy", post(unsupported))
        .route("/system/update/check", get(update_check))
        .route("/changelog", get(changelog))
        .route("/acknowledgements", get(acknowledgements))
        .route("/shared/{uuid}", get(not_found))
        .layer(middleware::from_fn(demo_cookies))
}

async fn demo_cookies(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    let cookies = [
        session_cookie("local-gallery-demo", false),
        admin_mode_cookie(true, false),
    ];
    for cookie in cookies {
        response
            .headers_mut()
            .append(header::SET_COOKIE, cookie.parse().unwrap());
    }
    response
}

fn library(state: &AppState) -> AppResult<&DemoLibrary> {
    state
        .inner
        .demo
        .as_ref()
        .ok_or_else(|| AppError::Internal("Local gallery is not initialized".into()))
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    page: Option<i64>,
    limit: Option<i64>,
    q: Option<String>,
    sort: Option<String>,
    order: Option<String>,
    #[serde(rename = "rating")]
    _rating: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileQuery {
    chunked: Option<bool>,
}

async fn list_media(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let response = filtered_media(&state, &query).await?;
    Ok(Json(serde_json::to_value(response)?))
}

async fn search_media(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let response = filtered_media(&state, &query).await?;
    let mut value = serde_json::to_value(response)?;
    value["query"] = json!(query.q.unwrap_or_default());
    Ok(Json(value))
}

async fn filtered_media(
    state: &AppState,
    query: &ListQuery,
) -> AppResult<ListResponse<MediaResponse>> {
    let settings = state.inner.settings.read().await.clone();
    let page = query.page.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(settings.items_per_page).clamp(1, 500);
    let parsed = search::parse(query.q.as_deref().unwrap_or(""));
    let mut items = library(state)?.items().await;
    if let Some(id) = parsed.id {
        items.retain(|item| item.media.id == id);
    } else {
        for tag in &parsed.include_tags {
            let needle = tag.trim_matches('*').trim_matches('?').to_lowercase();
            items.retain(|item| item.media.filename.to_lowercase().contains(&needle));
        }
        for tag in &parsed.exclude_tags {
            let needle = tag.trim_matches('*').trim_matches('?').to_lowercase();
            items.retain(|item| !item.media.filename.to_lowercase().contains(&needle));
        }
    }
    let sort = query.sort.as_deref().unwrap_or(&settings.default_sort);
    let order = query.order.as_deref().unwrap_or(&settings.default_order);
    match sort {
        "filename" => items.sort_by(|a, b| a.media.filename.cmp(&b.media.filename)),
        "file_size" => items.sort_by_key(|item| item.media.file_size),
        "custom_date" | "uploaded_at" => items.sort_by_key(|item| item.media.uploaded_at),
        "random" => {
            use std::hash::BuildHasher;
            items.sort_by_cached_key(|item| {
                std::collections::hash_map::RandomState::new().hash_one(item.media.id)
            });
        }
        _ => items.sort_by_key(|item| item.media.id),
    }
    if order != "asc" && sort != "random" {
        items.reverse();
    }
    let total = items.len() as i64;
    let offset = ((page - 1) * limit).max(0) as usize;
    let page_items = items
        .into_iter()
        .skip(offset)
        .take(limit as usize)
        .map(|item| item.response())
        .collect();
    let pages = ((total + limit - 1) / limit).max(1);
    Ok(ListResponse {
        items: page_items,
        total,
        unfiltered_total: total,
        page,
        pages,
    })
}

async fn get_media(State(state): State<AppState>, Path(id): Path<i64>) -> AppResult<Json<Value>> {
    let item = library(&state)?.get(id).await.ok_or(AppError::NotFound)?;
    Ok(Json(json!({
        "id": item.media.id,
        "filename": item.media.filename,
        "path": item.media.path,
        "transcoded_path": item.media.transcoded_path,
        "thumbnail_path": item.media.thumbnail_path,
        "hash": item.media.hash,
        "file_type": item.media.file_type,
        "mime_type": item.media.mime_type,
        "file_size": item.media.file_size,
        "width": item.media.width,
        "height": item.media.height,
        "duration": null,
        "rating": "safe",
        "uploaded_at": item.media.uploaded_at,
        "custom_date": item.media.custom_date,
        "is_shared": false,
        "share_uuid": null,
        "share_language": null,
        "source": null,
        "description": null,
        "parent_id": null,
        "parent_sort_position": null,
        "has_children": false,
        "tags": [],
        "description_html": null,
        "hierarchy": [],
        "share_ai_metadata": false
    })))
}

async fn media_file(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<FileQuery>,
) -> AppResult<Response> {
    let item = library(&state)?.get(id).await.ok_or(AppError::NotFound)?;
    let path = if query.chunked.unwrap_or(false) {
        match item.media.transcoded_path.as_deref() {
            Some(relative) => resolve_media_path(&state, relative)?,
            None => item.source_path.clone(),
        }
    } else {
        item.source_path.clone()
    };
    Ok(serve_file(path).await)
}

async fn media_thumbnail(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let item = library(&state)?.get(id).await.ok_or(AppError::NotFound)?;
    let relative = item
        .media
        .thumbnail_path
        .as_deref()
        .ok_or(AppError::NotFound)?;
    let path = resolve_media_path(&state, relative)?;
    Ok(serve_file(path).await)
}

async fn media_metadata(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let item = library(&state)?.get(id).await.ok_or(AppError::NotFound)?;
    Ok(Json(json!({
        "file_size": item.media.file_size,
        "file_type": item.media.file_type,
        "mime_type": item.media.mime_type,
        "width": item.media.width,
        "height": item.media.height,
        "duration": item.media.duration
    })))
}

async fn adjacent_media(State(state): State<AppState>, Path(id): Path<i64>) -> Json<Value> {
    let items = match library(&state) {
        Ok(library) => library.items().await,
        Err(_) => Vec::new(),
    };
    let position = items.iter().position(|item| item.media.id == id);
    let prev = position
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| items.get(index));
    let next = position.and_then(|index| items.get(index + 1));
    Json(json!({
        "prev_id": prev.map(|item| item.media.id),
        "prev_hash": prev.map(|item| item.media.hash.clone()),
        "prev_rating": prev.map(|_| "safe"),
        "next_id": next.map(|item| item.media.id),
        "next_hash": next.map(|item| item.media.hash.clone()),
        "next_rating": next.map(|_| "safe")
    }))
}

async fn media_albums() -> Json<Value> {
    Json(json!({ "albums": [] }))
}

async fn related_media() -> Json<Value> {
    Json(json!({ "items": [], "status": "ready" }))
}

async fn random_media(
    State(state): State<AppState>,
    Query(_query): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let items = library(&state)?.items().await;
    let item = if items.is_empty() {
        None
    } else {
        let index = (uuid::Uuid::new_v4().as_u128() % items.len() as u128) as usize;
        Some(items[index].media.id)
    };
    Ok(Json(json!({ "id": item })))
}

#[derive(Debug, Deserialize)]
struct BatchRequest {
    ids: Vec<i64>,
}

async fn batch_media(
    State(state): State<AppState>,
    Json(payload): Json<BatchRequest>,
) -> AppResult<Json<Value>> {
    let mut items = Vec::new();
    for id in payload.ids {
        if let Some(item) = library(&state)?.get(id).await {
            items.push(item.response());
        }
    }
    Ok(Json(json!({ "items": items })))
}

async fn instance_info(State(state): State<AppState>) -> Json<Value> {
    let settings = state.inner.settings.read().await.clone();
    Json(json!({
        "app_name": settings.app_name,
        "app_version": env!("CARGO_PKG_VERSION"),
        "auth_required": false,
        "access_level": "admin",
        "theme": {
            "id": settings.theme,
            "css_path": format!("/static/css/themes/{}.css", settings.theme),
            "name": settings.theme,
            "is_dark": !settings.theme.contains("light"),
            "is_custom": false
        },
        "language": { "id": settings.language, "name": "English", "native_name": "English" },
        "keybindings": settings.extra.get("keybindings").cloned().unwrap_or_else(|| json!({ "bindings": {} })),
        "supported_formats": {
            ".jpg": {"category":"image","mime_type":"image/jpeg","aliases":[".jpeg"]},
            ".png": {"category":"image","mime_type":"image/png","aliases":[]},
            ".webp": {"category":"image","mime_type":"image/webp","aliases":[]},
            ".gif": {"category":"image","mime_type":"image/gif","aliases":[]},
            ".jxl": {"category":"image","mime_type":"image/jxl","aliases":[]}
        }
    }))
}

async fn get_settings(State(state): State<AppState>) -> Json<Value> {
    Json(serde_json::to_value(state.inner.settings.read().await.clone()).unwrap_or(Value::Null))
}

async fn update_settings(
    State(state): State<AppState>,
    Json(patch): Json<Value>,
) -> AppResult<Json<Value>> {
    let background_updated = patch.get("custom_background").is_some();
    let mut value = serde_json::to_value(state.inner.settings.read().await.clone())?;
    if let (Some(current), Some(updates)) = (value.as_object_mut(), patch.as_object()) {
        for (key, value) in updates {
            current.insert(key.clone(), value.clone());
        }
    }
    let mut settings: Settings = serde_json::from_value(value)?;
    crate::custom_background::finalize_settings_update(
        &state.inner.config.data_dir,
        &mut settings,
        background_updated,
    )?;
    demo::save_settings(&state.inner.config.data_dir, &settings)?;
    *state.inner.settings.write().await = settings.clone();
    Ok(Json(serde_json::to_value(settings)?))
}

async fn themes(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let settings = state.inner.settings.read().await.clone();
    let dir = state.inner.config.frontend_dir.join("static/css/themes");
    let mut items = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("css") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("theme")
                .to_owned();
            let is_dark = !id.contains("light");
            items.push(json!({
                "id": id,
                "name": id.replace('_', " "),
                "css_path": format!("/static/css/themes/{id}.css"),
                "is_dark": is_dark,
                "primary_color": "#3b82f6",
                "background_color": if is_dark { "#0f172a" } else { "#ffffff" },
                "is_custom": false
            }));
        }
    }
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(Json(
        json!({ "themes": items, "current_theme": settings.theme }),
    ))
}

async fn languages(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let settings = state.inner.settings.read().await.clone();
    let dir = state.inner.config.frontend_dir.join("static/locales");
    let mut items = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("en")
                .to_owned();
            let value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            let meta = &value["_meta"];
            items.push(json!({
                "id": id,
                "name": meta["language_name"].as_str().unwrap_or("English"),
                "native_name": meta["native_name"].as_str().unwrap_or("English")
            }));
        }
    }
    Ok(Json(
        json!({ "languages": items, "current_language": settings.language }),
    ))
}

fn valid_language(language: &str) -> bool {
    !language.is_empty()
        && language.len() <= 16
        && language
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

async fn translations(
    State(state): State<AppState>,
    Query(query): Query<LanguageQuery>,
) -> AppResult<Json<Value>> {
    let settings = state.inner.settings.read().await.clone();
    let language = query.lang.unwrap_or(settings.language);
    if !valid_language(&language) {
        return Err(AppError::BadRequest("Invalid language".into()));
    }
    let locales = state
        .inner
        .config
        .frontend_dir
        .join("static/locales")
        .canonicalize()
        .map_err(|_| AppError::NotFound)?;
    let path = locales
        .join(format!("{language}.json"))
        .canonicalize()
        .map_err(|_| AppError::NotFound)?;
    if !path.starts_with(&locales) {
        return Err(AppError::BadRequest("Invalid language".into()));
    }
    Ok(Json(serde_json::from_slice(&std::fs::read(path)?)?))
}

#[derive(Debug, Deserialize)]
struct LanguageQuery {
    lang: Option<String>,
}

async fn keybindings() -> Json<Value> {
    Json(json!({ "actions": [], "bindings": {} }))
}

async fn stats(State(state): State<AppState>) -> Json<Value> {
    let count = match library(&state) {
        Ok(library) => library.items().await.len(),
        Err(_) => 0,
    };
    Json(json!({
        "media_count": count,
        "tag_count": 0,
        "album_count": 0,
        "total_size": 0,
        "database_size": 0,
        "cache_size": 0
    }))
}

async fn media_stats(State(state): State<AppState>) -> Json<Value> {
    let count = match library(&state) {
        Ok(library) => library.items().await.len(),
        Err(_) => 0,
    };
    Json(json!({ "total_media": count, "total_size": 0, "images": count, "videos": 0, "gifs": 0 }))
}

async fn tag_stats() -> Json<Value> {
    Json(json!({ "total_tags": 0, "categories": {} }))
}

async fn album_stats() -> Json<Value> {
    Json(json!({ "total_albums": 0, "root_albums": 0, "total_media_in_albums": 0 }))
}

async fn maintenance_status(State(state): State<AppState>) -> Json<Value> {
    let jobs = state.inner.demo_jobs.all();
    let running = jobs.values().any(|status| status.running);
    Json(json!({ "running": running, "jobs": jobs }))
}

async fn maintenance_job_status(
    State(state): State<AppState>,
    Path(job_name): Path<String>,
) -> AppResult<Json<Value>> {
    let status = state
        .inner
        .demo_jobs
        .get(&job_name)
        .ok_or(AppError::NotFound)?;
    Ok(Json(serde_json::to_value(status)?))
}

async fn generate_missing_thumbnails(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let result = library(&state)?
        .regenerate_thumbnails(false, &state.inner.demo_jobs)
        .await?;
    Ok(Json(json!({ "status": "completed", "result": result })))
}

async fn regenerate_all_thumbnails(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let result = library(&state)?
        .regenerate_thumbnails(true, &state.inner.demo_jobs)
        .await?;
    Ok(Json(json!({ "status": "completed", "result": result })))
}

async fn scan_media(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let count = library(&state)?.rescan().await?;
    Ok(Json(json!({
        "message": format!("Found {count} media files in media/original"),
        "count": count,
        "new_files": 0,
        "files": [],
        "local_gallery": true
    })))
}

async fn near_duplicates() -> Json<Value> {
    Json(json!({ "enabled": false, "items": {}, "count": 0 }))
}

async fn empty_api_keys() -> Json<Value> {
    Json(json!([]))
}

async fn builtin_themes() -> Json<Value> {
    Json(json!({ "themes": [] }))
}

async fn empty_custom_themes() -> Json<Value> {
    Json(json!({ "themes": [] }))
}

async fn unsupported() -> Json<Value> {
    Json(
        json!({ "success": false, "message": "Not available in local gallery mode", "error": "database-free mode" }),
    )
}

async fn shared_tags_status() -> Json<Value> {
    Json(json!({ "enabled": false, "connected": false }))
}

async fn update_check() -> Json<Value> {
    Json(
        json!({ "update_available": false, "current_version": env!("CARGO_PKG_VERSION"), "latest_version": env!("CARGO_PKG_VERSION") }),
    )
}

async fn changelog() -> Json<Value> {
    Json(json!({ "version": env!("CARGO_PKG_VERSION"), "changelog": "Local gallery mode" }))
}

async fn acknowledgements() -> Json<Value> {
    Json(
        json!({ "message": "Blombooru Rust port retains the upstream MIT license and third-party notices." }),
    )
}

async fn health(State(state): State<AppState>) -> Response {
    if library(&state).is_ok() {
        (StatusCode::OK, "ok").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "gallery unavailable").into_response()
    }
}

async fn empty_array() -> Json<Value> {
    Json(json!([]))
}

async fn empty_tag_page() -> Json<Value> {
    Json(
        json!({ "items": [], "total": 0, "unfiltered_total": 0, "page": 1, "limit": 50, "pages": 1 }),
    )
}

async fn empty_album_page(Query(query): Query<ListQuery>) -> Json<Value> {
    Json(json!({
        "items": [], "total": 0, "unfiltered_total": 0,
        "page": query.page.unwrap_or(1), "limit": query.limit.unwrap_or(50), "pages": 1
    }))
}

async fn empty_album_tree() -> Json<Value> {
    Json(json!({ "items": [] }))
}

async fn empty_suggested() -> Json<Value> {
    Json(json!({ "items": [], "status": "ready" }))
}

async fn syntax_guide() -> Json<Value> {
    Json(
        json!({ "html": "<p>Local gallery search matches image filenames. Prefix a term with <code>-</code> to exclude it.</p>", "lang": "en" }),
    )
}

async fn qualifier_autocomplete(Query(query): Query<QualifierQuery>) -> Json<Value> {
    let values = match query.qualifier.as_deref().unwrap_or("") {
        "sort" | "order" => vec![
            json!({"value":"uploaded_at","label":"Upload date"}),
            json!({"value":"filename","label":"Filename"}),
            json!({"value":"file_size","label":"File size"}),
            json!({"value":"asc","label":"Ascending"}),
            json!({"value":"desc","label":"Descending"}),
        ],
        _ => vec![],
    };
    Json(json!(values))
}

#[derive(Debug, Deserialize)]
struct QualifierQuery {
    qualifier: Option<String>,
}

async fn not_found() -> AppError {
    AppError::NotFound
}

async fn index(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> AppResult<Response> {
    render_page(
        &state,
        "index.html",
        crate::template::page_context(),
        &headers,
        &uri,
    )
    .await
}

async fn settings_page() -> Response {
    Redirect::to("/admin?tab=system").into_response()
}

async fn admin_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    render_page(
        &state,
        "admin.html",
        crate::template::page_context(),
        &headers,
        &uri,
    )
    .await
}

async fn media_page(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    let item = library(&state)?.get(id).await.ok_or(AppError::NotFound)?;
    let mut context = crate::template::page_context();
    context.insert("media_id".into(), TemplateValue::from(id));
    context.insert(
        "media".into(),
        TemplateValue::from(minijinja::value::Serde(serde_json::to_value(item.media)?)),
    );
    context.insert("external_share_url".into(), TemplateValue::from(""));
    render_page(&state, "media.html", context, &headers, &uri).await
}

async fn tags_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    render_page(
        &state,
        "tags_gallery.html",
        crate::template::page_context(),
        &headers,
        &uri,
    )
    .await
}

async fn albums_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    render_page(
        &state,
        "albums.html",
        crate::template::page_context(),
        &headers,
        &uri,
    )
    .await
}

async fn render_page(
    state: &AppState,
    template: &str,
    mut context: BTreeMap<String, TemplateValue>,
    headers: &HeaderMap,
    uri: &Uri,
) -> AppResult<Response> {
    let query = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .find(|(key, _)| key == "q")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    context.insert("search_query".into(), TemplateValue::from(query));
    let path = uri.path();
    context.insert(
        "is_tags_page".into(),
        TemplateValue::from(path.starts_with("/tags")),
    );
    context.insert(
        "is_albums_page".into(),
        TemplateValue::from(path.starts_with("/album")),
    );
    context.insert(
        "is_admin_page".into(),
        TemplateValue::from(path.starts_with("/admin")),
    );
    context.insert("is_login_page".into(), TemplateValue::from(false));
    Ok(
        crate::template::render(state, template, context, headers, uri)
            .await?
            .into_response(),
    )
}
