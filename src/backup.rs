//! Full-backup export (media + tags + albums + implications + themes + settings).
//!
//! The HTTP handlers in `routes::compat` dispatch the `/admin/backup/*` GET
//! endpoints here. Exports mirror the upstream Python backup format so the
//! existing `/api/admin/import/full` importer can consume them.

use axum::body::Body;
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Local, Utc};
use serde_json::{json, Map, Value};
use sha2::Digest;
use sqlx::PgPool;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio_util::io::ReaderStream;
use uuid::Uuid;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::CompressionMethod;

use crate::error::{AppError, AppResult};
use crate::settings::Settings;
use crate::state::AppState;

/// Archives are staged here so large libraries never need to be buffered in
/// memory. Stale staging files are cleaned up on every archive request.
const BACKUP_DIR: &str = "backups";
const STALE_ARCHIVE_AGE: Duration = Duration::from_secs(60 * 60);

// ---------------------------------------------------------------------------
// Pure helpers (also used by the unit tests at the bottom of this module)
// ---------------------------------------------------------------------------

/// Category numbering used by the Python CSV export and importer. There is
/// deliberately no category `2`.
pub fn category_id(category: &str) -> i32 {
    match category.trim() {
        "artist" => 1,
        "copyright" => 3,
        "character" => 4,
        "meta" => 5,
        _ => 0,
    }
}

/// RFC4180 field escaping with a `\n` record separator (Python's
/// `csv.writer(..., lineterminator="\n")`).
pub fn csv_field(value: &str) -> String {
    if value
        .bytes()
        .any(|byte| matches!(byte, b',' | b'"' | b'\r' | b'\n'))
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

/// One `name,category_id,post_count,aliases` row including its newline.
pub fn tags_csv_row(name: &str, category: &str, post_count: i32, aliases: &[String]) -> String {
    format!(
        "{},{},{},{}\n",
        csv_field(name),
        category_id(category),
        post_count,
        csv_field(&aliases.join(","))
    )
}

/// Mirror the upstream `archive_path` calculation: paths relative to the media
/// root are prefixed with `media/`, and anything unrecognised falls back to the
/// bare filename.
pub fn archive_path_for_media(path: &str, filename: &str) -> String {
    let normalized = path.replace('\\', "/");
    let relative = if let Some(rest) = normalized.strip_prefix("media/original/") {
        format!("original/{rest}")
    } else if let Some(rest) = normalized.strip_prefix("media/") {
        rest.to_owned()
    } else if normalized.starts_with("original/") {
        normalized
    } else if normalized.is_empty() {
        filename.to_owned()
    } else {
        normalized
    };
    format!("media/{relative}")
}

/// ZIP entry name for a file under `media_dir`, or `None` for hidden/temp files
/// and paths outside the media directory.
pub fn media_zip_entry_path(file: &Path, media_dir: &Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    if name.starts_with('.') || name.ends_with(".tmp") {
        return None;
    }
    let relative = file.strip_prefix(media_dir).ok()?;
    let relative = relative.to_string_lossy().replace('\\', "/");
    if relative.is_empty() {
        return None;
    }
    Some(format!("media/{relative}"))
}

/// Resolve the IDs/names stored in `media_tags.implied_by` to tag names. The
/// upstream exporter emits an object `implied_tag -> [[trigger names], ...]`;
/// older rows may contain a plain list of groups instead.
pub fn resolve_implied_groups(
    raw: &Value,
    media_names: &HashMap<i64, String>,
    all_names: &HashMap<i64, String>,
) -> Vec<Vec<String>> {
    fn name_from(
        item: &Value,
        media: &HashMap<i64, String>,
        all: &HashMap<i64, String>,
    ) -> Option<String> {
        match item {
            Value::Number(number) => number
                .as_i64()
                .and_then(|id| media.get(&id).or_else(|| all.get(&id)))
                .cloned(),
            Value::String(text) => {
                let text = text.trim();
                if text.is_empty() {
                    None
                } else if let Ok(id) = text.parse::<i64>() {
                    media.get(&id).or_else(|| all.get(&id)).cloned()
                } else {
                    Some(text.to_lowercase())
                }
            }
            _ => None,
        }
    }

    fn group_names(
        items: &[Value],
        media: &HashMap<i64, String>,
        all: &HashMap<i64, String>,
    ) -> Vec<String> {
        let mut names = Vec::new();
        for item in items {
            if let Some(name) = name_from(item, media, all) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names.sort();
        names
    }

    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut push = |items: &[Value]| {
        let names = group_names(items, media_names, all_names);
        if !names.is_empty() && !groups.contains(&names) {
            groups.push(names);
        }
    };

    match raw {
        Value::Array(items) => {
            for item in items {
                if let Value::Array(names) = item {
                    push(names);
                }
            }
        }
        Value::Object(entries) => {
            for value in entries.values() {
                if let Value::Array(items) = value {
                    if items.iter().any(|item| item.is_array()) {
                        for item in items {
                            if let Value::Array(names) = item {
                                push(names);
                            }
                        }
                    } else {
                        push(items);
                    }
                }
            }
        }
        _ => {}
    }
    groups
}

/// Settings are serialized as-is, minus secrets and connection settings that
/// must not leak into a portable backup.
pub fn settings_without_secrets(settings: &Settings) -> AppResult<Value> {
    let mut value = serde_json::to_value(settings)?;
    if let Some(object) = value.as_object_mut() {
        for key in [
            "secret_key",
            "database",
            "redis",
            "shared_tags",
            "first_run",
        ] {
            object.remove(key);
        }
        if let Some(configs) = object
            .get_mut("booru_configs")
            .and_then(Value::as_array_mut)
        {
            for item in configs {
                if let Some(entry) = item.as_object_mut() {
                    entry.remove("api_key");
                }
            }
        }
        // Never leak the external AI tagger API key into portable backups.
        if let Some(external) = object
            .get_mut("wd_tagger")
            .and_then(Value::as_object_mut)
            .and_then(|tagger| tagger.get_mut("external"))
            .and_then(Value::as_object_mut)
        {
            external.insert("api_key".into(), json!(""));
        }
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// ZIP writing helpers
// ---------------------------------------------------------------------------

fn zip_error(error: zip::result::ZipError) -> AppError {
    AppError::Internal(format!("Backup ZIP error: {error}"))
}

fn stored_options() -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(true)
}

fn add_bytes<W: Write + Seek>(zip: &mut ZipWriter<W>, name: &str, bytes: &[u8]) -> AppResult<()> {
    zip.start_file(name, stored_options()).map_err(zip_error)?;
    zip.write_all(bytes)?;
    Ok(())
}

fn add_file<W: Write + Seek>(zip: &mut ZipWriter<W>, name: &str, path: &Path) -> AppResult<()> {
    let mut source = File::open(path)?;
    zip.start_file(name, stored_options()).map_err(zip_error)?;
    std::io::copy(&mut source, zip)?;
    Ok(())
}

fn file_entries(dir: &Path, css_only: bool) -> Vec<(String, PathBuf)> {
    let mut entries = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return entries;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if name.starts_with('.') || name.ends_with(".tmp") {
            continue;
        }
        if css_only && path.extension().and_then(|value| value.to_str()) != Some("css") {
            continue;
        }
        entries.push((format!("custom_themes/{name}"), path));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn media_entries(media_dir: &Path) -> Vec<(String, PathBuf)> {
    let original = media_dir.join("original");
    let mut entries = Vec::new();
    for entry in walkdir::WalkDir::new(&original)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with('.'))
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(name) = media_zip_entry_path(entry.path(), media_dir) {
            entries.push((name, entry.path().to_path_buf()));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn prepare_backup_dir(dir: &Path) -> AppResult<()> {
    std::fs::create_dir_all(dir)?;
    let cutoff = SystemTime::now() - STALE_ARCHIVE_AGE;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .is_some_and(|modified| modified < cutoff);
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

fn staging_path(dir: &Path, prefix: &str, extension: &str) -> PathBuf {
    dir.join(format!(
        "{prefix}-{}-{}.{extension}",
        timestamp(),
        Uuid::new_v4().simple()
    ))
}

fn write_full_zip(
    path: &Path,
    data_dir: &Path,
    media_dir: &Path,
    backup_json: Vec<u8>,
    tags_csv: Vec<u8>,
    background_file: Option<(String, PathBuf)>,
) -> AppResult<()> {
    let mut zip = ZipWriter::new(File::create(path)?);
    add_bytes(&mut zip, "backup.json", &backup_json)?;
    add_bytes(&mut zip, "tags.csv", &tags_csv)?;
    for (name, source) in file_entries(&data_dir.join("custom_themes"), true) {
        add_file(&mut zip, &name, &source)?;
    }
    if let Some((name, source)) = background_file {
        add_file(&mut zip, &format!("custom_backgrounds/{name}"), &source)?;
    }
    for (name, source) in media_entries(media_dir) {
        add_file(&mut zip, &name, &source)?;
    }
    zip.finish().map_err(zip_error)?;
    Ok(())
}

/// Active standalone uploaded wallpaper as `(filename, canonical path)`.
fn active_background_file(data_dir: &Path, settings: &Settings) -> Option<(String, PathBuf)> {
    let filename = crate::custom_background::active_uploaded_filename(settings)?;
    let path = crate::custom_background::get_background_file_path(data_dir, &filename)?;
    Some((filename, path))
}

/// Attach export metadata (`uploaded_sha256` / `uploaded_archive_path` or
/// `media_hash`) to the settings copy embedded in a backup.
async fn backup_settings(state: &AppState) -> AppResult<Value> {
    let settings = settings_without_secrets(&*state.inner.settings.read().await)?;
    let mut settings = settings;
    let data_dir = &state.inner.config.data_dir;
    let Some(raw_bg) = settings.get("custom_background").cloned() else {
        return Ok(settings);
    };
    let mut bg = crate::custom_background::sanitize_custom_background(&raw_bg);
    let uploaded = bg
        .get("uploaded_filename")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(filename) = uploaded {
        if let Some(path) = crate::custom_background::get_background_file_path(data_dir, &filename)
        {
            let bytes = tokio::fs::read(&path).await?;
            let digest = hex::encode(sha2::Sha256::digest(&bytes));
            bg["uploaded_sha256"] = json!(digest);
            bg["uploaded_archive_path"] = json!(format!("custom_backgrounds/{filename}"));
            bg["media_id"] = Value::Null;
        } else {
            bg["uploaded_filename"] = Value::Null;
            if bg.get("media_id").and_then(Value::as_i64).is_none() {
                bg["enabled"] = json!(false);
            }
        }
    } else if let Some(media_id) = bg.get("media_id").and_then(Value::as_i64) {
        if let Some(media) = crate::db::find_media(state.pool()?, media_id).await? {
            bg["media_hash"] = json!(media.hash);
        }
    }
    settings["custom_background"] = bg;
    Ok(settings)
}

fn write_media_zip(path: &Path, media_dir: &Path) -> AppResult<()> {
    let mut zip = ZipWriter::new(File::create(path)?);
    for (name, source) in media_entries(media_dir) {
        add_file(&mut zip, &name, &source)?;
    }
    zip.finish().map_err(zip_error)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Database snapshot
// ---------------------------------------------------------------------------

fn require_pool(state: &AppState) -> AppResult<&PgPool> {
    state
        .inner
        .pool
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("Backup export requires database-backed mode".into()))
}

fn names(value: &str) -> Vec<String> {
    serde_json::from_str::<Value>(value)
        .ok()
        .and_then(|parsed| {
            parsed.as_array().map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn timestamp() -> String {
    Local::now().format("%Y%m%d%H%M%S").to_string()
}

fn attachment(content_type: &'static str, filename: &str, body: Body) -> Response {
    let disposition = format!("attachment; filename=\"{filename}\"");
    let mut response = (axum::http::StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    response.headers_mut().insert(
        axum::http::header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition)
            .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"backup\"")),
    );
    response
}

async fn streamed_file(
    path: &Path,
    content_type: &'static str,
    filename: String,
) -> AppResult<Response> {
    let file = tokio::fs::File::open(path).await?;
    Ok(attachment(
        content_type,
        &filename,
        Body::from_stream(ReaderStream::new(file)),
    ))
}

/// `name,category_id,post_count,aliases` for every tag, without a header.
async fn tags_csv(state: &AppState) -> AppResult<Vec<u8>> {
    let pool = require_pool(state)?;
    let aliases = sqlx::query_as::<_, (i64, String)>(
        "SELECT target_tag_id, alias_name FROM tag_aliases ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let mut by_tag: HashMap<i64, Vec<String>> = HashMap::new();
    for (tag_id, alias) in aliases {
        by_tag.entry(tag_id).or_default().push(alias);
    }

    let tags = sqlx::query_as::<_, (i64, String, String, i32)>(
        "SELECT id, name, category::text, post_count FROM tags ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let empty = Vec::new();
    let mut csv = String::new();
    for (id, name, category, post_count) in tags {
        csv.push_str(&tags_csv_row(
            &name,
            &category,
            post_count,
            by_tag.get(&id).unwrap_or(&empty),
        ));
    }
    Ok(csv.into_bytes())
}

async fn media_snapshot(state: &AppState) -> AppResult<Vec<Value>> {
    let pool = require_pool(state)?;

    #[derive(sqlx::FromRow)]
    struct MediaRow {
        id: i64,
        filename: String,
        hash: String,
        phash: Option<String>,
        file_type: String,
        mime_type: String,
        file_size: i64,
        width: Option<i32>,
        height: Option<i32>,
        duration: Option<f64>,
        rating: String,
        source: Option<String>,
        description: Option<String>,
        uploaded_at: DateTime<Utc>,
        custom_date: Option<DateTime<Utc>>,
        is_shared: bool,
        share_uuid: Option<Uuid>,
        share_ai_metadata: bool,
        share_language: Option<String>,
        transcoded_path: Option<String>,
        path: String,
        parent_hash: Option<String>,
        parent_sort_position: Option<i32>,
    }

    let rows = sqlx::query_as::<_, MediaRow>(
        "SELECT m.id, m.filename, m.hash, m.phash, m.file_type::text, m.mime_type, m.file_size, \
         m.width, m.height, m.duration, m.rating::text, m.source, m.description, \
         m.uploaded_at, m.custom_date, m.is_shared, m.share_uuid, m.share_ai_metadata, \
         m.share_language, m.transcoded_path, m.path, \
         (SELECT p.hash FROM media p WHERE p.id = m.parent_id) AS parent_hash, \
         m.parent_sort_position FROM media m ORDER BY m.id",
    )
    .fetch_all(pool)
    .await?;

    let tag_rows = sqlx::query_as::<_, (i64, String)>("SELECT id, name FROM tags ORDER BY id")
        .fetch_all(pool)
        .await?;
    let all_names: HashMap<i64, String> = tag_rows.into_iter().collect();

    #[derive(sqlx::FromRow)]
    struct LinkRow {
        media_id: i64,
        tag_id: i64,
        name: String,
        implied: bool,
        implied_by: Option<String>,
    }
    let links = sqlx::query_as::<_, LinkRow>(
        "SELECT mt.media_id, t.id AS tag_id, t.name, mt.implied, mt.implied_by::text \
         FROM media_tags mt JOIN tags t ON t.id = mt.tag_id ORDER BY mt.media_id, t.name",
    )
    .fetch_all(pool)
    .await?;
    let mut links_by_media: HashMap<i64, Vec<LinkRow>> = HashMap::new();
    for link in links {
        links_by_media.entry(link.media_id).or_default().push(link);
    }

    let mut media = Vec::with_capacity(rows.len());
    for row in rows {
        let links = links_by_media.remove(&row.id).unwrap_or_default();
        let mut local_names = HashMap::new();
        let mut tag_names = Vec::with_capacity(links.len());
        for link in &links {
            local_names.insert(link.tag_id, link.name.clone());
            tag_names.push(link.name.clone());
        }
        let mut implied_tags = Map::new();
        for link in &links {
            if !link.implied {
                continue;
            }
            let raw = link
                .implied_by
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or(Value::Null);
            let groups = resolve_implied_groups(&raw, &local_names, &all_names);
            implied_tags.insert(link.name.clone(), json!(groups));
        }
        let archive = archive_path_for_media(&row.path, &row.filename);
        media.push(json!({
            "filename": row.filename,
            "hash": row.hash,
            "phash": row.phash,
            "file_type": row.file_type,
            "mime_type": row.mime_type,
            "file_size": row.file_size,
            "width": row.width,
            "height": row.height,
            "duration": row.duration,
            "rating": row.rating,
            "source": row.source,
            "description": row.description,
            "description_enlarged": false,
            "uploaded_at": row.uploaded_at,
            "custom_date": row.custom_date.or(Some(row.uploaded_at)),
            "is_shared": row.is_shared,
            "share_uuid": row.share_uuid,
            "share_ai_metadata": row.share_ai_metadata,
            "share_language": row.share_language,
            "transcoded_path": row.transcoded_path,
            "tags": tag_names,
            "implied_tags": implied_tags,
            "archive_path": archive,
            "parent_hash": row.parent_hash,
            "parent_sort_position": row.parent_sort_position,
        }));
    }
    Ok(media)
}

async fn albums_snapshot(state: &AppState) -> AppResult<Vec<Value>> {
    let pool = require_pool(state)?;
    let albums = sqlx::query_as::<
        _,
        (
            i64,
            String,
            Option<i32>,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
            DateTime<Utc>,
            DateTime<Utc>,
        ),
    >(
        "SELECT id, name, sort_position, default_sort, default_order, created_at, updated_at, \
         last_modified FROM albums ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let media = sqlx::query_as::<_, (i64, String, DateTime<Utc>, Option<i32>)>(
        "SELECT am.album_id, m.hash, am.added_at, am.sort_position \
         FROM album_media am JOIN media m ON m.id = am.media_id \
         ORDER BY am.album_id, am.sort_position NULLS LAST, am.added_at",
    )
    .fetch_all(pool)
    .await?;
    let children = sqlx::query_as::<_, (i64, i64, Option<i32>)>(
        "SELECT parent_album_id, child_album_id, sort_position FROM album_hierarchy \
         ORDER BY parent_album_id, sort_position NULLS LAST, child_album_id",
    )
    .fetch_all(pool)
    .await?;

    let mut media_by_album: HashMap<i64, Vec<Value>> = HashMap::new();
    for (album_id, hash, added_at, sort_position) in media {
        media_by_album.entry(album_id).or_default().push(json!({
            "hash": hash,
            "added_at": added_at,
            "sort_position": sort_position,
        }));
    }
    let mut children_by_album: HashMap<i64, Vec<Value>> = HashMap::new();
    for (parent_id, child_id, sort_position) in children {
        children_by_album.entry(parent_id).or_default().push(json!({
            "id": child_id,
            "sort_position": sort_position,
        }));
    }

    Ok(albums
        .into_iter()
        .map(
            |(
                id,
                name,
                sort_position,
                default_sort,
                default_order,
                created_at,
                updated_at,
                last_modified,
            )| {
                let items = media_by_album.remove(&id).unwrap_or_default();
                let child_items = children_by_album.remove(&id).unwrap_or_default();
                json!({
                    "id": id,
                    "name": name,
                    "sort_position": sort_position,
                    "default_sort": default_sort,
                    "default_order": default_order,
                    "created_at": created_at,
                    "updated_at": updated_at,
                    "last_modified": last_modified,
                    "media": items,
                    "media_hashes": items.iter().map(|item| item["hash"].clone()).collect::<Vec<_>>(),
                    "child_ids": child_items.iter().map(|item| item["id"].clone()).collect::<Vec<_>>(),
                    "children": child_items,
                })
            },
        )
        .collect())
}

async fn implications_snapshot(state: &AppState) -> AppResult<Vec<Value>> {
    let pool = require_pool(state)?;
    let rows = sqlx::query_as::<_, (String, String, String, DateTime<Utc>)>(
        "SELECT COALESCE(ti.target_tag_patterns::text, '[]'), \
         COALESCE((SELECT json_agg(t.name) FROM implication_targets x \
                   JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]')::text, \
         COALESCE((SELECT json_agg(t.name) FROM implication_implied x \
                   JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]')::text, \
         ti.created_at FROM tag_implications ti ORDER BY ti.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(patterns, targets, implied, created_at)| {
            json!({
                "target_tags": names(&targets),
                "target_tag_patterns": serde_json::from_str::<Value>(&patterns)
                    .unwrap_or_else(|_| json!([])),
                "implied_tags": names(&implied),
                "created_at": created_at,
            })
        })
        .collect())
}

async fn backup_json(state: &AppState) -> AppResult<Vec<u8>> {
    require_pool(state)?;
    let media = media_snapshot(state).await?;
    let albums = albums_snapshot(state).await?;
    let implications = implications_snapshot(state).await?;
    let themes = crate::custom_themes::list(state)
        .await
        .into_iter()
        .map(|theme| {
            json!({
                "id": theme["id"].clone(),
                "name": theme["name"].clone(),
                "is_dark": theme["is_dark"].clone(),
                "is_active": theme["is_active"].clone(),
                "backup_theme_id": theme["backup_theme_id"].clone(),
            })
        })
        .collect::<Vec<_>>();
    let settings = backup_settings(state).await?;
    let booru_config = state
        .inner
        .settings
        .read()
        .await
        .extra
        .get("booru_configs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let backup = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "schema_version": 1,
        "type": "full_backup",
        "exported_at": Utc::now().to_rfc3339(),
        "media": media,
        "albums": albums,
        "tag_implications": implications,
        "booru_config": booru_config,
        "custom_themes": themes,
        "settings": settings,
    });
    Ok(serde_json::to_vec_pretty(&backup)?)
}

// ---------------------------------------------------------------------------
// HTTP-facing exports
// ---------------------------------------------------------------------------

/// GET /admin/backup/tags
pub async fn tags_backup_response(state: &AppState) -> AppResult<Response> {
    require_pool(state)?;
    let csv = tags_csv(state).await?;
    Ok(attachment(
        "text/csv",
        &format!("blombooru_tags-{}.csv", timestamp()),
        Body::from(csv),
    ))
}

/// GET /admin/backup/media
pub async fn media_backup_response(state: &AppState) -> AppResult<Response> {
    require_pool(state)?;
    let dir = state.inner.config.data_dir.join(BACKUP_DIR);
    prepare_backup_dir(&dir)?;
    let path = staging_path(&dir, "media", "zip");
    let media_dir = state.inner.config.media_dir.clone();
    let target = path.clone();
    tokio::task::spawn_blocking(move || write_media_zip(&target, &media_dir))
        .await
        .map_err(|error| AppError::Internal(error.to_string()))??;
    streamed_file(
        &path,
        "application/zip",
        format!("blombooru_media_backup-{}.zip", timestamp()),
    )
    .await
}

/// GET /admin/backup/full
pub async fn full_backup_response(state: &AppState) -> AppResult<Response> {
    require_pool(state)?;
    let backup_json = backup_json(state).await?;
    let csv = tags_csv(state).await?;
    let dir = state.inner.config.data_dir.join(BACKUP_DIR);
    prepare_backup_dir(&dir)?;
    let path = staging_path(&dir, "full", "zip");
    let data_dir = state.inner.config.data_dir.clone();
    let media_dir = state.inner.config.media_dir.clone();
    let background_file = {
        let settings = state.inner.settings.read().await.clone();
        active_background_file(&data_dir, &settings)
    };
    let target = path.clone();
    tokio::task::spawn_blocking(move || {
        write_full_zip(
            &target,
            &data_dir,
            &media_dir,
            backup_json,
            csv,
            background_file,
        )
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))??;
    streamed_file(
        &path,
        "application/zip",
        format!("blombooru_full_backup-{}.zip", timestamp()),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};
    use zip::ZipArchive;

    #[test]
    fn category_ids_match_the_python_export() {
        assert_eq!(category_id("general"), 0);
        assert_eq!(category_id("artist"), 1);
        assert_eq!(category_id("copyright"), 3);
        assert_eq!(category_id("character"), 4);
        assert_eq!(category_id("meta"), 5);
        assert_eq!(category_id("unknown"), 0);
        assert_eq!(category_id(" meta "), 5);
    }

    #[test]
    fn tags_csv_rows_are_rfc4180_escaped_without_a_header() {
        assert_eq!(tags_csv_row("1girl", "general", 12, &[]), "1girl,0,12,\n");
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("line\nbreak"), "\"line\nbreak\"");
        assert_eq!(
            tags_csv_row("a,b", "artist", 3, &["x,y".into(), "he\"llo".into()]),
            "\"a,b\",1,3,\"x,y,he\"\"llo\"\n"
        );
    }

    #[test]
    fn archive_paths_are_relative_to_the_media_root() {
        assert_eq!(
            archive_path_for_media("original/sub/a.png", "a.png"),
            "media/original/sub/a.png"
        );
        assert_eq!(
            archive_path_for_media("media/original/a.png", "a.png"),
            "media/original/a.png"
        );
        assert_eq!(archive_path_for_media("", "a.png"), "media/a.png");

        let media_dir = Path::new("library").join("media");
        assert_eq!(
            media_zip_entry_path(&media_dir.join("original/a.png"), &media_dir),
            Some("media/original/a.png".into())
        );
        assert_eq!(
            media_zip_entry_path(&media_dir.join("original/.hidden"), &media_dir),
            None
        );
        assert_eq!(
            media_zip_entry_path(&media_dir.join("original/tmp.tmp"), &media_dir),
            None
        );
        assert_eq!(
            media_zip_entry_path(Path::new("elsewhere/a.png"), &media_dir),
            None
        );
    }

    #[test]
    fn implied_groups_resolve_ids_and_strings() {
        let mut names = HashMap::new();
        names.insert(7i64, "1girl".to_owned());
        names.insert(9i64, "solo".to_owned());
        let raw = json!({ "1girl": [["9", "SOLO"], [7, "solo"], [99]] });
        assert_eq!(
            resolve_implied_groups(&raw, &names, &names),
            vec![
                vec!["solo".to_owned()],
                vec!["1girl".to_owned(), "solo".to_owned()]
            ]
        );
        let legacy = json!([[7, "solo"]]);
        assert_eq!(
            resolve_implied_groups(&legacy, &names, &names),
            vec![vec!["1girl".to_owned(), "solo".to_owned()]]
        );
    }

    #[test]
    fn small_zip_round_trips_with_stored_entries() {
        let root = std::env::temp_dir().join(format!("blombooru-backup-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("test.zip");
        let mut zip = ZipWriter::new(File::create(&path).unwrap());
        add_bytes(&mut zip, "backup.json", br#"{"type":"full_backup"}"#).unwrap();
        add_bytes(&mut zip, "tags.csv", b"t,0,1,\n").unwrap();
        zip.finish().unwrap();

        let mut archive = ZipArchive::new(File::open(&path).unwrap()).unwrap();
        assert_eq!(archive.len(), 2);
        {
            let mut entry = archive.by_name("tags.csv").unwrap();
            assert_eq!(entry.compression(), CompressionMethod::Stored);
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            assert_eq!(text, "t,0,1,\n");
        }
        {
            let mut entry = archive.by_name("backup.json").unwrap();
            let mut json_bytes = Vec::new();
            entry.read_to_end(&mut json_bytes).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&json_bytes).unwrap()["type"],
                "full_backup"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stored_options_request_no_compression() {
        let mut bytes = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut bytes));
            add_bytes(&mut zip, "x", b"x").unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert_eq!(
            archive.by_index(0).unwrap().compression(),
            CompressionMethod::Stored
        );
    }
}
