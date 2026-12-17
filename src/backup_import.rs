use crate::error::{AppError, AppResult};
use crate::state::AppState;
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub struct MediaImportOutcome {
    pub imported: usize,
    pub skipped: usize,
    pub total: usize,
    pub legacy_media_ids: HashMap<String, i64>,
}

fn string_value(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn i32_value(value: &Value, key: &str) -> Option<i32> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .and_then(|number| i32::try_from(number).ok())
}

fn parse_timestamp_string(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.with_timezone(&Utc))
        .or_else(|| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|value| value.and_utc())
        })
        .or_else(|| {
            NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|value| value.and_utc())
        })
}

fn parse_timestamp(value: Option<&Value>) -> Option<DateTime<Utc>> {
    value
        .and_then(Value::as_str)
        .and_then(parse_timestamp_string)
}

fn normalized_relative_path(entry_name: &str, fallback_filename: &str) -> Option<String> {
    let normalized = entry_name.replace('\\', "/");
    let mut rest = normalized.trim_start_matches('/');
    if let Some(after) = rest.strip_prefix("media/") {
        rest = after;
    }
    if let Some(after) = rest.strip_prefix("original/") {
        rest = after;
    }
    if rest.is_empty() {
        rest = fallback_filename;
    }
    let mut parts = Vec::new();
    for component in rest.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." || component.contains('\0') {
            return None;
        }
        parts.push(component);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn unique_target_path(original_dir: &Path, relative: &str) -> PathBuf {
    let candidate = original_dir.join(relative);
    if !candidate.exists() {
        return candidate;
    }
    let parent = candidate
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| original_dir.to_path_buf());
    let stem = candidate
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("media")
        .to_owned();
    let suffix = candidate
        .extension()
        .and_then(|value| value.to_str())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    for _ in 0..100 {
        let token = Uuid::new_v4().simple().to_string();
        let path = parent.join(format!("{stem}_{}{suffix}", &token[..8]));
        if !path.exists() {
            return path;
        }
    }
    candidate
}

async fn resolve_or_create_tag(
    conn: &mut PgConnection,
    name: &str,
    tag_ids: &mut HashMap<String, i64>,
    id_names: &mut HashMap<i64, String>,
    alias_map: &HashMap<String, i64>,
) -> AppResult<i64> {
    if let Some(id) = tag_ids.get(name).copied() {
        return Ok(id);
    }
    if let Some(id) = alias_map.get(name).copied() {
        return Ok(id);
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO tags (name, category) VALUES ($1, 'general'::tag_category_enum) \
         ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(name)
    .fetch_one(&mut *conn)
    .await?;
    tag_ids.insert(name.to_owned(), id);
    id_names.insert(id, name.to_owned());
    Ok(id)
}

fn implied_groups(
    raw: &Value,
    tag_ids: &HashMap<String, i64>,
    id_names: &HashMap<i64, String>,
    alias_map: &HashMap<String, i64>,
) -> Vec<Vec<String>> {
    let canonical_trigger = |raw: &str| -> Option<String> {
        let name = raw.trim().to_ascii_lowercase();
        if name.is_empty() {
            return None;
        }
        if tag_ids.contains_key(&name) {
            return Some(name);
        }
        if let Ok(id) = name.parse::<i64>() {
            if let Some(canonical) = id_names.get(&id) {
                return Some(canonical.clone());
            }
        }
        if let Some(id) = alias_map.get(&name).copied() {
            if let Some(canonical) = id_names.get(&id) {
                return Some(canonical.clone());
            }
        }
        Some(name)
    };
    let mut groups = Vec::new();
    if let Some(items) = raw.as_array() {
        for item in items {
            let Some(items) = item.as_array() else {
                continue;
            };
            let mut names = Vec::new();
            for trigger in items {
                let name = match trigger {
                    Value::String(text) => canonical_trigger(text),
                    Value::Number(number) => {
                        number.as_i64().and_then(|id| id_names.get(&id).cloned())
                    }
                    _ => None,
                };
                if let Some(name) = name {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
            names.sort();
            if !names.is_empty() && !groups.contains(&names) {
                groups.push(names);
            }
        }
    }
    groups
}

async fn link_media_tags(
    conn: &mut PgConnection,
    media_id: i64,
    media: &Value,
    tag_ids: &mut HashMap<String, i64>,
    id_names: &mut HashMap<i64, String>,
    alias_map: &HashMap<String, i64>,
) -> AppResult<()> {
    let mut tag_order: Vec<i64> = Vec::new();
    let mut implied_by_tag_id: HashMap<i64, Vec<Vec<String>>> = HashMap::new();
    if let Some(items) = media.get("tags").and_then(Value::as_array) {
        for item in items {
            let (name, entry_implied, entry_implied_by) = match item {
                Value::String(text) => (text.trim().to_ascii_lowercase(), false, None),
                Value::Object(object) => {
                    let name = object
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    let implied = object
                        .get("implied")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    (name, implied, object.get("implied_by").cloned())
                }
                _ => continue,
            };
            if name.is_empty() {
                continue;
            }
            let tag_id =
                resolve_or_create_tag(&mut *conn, &name, tag_ids, id_names, alias_map).await?;
            if !tag_order.contains(&tag_id) {
                tag_order.push(tag_id);
            }
            if entry_implied {
                let groups = entry_implied_by
                    .as_ref()
                    .map(|value| implied_groups(value, tag_ids, id_names, alias_map))
                    .unwrap_or_default();
                implied_by_tag_id.insert(tag_id, groups);
            }
        }
    }
    if let Some(object) = media.get("implied_tags").and_then(Value::as_object) {
        for (implied_name, raw_groups) in object {
            let implied_name = implied_name.trim().to_ascii_lowercase();
            if implied_name.is_empty() {
                continue;
            }
            let tag_id = tag_ids
                .get(&implied_name)
                .copied()
                .or_else(|| alias_map.get(&implied_name).copied());
            if let Some(tag_id) = tag_id {
                implied_by_tag_id.insert(
                    tag_id,
                    implied_groups(raw_groups, tag_ids, id_names, alias_map),
                );
            }
        }
    }
    for tag_id in tag_order {
        let implied_groups = implied_by_tag_id.get(&tag_id);
        let implied = implied_groups.is_some();
        let implied_by = implied_groups
            .map(|groups| serde_json::to_string(groups).unwrap_or_else(|_| "[]".into()));
        sqlx::query(
            "INSERT INTO media_tags (media_id, tag_id, implied, implied_by) \
             VALUES ($1, $2, $3, $4::jsonb) \
             ON CONFLICT (media_id, tag_id) DO UPDATE SET \
                 implied = EXCLUDED.implied OR media_tags.implied, \
                 implied_by = COALESCE(EXCLUDED.implied_by, media_tags.implied_by)",
        )
        .bind(media_id)
        .bind(tag_id)
        .bind(implied)
        .bind(implied_by)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub async fn import_media_archive(
    state: &AppState,
    bytes: &[u8],
    media_list: &[Value],
) -> AppResult<MediaImportOutcome> {
    let pool = state.pool()?;
    let media_dir = state.inner.config.media_dir.clone();
    let original_dir = media_dir.join("original");
    std::fs::create_dir_all(&original_dir)?;

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| AppError::BadRequest(format!("Invalid backup ZIP: {error}")))?;
    let mut entries: Vec<(String, usize)> = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let file = archive
            .by_index(index)
            .map_err(|error| AppError::BadRequest(format!("Invalid ZIP entry: {error}")))?;
        let name = file
            .name()
            .map_err(|error| AppError::BadRequest(format!("Invalid ZIP entry name: {error}")))?
            .to_string();
        entries.push((name, index));
    }
    let by_name: HashMap<String, usize> = entries
        .iter()
        .map(|(name, index)| (name.clone(), *index))
        .collect();
    let media_entries: Vec<(String, usize)> = entries
        .iter()
        .filter(|(name, _)| name.starts_with("media/"))
        .cloned()
        .collect();

    let mut tag_ids: HashMap<String, i64> = HashMap::new();
    let mut id_names: HashMap<i64, String> = HashMap::new();
    for (id, name) in sqlx::query_as::<_, (i64, String)>("SELECT id, name FROM tags")
        .fetch_all(pool)
        .await?
    {
        let lower = name.to_ascii_lowercase();
        tag_ids.insert(lower.clone(), id);
        id_names.insert(id, lower);
    }
    let mut alias_map: HashMap<String, i64> = HashMap::new();
    for (alias, target_id) in
        sqlx::query_as::<_, (String, i64)>("SELECT alias_name, target_tag_id FROM tag_aliases")
            .fetch_all(pool)
            .await?
    {
        alias_map.insert(alias.to_ascii_lowercase(), target_id);
    }
    let mut existing_hash_ids: HashMap<String, i64> = HashMap::new();
    for (id, hash) in sqlx::query_as::<_, (i64, String)>("SELECT id, hash FROM media")
        .fetch_all(pool)
        .await?
    {
        existing_hash_ids.insert(hash.trim().to_ascii_lowercase(), id);
    }

    let mut legacy_media_ids: HashMap<String, i64> = HashMap::new();
    let mut pending_parents: Vec<(i64, String, Option<i32>)> = Vec::new();
    let mut processed_hashes: HashSet<String> = HashSet::new();
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let max_bytes = state.inner.config.max_upload_mb.saturating_mul(1024 * 1024);
    let mut tx: Transaction<'_, Postgres> = pool.begin().await?;

    for media in media_list {
        if !media.is_object() {
            skipped += 1;
            continue;
        }
        let backup_hash = string_value(media, "hash")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !backup_hash.is_empty() && !processed_hashes.insert(backup_hash.clone()) {
            skipped += 1;
            continue;
        }
        let filename = string_value(media, "filename")
            .unwrap_or_else(|| format!("media-{}", Uuid::new_v4().simple()));
        let archive_path = string_value(media, "archive_path");
        let selected = archive_path
            .as_deref()
            .and_then(|path| by_name.get(path).map(|index| (path.to_owned(), *index)))
            .or_else(|| {
                media_entries
                    .iter()
                    .find(|(name, _)| {
                        Path::new(name).file_name().and_then(|value| value.to_str())
                            == Some(filename.as_str())
                    })
                    .cloned()
            })
            .or_else(|| {
                let fallback = format!("media/{filename}");
                by_name.get(&fallback).map(|index| (fallback, *index))
            });
        let Some((entry_name, entry_index)) = selected else {
            tracing::warn!("Media file missing from backup archive: {filename}");
            skipped += 1;
            continue;
        };
        let Some(relative) = normalized_relative_path(&entry_name, &filename) else {
            tracing::warn!("Skipping unsafe media archive path: {entry_name}");
            skipped += 1;
            continue;
        };
        let target_path = unique_target_path(&original_dir, &relative);
        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let target_filename = target_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("media")
            .to_owned();
        let temp_path = target_path.with_file_name(format!(
            ".{}.tmp-{}",
            target_filename,
            Uuid::new_v4().simple()
        ));
        let mut hasher = Sha256::new();
        let total_bytes: u64;
        {
            let mut entry = archive
                .by_index(entry_index)
                .map_err(|error| AppError::BadRequest(format!("Invalid ZIP entry: {error}")))?;
            let mut output = File::create(&temp_path)?;
            let mut buffer = [0u8; 64 * 1024];
            let mut total = 0u64;
            let mut limited = (&mut entry).take(max_bytes.saturating_add(1));
            loop {
                let read = limited.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                total += read as u64;
                if total > max_bytes {
                    drop(output);
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(AppError::PayloadTooLarge);
                }
                hasher.update(&buffer[..read]);
                output.write_all(&buffer[..read])?;
            }
            output.flush()?;
            total_bytes = total;
        }
        let new_hash = hex::encode(hasher.finalize());
        if let Some(existing_id) = existing_hash_ids.get(&new_hash).copied() {
            let _ = std::fs::remove_file(&temp_path);
            if !backup_hash.is_empty() {
                legacy_media_ids.insert(backup_hash, existing_id);
            }
            legacy_media_ids.entry(new_hash).or_insert(existing_id);
            skipped += 1;
            continue;
        }
        std::fs::rename(&temp_path, &target_path)?;
        let relative_path = target_path
            .strip_prefix(&media_dir)
            .unwrap_or(&target_path)
            .to_string_lossy()
            .replace('\\', "/");
        let file_type = match string_value(media, "file_type")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "gif" => "gif",
            "video" => "video",
            "image" => "image",
            _ => "image",
        };
        let rating = match string_value(media, "rating")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "questionable" => "questionable",
            "explicit" => "explicit",
            _ => "safe",
        };
        let mime_type = string_value(media, "mime_type")
            .or_else(|| {
                crate::media::media_type(&target_filename, "").map(|(_, mime)| mime.to_owned())
            })
            .unwrap_or_else(|| "application/octet-stream".into());
        let file_size = media
            .get("file_size")
            .and_then(Value::as_i64)
            .filter(|size| *size > 0)
            .unwrap_or(total_bytes as i64);
        let uploaded_at = parse_timestamp(media.get("uploaded_at")).unwrap_or_else(Utc::now);
        let custom_date = parse_timestamp(media.get("custom_date")).unwrap_or(uploaded_at);
        let share_uuid = media
            .get("share_uuid")
            .and_then(Value::as_str)
            .and_then(|value| Uuid::parse_str(value.trim()).ok());
        let phash = string_value(media, "phash");
        let width = i32_value(media, "width");
        let height = i32_value(media, "height");
        let duration = media.get("duration").and_then(Value::as_f64);
        let parent_sort_position = i32_value(media, "parent_sort_position");
        let is_shared = media
            .get("is_shared")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let share_ai_metadata = media
            .get("share_ai_metadata")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let media_id: i64 = sqlx::query_scalar(
            "INSERT INTO media (filename, path, transcoded_path, thumbnail_path, hash, phash, \
             file_type, mime_type, file_size, width, height, duration, rating, uploaded_at, \
             custom_date, is_shared, share_uuid, share_ai_metadata, share_language, source, \
             description, parent_sort_position) \
             VALUES ($1, $2, NULL, NULL, $3, $4, $5::media_type_enum, $6, $7, $8, $9, $10, \
             $11::rating_enum, $12, $13, $14, $15, $16, $17, $18, $19, $20) RETURNING id",
        )
        .bind(&target_filename)
        .bind(&relative_path)
        .bind(&new_hash)
        .bind(phash)
        .bind(file_type)
        .bind(&mime_type)
        .bind(file_size)
        .bind(width)
        .bind(height)
        .bind(duration)
        .bind(rating)
        .bind(uploaded_at)
        .bind(custom_date)
        .bind(is_shared)
        .bind(share_uuid)
        .bind(share_ai_metadata)
        .bind(string_value(media, "share_language"))
        .bind(string_value(media, "source"))
        .bind(string_value(media, "description"))
        .bind(parent_sort_position)
        .fetch_one(&mut *tx)
        .await?;
        existing_hash_ids.insert(new_hash.clone(), media_id);
        if !backup_hash.is_empty() {
            legacy_media_ids.insert(backup_hash.clone(), media_id);
        }
        legacy_media_ids.entry(new_hash).or_insert(media_id);
        if let Some(parent_hash) = string_value(media, "parent_hash") {
            pending_parents.push((
                media_id,
                parent_hash.to_ascii_lowercase(),
                parent_sort_position,
            ));
        }
        link_media_tags(
            &mut tx,
            media_id,
            media,
            &mut tag_ids,
            &mut id_names,
            &alias_map,
        )
        .await?;
        imported += 1;
    }

    for (child_id, parent_hash, sort_position) in pending_parents {
        if let Some(parent_id) = legacy_media_ids.get(&parent_hash).copied() {
            if parent_id != child_id {
                sqlx::query(
                    "UPDATE media SET parent_id = $1, parent_sort_position = $2 WHERE id = $3",
                )
                .bind(parent_id)
                .bind(sort_position)
                .bind(child_id)
                .execute(&mut *tx)
                .await?;
            }
        }
    }

    tx.commit().await?;
    Ok(MediaImportOutcome {
        imported,
        skipped,
        total: media_list.len(),
        legacy_media_ids,
    })
}

fn album_json_id(album: &Value) -> Option<String> {
    album.get("id").and_then(|value| {
        value
            .as_i64()
            .map(|id| id.to_string())
            .or_else(|| value.as_str().map(str::to_owned))
    })
}

pub async fn import_albums(
    state: &AppState,
    albums: &[Value],
    legacy_media_ids: &HashMap<String, i64>,
) -> AppResult<Value> {
    let mut albums_created = 0usize;
    let mut albums_existing = 0usize;
    let mut links_created = 0usize;
    if albums.is_empty() {
        return Ok(json!({
            "albums_created": 0,
            "albums_existing": 0,
            "links_created": 0
        }));
    }
    let pool = state.pool()?;
    let mut tx = pool.begin().await?;
    let mut existing_by_name: HashMap<String, i64> = HashMap::new();
    for (id, name) in sqlx::query_as::<_, (i64, String)>("SELECT id, name FROM albums")
        .fetch_all(&mut *tx)
        .await?
    {
        existing_by_name.insert(name.to_ascii_lowercase(), id);
    }
    let mut id_map: HashMap<String, i64> = HashMap::new();
    for album in albums {
        let Some(name) = string_value(album, "name") else {
            continue;
        };
        let json_id = album_json_id(album);
        let sort_position = i32_value(album, "sort_position");
        let default_sort = string_value(album, "default_sort");
        let default_order = string_value(album, "default_order");
        let db_id = if let Some(existing_id) =
            existing_by_name.get(&name.to_ascii_lowercase()).copied()
        {
            albums_existing += 1;
            sqlx::query(
                "UPDATE albums SET sort_position = COALESCE($1, sort_position), \
                 default_sort = COALESCE($2, default_sort), \
                 default_order = COALESCE($3, default_order) WHERE id = $4",
            )
            .bind(sort_position)
            .bind(&default_sort)
            .bind(&default_order)
            .bind(existing_id)
            .execute(&mut *tx)
            .await?;
            existing_id
        } else {
            let created_at = parse_timestamp(album.get("created_at")).unwrap_or_else(Utc::now);
            let updated_at = parse_timestamp(album.get("updated_at")).unwrap_or(created_at);
            let last_modified = parse_timestamp(album.get("last_modified")).unwrap_or(updated_at);
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO albums (name, sort_position, default_sort, default_order, \
                 created_at, updated_at, last_modified) VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 RETURNING id",
            )
            .bind(&name)
            .bind(sort_position)
            .bind(&default_sort)
            .bind(&default_order)
            .bind(created_at)
            .bind(updated_at)
            .bind(last_modified)
            .fetch_one(&mut *tx)
            .await?;
            existing_by_name.insert(name.to_ascii_lowercase(), id);
            albums_created += 1;
            id
        };
        if let Some(key) = json_id {
            id_map.insert(key, db_id);
        }
    }

    for album in albums {
        let Some(key) = album_json_id(album) else {
            continue;
        };
        let Some(db_id) = id_map.get(&key).copied() else {
            continue;
        };
        let mut items: Vec<(String, Option<DateTime<Utc>>, Option<i32>)> = Vec::new();
        if let Some(array) = album
            .get("media")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            for item in array {
                match item {
                    Value::Object(object) => {
                        if let Some(hash) = object.get("hash").and_then(Value::as_str) {
                            items.push((
                                hash.trim().to_ascii_lowercase(),
                                parse_timestamp(object.get("added_at")),
                                i32_value(item, "sort_position"),
                            ));
                        }
                    }
                    Value::String(hash) => {
                        items.push((hash.trim().to_ascii_lowercase(), None, None));
                    }
                    _ => {}
                }
            }
        } else if let Some(hashes) = album.get("media_hashes").and_then(Value::as_array) {
            for item in hashes {
                if let Some(hash) = item.as_str() {
                    items.push((hash.trim().to_ascii_lowercase(), None, None));
                }
            }
        }
        for (hash, added_at, sort_position) in items {
            let Some(media_id) = legacy_media_ids.get(&hash).copied() else {
                continue;
            };
            let added_at = added_at.unwrap_or_else(Utc::now);
            let result = sqlx::query(
                "INSERT INTO album_media (album_id, media_id, added_at, sort_position) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT (album_id, media_id) DO NOTHING",
            )
            .bind(db_id)
            .bind(media_id)
            .bind(added_at)
            .bind(sort_position)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() > 0 {
                links_created += 1;
            } else if sort_position.is_some() {
                sqlx::query(
                    "UPDATE album_media SET sort_position = COALESCE($1, sort_position) \
                     WHERE album_id = $2 AND media_id = $3",
                )
                .bind(sort_position)
                .bind(db_id)
                .bind(media_id)
                .execute(&mut *tx)
                .await?;
            }
        }
    }

    for album in albums {
        let Some(key) = album_json_id(album) else {
            continue;
        };
        let Some(parent_id) = id_map.get(&key).copied() else {
            continue;
        };
        let mut children: Vec<(String, Option<i32>)> = Vec::new();
        if let Some(array) = album
            .get("children")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            for child in array {
                let child_key = child.get("id").and_then(|value| {
                    value
                        .as_i64()
                        .map(|id| id.to_string())
                        .or_else(|| value.as_str().map(str::to_owned))
                });
                if let Some(child_key) = child_key {
                    children.push((child_key, i32_value(child, "sort_position")));
                }
            }
        } else if let Some(ids) = album.get("child_ids").and_then(Value::as_array) {
            for child in ids {
                let child_key = child
                    .as_i64()
                    .map(|id| id.to_string())
                    .or_else(|| child.as_str().map(str::to_owned));
                if let Some(child_key) = child_key {
                    children.push((child_key, None));
                }
            }
        }
        for (child_key, sort_position) in children {
            let Some(child_id) = id_map.get(&child_key).copied() else {
                continue;
            };
            if child_id == parent_id {
                continue;
            }
            sqlx::query(
                "INSERT INTO album_hierarchy (parent_album_id, child_album_id, sort_position) \
                 VALUES ($1, $2, $3) ON CONFLICT (parent_album_id, child_album_id) \
                 DO UPDATE SET sort_position = COALESCE(EXCLUDED.sort_position, album_hierarchy.sort_position)",
            )
            .bind(parent_id)
            .bind(child_id)
            .bind(sort_position)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    crate::maintenance::recalculate_albums(state, None).await?;
    Ok(json!({
        "albums_created": albums_created,
        "albums_existing": albums_existing,
        "links_created": links_created
    }))
}

pub async fn import_tag_implications(state: &AppState, list: &[Value]) -> AppResult<Value> {
    let mut imported = 0usize;
    let mut skipped = 0usize;
    if list.is_empty() {
        return Ok(json!({"imported": 0, "skipped": 0}));
    }
    let pool = state.pool()?;
    let mut tag_ids: HashMap<String, i64> = HashMap::new();
    for (id, name) in sqlx::query_as::<_, (i64, String)>("SELECT id, name FROM tags")
        .fetch_all(pool)
        .await?
    {
        tag_ids.insert(name.to_ascii_lowercase(), id);
    }
    let mut tx = pool.begin().await?;
    let mut existing: Vec<(Vec<String>, Vec<i64>, Vec<i64>)> = Vec::new();
    for (patterns, targets, implied) in sqlx::query_as::<_, (Option<String>, String, String)>(
        "SELECT ti.target_tag_patterns::text, \
         COALESCE((SELECT json_agg(x.tag_id) FROM implication_targets x WHERE x.implication_id = ti.id), '[]')::text, \
         COALESCE((SELECT json_agg(x.tag_id) FROM implication_implied x WHERE x.implication_id = ti.id), '[]')::text \
         FROM tag_implications ti",
    )
    .fetch_all(&mut *tx)
    .await?
    {
        let mut pattern_values: Vec<String> =
            serde_json::from_str::<Vec<Value>>(patterns.as_deref().unwrap_or("[]"))
                .unwrap_or_default()
                .into_iter()
                .filter_map(|item| item.as_str().map(|text| text.to_ascii_lowercase()))
                .collect();
        pattern_values.sort();
        pattern_values.dedup();
        let mut target_values: Vec<i64> =
            serde_json::from_str::<Vec<i64>>(&targets).unwrap_or_default();
        target_values.sort();
        target_values.dedup();
        let mut implied_values: Vec<i64> =
            serde_json::from_str::<Vec<i64>>(&implied).unwrap_or_default();
        implied_values.sort();
        implied_values.dedup();
        existing.push((pattern_values, target_values, implied_values));
    }
    for item in list {
        let mut patterns: Vec<String> = item
            .get("target_tag_patterns")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|text| text.trim().to_ascii_lowercase())
                    .filter(|text| !text.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        patterns.sort();
        patterns.dedup();
        let mut target_ids: Vec<i64> = item
            .get("target_tags")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|text| tag_ids.get(&text.trim().to_ascii_lowercase()).copied())
                    .collect()
            })
            .unwrap_or_default();
        target_ids.sort();
        target_ids.dedup();
        let mut implied_ids: Vec<i64> = item
            .get("implied_tags")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|text| tag_ids.get(&text.trim().to_ascii_lowercase()).copied())
                    .collect()
            })
            .unwrap_or_default();
        implied_ids.sort();
        implied_ids.dedup();
        if implied_ids.is_empty() || (target_ids.is_empty() && patterns.is_empty()) {
            skipped += 1;
            continue;
        }
        if existing
            .iter()
            .any(|(p, t, i)| *p == patterns && *t == target_ids && *i == implied_ids)
        {
            skipped += 1;
            continue;
        }
        let created_at = parse_timestamp(item.get("created_at")).unwrap_or_else(Utc::now);
        let implication_id: i64 = sqlx::query_scalar(
            "INSERT INTO tag_implications (target_tag_patterns, created_at) \
             VALUES ($1::jsonb, $2) RETURNING id",
        )
        .bind(serde_json::to_string(&patterns).unwrap_or_else(|_| "[]".into()))
        .bind(created_at)
        .fetch_one(&mut *tx)
        .await?;
        for tag_id in &target_ids {
            sqlx::query(
                "INSERT INTO implication_targets (implication_id, tag_id) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(implication_id)
            .bind(tag_id)
            .execute(&mut *tx)
            .await?;
        }
        for tag_id in &implied_ids {
            sqlx::query(
                "INSERT INTO implication_implied (implication_id, tag_id) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(implication_id)
            .bind(tag_id)
            .execute(&mut *tx)
            .await?;
        }
        existing.push((patterns, target_ids, implied_ids));
        imported += 1;
    }
    tx.commit().await?;
    Ok(json!({"imported": imported, "skipped": skipped}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_paths_are_normalized_and_traversal_is_rejected() {
        assert_eq!(
            normalized_relative_path("media/red_fox.png", "fallback.png").as_deref(),
            Some("red_fox.png")
        );
        assert_eq!(
            normalized_relative_path("media/original/Images/cat.jpg", "cat.jpg").as_deref(),
            Some("Images/cat.jpg")
        );
        assert_eq!(
            normalized_relative_path("media\\original\\Video\\clip.mp4", "clip.mp4").as_deref(),
            Some("Video/clip.mp4")
        );
        assert_eq!(
            normalized_relative_path("media/../evil.png", "evil.png"),
            None
        );
        assert_eq!(
            normalized_relative_path("media/./a/../../evil.png", "evil.png"),
            None
        );
    }

    #[test]
    fn implied_groups_resolve_tag_names_and_ids() {
        let mut tag_ids = HashMap::new();
        tag_ids.insert("fox".to_owned(), 1);
        tag_ids.insert("animal".to_owned(), 2);
        let mut id_names = HashMap::new();
        id_names.insert(1, "fox".to_owned());
        id_names.insert(2, "animal".to_owned());
        let mut aliases = HashMap::new();
        aliases.insert("red_fox".to_owned(), 1);
        assert_eq!(
            implied_groups(
                &json!([["red_fox"], [1, "missing"]]),
                &tag_ids,
                &id_names,
                &aliases
            ),
            vec![
                vec!["fox".to_owned()],
                vec!["fox".to_owned(), "missing".to_owned()]
            ]
        );
        assert_eq!(
            implied_groups(&json!([["fox"], [2]]), &tag_ids, &id_names, &aliases),
            vec![vec!["fox".to_owned()], vec!["animal".to_owned()]]
        );
        assert_eq!(
            implied_groups(&json!([[99]]), &tag_ids, &id_names, &aliases),
            Vec::<Vec<String>>::new()
        );
    }
}
