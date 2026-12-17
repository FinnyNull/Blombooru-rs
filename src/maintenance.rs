use crate::error::{AppError, AppResult};
use crate::job_registry::JobHandle;
use crate::media::{
    delete_media_files, generate_video_thumbnail, load_image, normalize_rating, resolve_media_path,
};
use crate::routes::media::{render_image_response, ImageQuery};
use crate::state::AppState;
use futures_util::stream::{self, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone)]
struct MediaRow {
    id: i64,
    filename: String,
    path: String,
    hash: String,
    file_type: String,
    thumbnail_path: Option<String>,
    transcoded_path: Option<String>,
    mime_type: String,
}

async fn media_rows(state: &AppState) -> AppResult<Vec<MediaRow>> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    Ok(sqlx::query_as::<
        _,
        (
            i64,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            String,
        ),
    >(
        "SELECT id, filename, path, hash, file_type::text, thumbnail_path, transcoded_path, mime_type FROM media ORDER BY id",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(
        |(
            id,
            filename,
            path,
            hash,
            file_type,
            thumbnail_path,
            transcoded_path,
            mime_type,
        )| MediaRow {
            id,
            filename,
            path,
            hash,
            file_type,
            thumbnail_path,
            transcoded_path,
            mime_type,
        },
    )
    .collect())
}

fn thumbnail_path(state: &AppState, hash: &str, file_type: &str) -> PathBuf {
    let extension = if file_type == "video" { "jpg" } else { "webp" };
    state
        .inner
        .config
        .media_dir
        .join("thumbnails")
        .join(format!("{hash}.{extension}"))
}

fn generate_thumbnail(state: &AppState, row: &MediaRow, target: &Path) -> AppResult<()> {
    let source = resolve_media_path(state, &row.path)?;
    if row.file_type == "video" {
        generate_video_thumbnail(&source, target)?;
        return Ok(());
    }

    // A cached 1600 px preview is much cheaper to decode than a full-size
    // original and still has far more than 400 px of detail for a thumbnail.
    let cached_preview = preview_cache_path(state, &row.hash);
    if cached_preview.is_file() {
        if let Ok(image) = load_image(&cached_preview) {
            crate::media::write_thumbnail_webp(&image, target)?;
            return Ok(());
        }
    }

    let display_source = if matches!(
        crate::media::extension(&row.filename).as_str(),
        "heic" | "heif" | "avif"
    ) {
        if let Some(transcoded) = &row.transcoded_path {
            resolve_media_path(state, transcoded)?
        } else {
            let transcoded = state
                .inner
                .config
                .media_dir
                .join("transcoded")
                .join(format!("{}.jpg", row.hash));
            crate::media::transcode_heic(&source, &transcoded)?;
            transcoded
        }
    } else {
        source
    };
    let image =
        load_image(&display_source).map_err(|error| AppError::BadRequest(error.to_string()))?;
    crate::media::write_thumbnail_webp(&image, target)?;
    Ok(())
}

pub async fn thumbnails(
    state: &AppState,
    regenerate_all: bool,
    handle: Option<&JobHandle>,
) -> AppResult<Value> {
    let rows = media_rows(state).await?;
    let total = rows.len() as i64;
    let skipped = Arc::new(AtomicI64::new(0));
    let failed = Arc::new(AtomicI64::new(0));
    let generated = Arc::new(AtomicI64::new(0));
    let mut registered = HashSet::new();
    let mut work = Vec::new();

    for row in rows {
        let target = thumbnail_path(state, &row.hash, &row.file_type);
        registered.insert(target.clone());
        let expected_relative = target
            .strip_prefix(&state.inner.config.media_dir)
            .unwrap_or(&target)
            .to_string_lossy()
            .replace('\\', "/");
        // A thumbnail must be keyed by this media's hash. A stale or legacy
        // thumbnail_path can point at another image's file, so only skip when
        // the stored path matches the hash-derived path exactly.
        let correct_path = row.thumbnail_path.as_deref() == Some(expected_relative.as_str());
        if !regenerate_all && correct_path && target.exists() {
            skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if let Some(relative) = &row.thumbnail_path {
            if let Ok(existing) = resolve_media_path(state, relative) {
                let _ = std::fs::remove_file(existing);
            }
        }
        work.push((row, target, expected_relative));
    }

    let workers = crate::media::thumbnail_worker_count();
    let completed = Arc::new(AtomicI64::new(skipped.load(Ordering::Relaxed)));
    let results = stream::iter(work)
        .map(|(row, target, expected_relative)| {
            let state = state.clone();
            let handle = handle.cloned();
            let generated = Arc::clone(&generated);
            let failed = Arc::clone(&failed);
            let skipped = Arc::clone(&skipped);
            let completed = Arc::clone(&completed);
            async move {
                let filename = row.filename.clone();
                let id = row.id;
                let target_for_generate = target.clone();
                let state_for_generate = state.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    generate_thumbnail(&state_for_generate, &row, &target_for_generate)
                })
                .await;
                let pool = state.pool()?;
                match outcome {
                    Ok(Ok(())) => {
                        sqlx::query("UPDATE media SET thumbnail_path = $1 WHERE id = $2")
                            .bind(&expected_relative)
                            .bind(id)
                            .execute(pool)
                            .await?;
                        generated.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(Err(_)) | Err(_) => {
                        sqlx::query("UPDATE media SET thumbnail_path = NULL WHERE id = $1")
                            .bind(id)
                            .execute(pool)
                            .await?;
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(handle) = &handle {
                    handle.progress(
                        done,
                        total,
                        Some(&filename),
                        json!({
                            "generated": generated.load(Ordering::Relaxed),
                            "skipped": skipped.load(Ordering::Relaxed),
                            "failed": failed.load(Ordering::Relaxed),
                        }),
                    );
                }
                Ok::<(), AppError>(())
            }
        })
        .buffer_unordered(workers)
        .collect::<Vec<AppResult<()>>>()
        .await;
    for result in results {
        result?;
    }

    let thumb_dir = state.inner.config.media_dir.join("thumbnails");
    let mut orphans_deleted = 0i64;
    for entry in walkdir::WalkDir::new(thumb_dir) {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.is_file() && !registered.contains(path) && std::fs::remove_file(path).is_ok() {
            orphans_deleted += 1;
        }
    }

    let generated = generated.load(Ordering::Relaxed);
    let skipped = skipped.load(Ordering::Relaxed);
    let failed = failed.load(Ordering::Relaxed);
    if let Some(handle) = handle {
        handle.progress(
            total,
            total,
            None,
            json!({ "generated": generated, "skipped": skipped, "failed": failed }),
        );
    }

    Ok(json!({
        "total": total,
        "generated": generated,
        "skipped": skipped,
        "failed": failed,
        "orphans_deleted": orphans_deleted,
        "deleted": orphans_deleted
    }))
}

fn preview_cache_path(state: &AppState, hash: &str) -> PathBuf {
    state
        .inner
        .config
        .media_dir
        .join("cache")
        .join(format!("{hash}-orig-1600-q85.webp"))
}

/// Resolve the same source the thumbnail endpoint uses for a 1600 px variant:
/// the transcoded copy for formats browsers cannot decode, the original
/// otherwise.
fn preview_source(state: &AppState, row: &MediaRow) -> AppResult<PathBuf> {
    let relative = if matches!(
        row.mime_type.as_str(),
        "image/avif" | "image/heic" | "image/heif"
    ) {
        row.transcoded_path.as_deref().unwrap_or(&row.path)
    } else {
        &row.path
    };
    resolve_media_path(state, relative)
}

/// Pre-render the 1600 px WebP preview used by the media page. Existing cache
/// files are skipped, so the job is resumable and safe to re-run.
pub async fn preview_cache(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let rows = media_rows(state).await?;
    let images = rows
        .into_iter()
        .filter(|row| row.file_type == "image")
        .collect::<Vec<_>>();
    let total = images.len() as i64;
    let generated = Arc::new(AtomicI64::new(0));
    let skipped = Arc::new(AtomicI64::new(0));
    let failed = Arc::new(AtomicI64::new(0));
    let completed = Arc::new(AtomicI64::new(0));
    let job = handle.cloned();

    stream::iter(images)
        .map(|row| {
            let state = state.clone();
            let job = job.clone();
            let generated = Arc::clone(&generated);
            let skipped = Arc::clone(&skipped);
            let failed = Arc::clone(&failed);
            let completed = Arc::clone(&completed);
            async move {
                let cache_path = preview_cache_path(&state, &row.hash);
                if cache_path.exists() {
                    skipped.fetch_add(1, Ordering::Relaxed);
                } else if let Ok(source) = preview_source(&state, &row) {
                    let query = ImageQuery {
                        size: Some(1600),
                        format: Some("webp".into()),
                        q: Some(85),
                    };
                    match render_image_response(
                        &state,
                        source,
                        Some(row.mime_type.clone()),
                        query,
                        Some(format!("{}-orig", row.hash)),
                    )
                    .await
                    {
                        Ok(_) => {
                            generated.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(error) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            tracing::warn!(
                                media_id = row.id,
                                error = %error,
                                "preview cache failed"
                            );
                        }
                    }
                } else {
                    failed.fetch_add(1, Ordering::Relaxed);
                }
                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(job) = &job {
                    job.progress(
                        done,
                        total,
                        Some(&row.filename),
                        json!({
                            "generated": generated.load(Ordering::Relaxed),
                            "skipped": skipped.load(Ordering::Relaxed),
                            "failed": failed.load(Ordering::Relaxed),
                        }),
                    );
                }
            }
        })
        .buffer_unordered(crate::media::thumbnail_worker_count())
        .for_each(|_| async {})
        .await;

    Ok(json!({
        "total": total,
        "generated": generated.load(Ordering::Relaxed),
        "skipped": skipped.load(Ordering::Relaxed),
        "failed": failed.load(Ordering::Relaxed),
    }))
}

pub async fn relink(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let rows = media_rows(state).await?;
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let media_root = state.inner.media_root.clone();
    let missing = rows
        .iter()
        .filter(|row| !media_root.join(&row.path).exists())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(json!({
            "relinked": 0, "relinked_by_name": 0, "unresolved": 0, "total_checked": 0, "details": []
        }));
    }

    let candidates = crate::hash_index::original_files(&media_root);
    let seen = candidates
        .iter()
        .map(|(relative, ..)| relative.clone())
        .collect::<HashSet<_>>();

    let data_dir = state.inner.config.data_dir.clone();
    let mut index = crate::hash_index::HashIndex::load(&data_dir);
    let mut stamps = std::collections::HashMap::new();
    let mut hashes: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut pending: Vec<(String, PathBuf)> = Vec::new();
    for (relative, path, size, mtime) in &candidates {
        stamps.insert(relative.clone(), (*size, *mtime));
        match index.lookup(relative, *size, *mtime) {
            Some(hash) => {
                hashes.insert(relative.clone(), hash.to_owned());
            }
            None => pending.push((relative.clone(), path.clone())),
        }
    }
    for (relative, hash) in crate::hash_index::sha256_many(pending).await {
        if let Some((size, mtime)) = stamps.get(&relative) {
            index.insert(relative.clone(), *size, *mtime, hash.clone());
            hashes.insert(relative, hash);
        }
    }
    index.retain_seen(&seen);
    index.save(&data_dir);

    let tracked = rows
        .iter()
        .map(|row| row.hash.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut by_hash: HashMap<String, PathBuf> = HashMap::new();
    let mut by_stem: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for (relative, path, _, _) in &candidates {
        let Some(hash) = hashes.get(relative) else {
            continue;
        };
        by_hash.entry(hash.clone()).or_insert_with(|| path.clone());
        // Only untracked files are eligible for a by-name rescue, otherwise a
        // relink could point two rows at the same file.
        if !tracked.contains(hash) {
            if let Some(stem) = path.file_stem().and_then(|value| value.to_str()) {
                by_stem
                    .entry(stem.to_owned())
                    .or_default()
                    .push(path.clone());
            }
        }
    }

    let mut relinked = 0i64;
    let mut relinked_by_name = 0i64;
    let mut details = Vec::new();
    for (position, row) in missing.iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                position as i64 + 1,
                missing.len() as i64,
                Some(&row.filename),
                json!({ "relinked": relinked, "unresolved": position as i64 - relinked }),
            );
        }
        let by_hash_match = by_hash.get(&row.hash).cloned();
        // A file that kept its name but changed format (PNG -> JXL) is the
        // common case after a bulk conversion: rescue it by file stem.
        let by_name_match = if by_hash_match.is_some() {
            None
        } else {
            std::path::Path::new(&row.path)
                .file_stem()
                .and_then(|value| value.to_str())
                .and_then(|stem| by_stem.get(stem))
                .filter(|matches| matches.len() == 1)
                .map(|matches| matches[0].clone())
        };
        let Some(path) = by_hash_match.clone().or_else(|| by_name_match.clone()) else {
            continue;
        };
        let relative = path
            .strip_prefix(&media_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let filename = path
            .file_name()
            .and_then(|value| value.to_str())
            .map(crate::media::sanitize_filename)
            .unwrap_or_else(|| crate::media::sanitize_filename(&row.filename));
        let match_kind = if by_hash_match.is_some() {
            "hash"
        } else {
            "name"
        };
        sqlx::query("UPDATE media SET path = $1, filename = $2 WHERE id = $3")
            .bind(&relative)
            .bind(&filename)
            .bind(row.id)
            .execute(pool)
            .await?;
        if by_hash_match.is_none() {
            let Some(new_hash) = hashes.get(&relative).cloned() else {
                continue;
            };
            let (file_type, mime_type) = crate::media::media_type(&filename, "")
                .unwrap_or((row.file_type.as_str(), "application/octet-stream"));
            let (width, height) = crate::media::image_dimensions(&path)
                .map(|(width, height)| (Some(width as i32), Some(height as i32)))
                .unwrap_or((None, None));
            let file_size = std::fs::metadata(&path)
                .map(|metadata| metadata.len() as i64)
                .unwrap_or(0);
            let thumbnail = std::fs::read(&path).ok().and_then(|bytes| {
                crate::media::regenerate_thumbnail(state, &new_hash, &bytes::Bytes::from(bytes))
            });
            sqlx::query(
                "UPDATE media SET hash = $1, file_size = $2, width = $3, height = $4, mime_type = $5, \
                 file_type = $6::media_type_enum, thumbnail_path = COALESCE($7, thumbnail_path), \
                 transcoded_path = NULL WHERE id = $8",
            )
            .bind(&new_hash)
            .bind(file_size)
            .bind(width)
            .bind(height)
            .bind(mime_type)
            .bind(file_type)
            .bind(thumbnail)
            .bind(row.id)
            .execute(pool)
            .await?;
            relinked_by_name += 1;
        }
        details.push(json!({
            "id": row.id, "old_path": row.path, "new_path": relative,
            "filename": filename, "matched_by": match_kind
        }));
        relinked += 1;
    }
    Ok(json!({
        "relinked": relinked,
        "relinked_by_name": relinked_by_name,
        "unresolved": missing.len() as i64 - relinked,
        "total_checked": missing.len(),
        "details": details
    }))
}

pub async fn remove_missing(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let rows = media_rows(state).await?;
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let media_root = state.inner.media_root.clone();
    let total = rows.len() as i64;
    let mut removed = 0i64;
    let mut kept = 0i64;
    let mut failed = 0i64;
    for (index, row) in rows.iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                total,
                Some(&row.filename),
                json!({ "removed": removed, "kept": kept, "failed": failed }),
            );
        }
        if media_root.join(&row.path).exists() {
            kept += 1;
            continue;
        }
        // A missing parent must not take existing children with it.
        let _ = sqlx::query("UPDATE media SET parent_id = NULL WHERE parent_id = $1")
            .bind(row.id)
            .execute(pool)
            .await;
        match crate::db::find_media(pool, row.id).await {
            Ok(Some(media)) => match crate::db::delete_media(pool, row.id).await {
                Ok(()) => {
                    let _ = delete_media_files(state, &media).await;
                    removed += 1;
                }
                Err(_) => failed += 1,
            },
            Ok(None) => removed += 1,
            Err(_) => failed += 1,
        }
    }
    Ok(json!({
        "removed": removed, "kept": kept, "failed": failed, "total": total
    }))
}

pub async fn recalculate_albums(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let rows = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT am.album_id, count(*), CASE WHEN bool_or(m.rating = 'explicit'::rating_enum) THEN 'explicit' \
         WHEN bool_or(m.rating = 'questionable'::rating_enum) THEN 'questionable' ELSE 'safe' END \
         FROM album_media am JOIN media m ON m.id = am.media_id GROUP BY am.album_id",
    )
    .fetch_all(pool)
    .await?;
    let mut direct: HashMap<i64, (i64, String)> = rows
        .into_iter()
        .map(|(id, count, rating)| (id, (count, rating)))
        .collect();
    let children = sqlx::query_as::<_, (i64, i64)>(
        "SELECT parent_album_id, child_album_id FROM album_hierarchy",
    )
    .fetch_all(pool)
    .await?;
    let albums = sqlx::query_scalar::<_, i64>("SELECT id FROM albums")
        .fetch_all(pool)
        .await?;
    let rank = |rating: &str| match rating {
        "explicit" => 3,
        "questionable" => 2,
        _ => 1,
    };
    for (index, album_id) in albums.iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                albums.len() as i64,
                None,
                json!({ "processed": index + 1 }),
            );
        }
        let album_id = *album_id;
        let mut visited = HashSet::new();
        let mut total = direct.get(&album_id).map(|item| item.0).unwrap_or(0);
        let mut rating = direct
            .get(&album_id)
            .map(|item| item.1.clone())
            .unwrap_or_else(|| "safe".into());
        let mut stack = vec![album_id];
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            for (parent, child) in &children {
                if *parent == id {
                    if let Some((count, child_rating)) = direct.get(child) {
                        total += count;
                        if rank(child_rating) > rank(&rating) {
                            rating = child_rating.clone();
                        }
                    }
                    stack.push(*child);
                }
            }
        }
        direct.insert(album_id, (total, rating));
    }
    for (id, (count, rating)) in direct {
        sqlx::query(
            "UPDATE albums SET cached_media_count = $1, cached_direct_media_count = \
             (SELECT count(*) FROM album_media WHERE album_id = $2), cached_rating = $3::rating_enum WHERE id = $2",
        )
        .bind(count as i32)
        .bind(id)
        .bind(normalize_rating(&rating)?)
        .execute(pool)
        .await?;
    }
    Ok(json!({ "message": "All album metrics successfully recalculated and cache invalidated" }))
}

pub async fn prune_albums(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let mut count = 0u64;
    loop {
        if let Some(handle) = handle {
            handle.progress(
                count as i64,
                count as i64 + 1,
                None,
                json!({ "count": count }),
            );
        }
        let result = sqlx::query(
            "DELETE FROM albums a WHERE a.cached_direct_media_count = 0 \
             AND NOT EXISTS (SELECT 1 FROM album_hierarchy h WHERE h.parent_album_id = a.id)",
        )
        .execute(pool)
        .await?;
        let affected = result.rows_affected();
        count += affected;
        if affected == 0 {
            break;
        }
    }
    Ok(json!({ "message": "Albums have been pruned successfully", "count": count }))
}

pub async fn transcode(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let rows = media_rows(state).await?;
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let mut transcoded = 0i64;
    let mut already = 0i64;
    let mut skipped = 0i64;
    let mut failed = 0i64;
    let targets = rows
        .iter()
        .filter(|row| {
            row.file_type == "video"
                || matches!(
                    crate::media::extension(&row.filename).as_str(),
                    "heic" | "heif"
                )
        })
        .collect::<Vec<_>>();
    let total = targets.len();
    for (index, row) in targets.into_iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                total as i64,
                Some(&row.filename),
                json!({
                    "transcoded": transcoded, "already_transcoded": already,
                    "skipped": skipped, "failed": failed
                }),
            );
        }
        let source = match resolve_media_path(state, &row.path) {
            Ok(path) => path,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let is_still = matches!(
            crate::media::extension(&row.filename).as_str(),
            "heic" | "heif"
        );
        let extension = if is_still { "jpg" } else { "mp4" };
        let target = state
            .inner
            .config
            .media_dir
            .join("transcoded")
            .join(format!("{}.{}", row.hash, extension));
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if target.exists() {
            let relative = target
                .strip_prefix(&state.inner.config.media_dir)
                .unwrap_or(&target)
                .to_string_lossy()
                .replace('\\', "/");
            sqlx::query("UPDATE media SET transcoded_path = $1 WHERE id = $2")
                .bind(&relative)
                .bind(row.id)
                .execute(pool)
                .await?;
            already += 1;
            continue;
        }
        let converted = if is_still {
            crate::media::transcode_heic(&source, &target).is_ok()
        } else {
            std::process::Command::new("ffmpeg")
                .args([
                    "-y",
                    "-loglevel",
                    "error",
                    "-i",
                    source.to_string_lossy().as_ref(),
                    "-c:v",
                    "libx264",
                    "-c:a",
                    "aac",
                    target.to_string_lossy().as_ref(),
                ])
                .status()
                .is_ok_and(|status| status.success())
        };
        if converted {
            let relative = target
                .strip_prefix(&state.inner.config.media_dir)
                .unwrap_or(&target)
                .to_string_lossy()
                .replace('\\', "/");
            sqlx::query("UPDATE media SET transcoded_path = $1 WHERE id = $2")
                .bind(&relative)
                .bind(row.id)
                .execute(pool)
                .await?;
            transcoded += 1;
        } else {
            failed += 1;
        }
    }
    Ok(json!({
        "transcoded": transcoded, "already_transcoded": already,
        "skipped": skipped, "failed": failed, "total": rows.len()
    }))
}

/// A 256-bit PDQ perceptual hash, stored as four big-endian 64-bit words.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PHash {
    words: [u64; 4],
}

#[allow(dead_code)]
impl PHash {
    pub fn to_hex(self) -> String {
        self.words
            .iter()
            .map(|word| format!("{word:016x}"))
            .collect()
    }

    pub fn from_hex(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let mut words = [0u64; 4];
        for (index, word) in words.iter_mut().enumerate() {
            *word = u64::from_str_radix(&value[index * 16..(index + 1) * 16], 16).ok()?;
        }
        Some(Self { words })
    }

    /// Horizontal mirroring is an exact XOR because odd-frequency DCT columns
    /// are antisymmetric and thresholded at zero.
    pub fn mirror(self) -> Self {
        Self {
            words: self.words.map(|word| word ^ 0xaaaa_aaaa_aaaa_aaaa),
        }
    }

    pub fn hamming(self, other: Self) -> u32 {
        self.words
            .iter()
            .zip(other.words.iter())
            .map(|(left, right)| (left ^ right).count_ones())
            .sum()
    }

    pub fn mirror_hamming(self, other: Self) -> u32 {
        self.hamming(other).min(self.mirror().hamming(other))
    }

    pub fn similarity_percent(distance: u32) -> f64 {
        let value = (1.0 - distance as f64 / 256.0) * 100.0;
        (value * 10.0).round() / 10.0
    }
}

fn line_is_bar(pixels: &[u8], reference: u8) -> bool {
    let min = *pixels.iter().min().unwrap_or(&0);
    let max = *pixels.iter().max().unwrap_or(&0);
    if max.saturating_sub(min) > 8 {
        return false;
    }
    let mut sorted = pixels.to_vec();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    median.abs_diff(reference) <= 6
}

fn median_u8(pixels: &[u8]) -> u8 {
    let mut sorted = pixels.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

/// Remove uniform letterbox/pillarbox bars before hashing.
fn trim_uniform_borders(grey: &image::GrayImage) -> image::GrayImage {
    let (width, height) = grey.dimensions();
    if width < 32 || height < 32 {
        return grey.clone();
    }
    let row = |y: u32| -> Vec<u8> { (0..width).map(|x| grey.get_pixel(x, y).0[0]).collect() };
    let column = |x: u32| -> Vec<u8> { (0..height).map(|y| grey.get_pixel(x, y).0[0]).collect() };
    let mut top = 0u32;
    let top_reference = median_u8(&row(0));
    while top < (height as f32 * 0.35) as u32 && line_is_bar(&row(top), top_reference) {
        top += 1;
    }
    let mut bottom = 0u32;
    let bottom_reference = median_u8(&row(height - 1));
    while bottom < (height as f32 * 0.35) as u32
        && line_is_bar(&row(height - 1 - bottom), bottom_reference)
    {
        bottom += 1;
    }
    let mut left = 0u32;
    let left_reference = median_u8(&column(0));
    while left < (width as f32 * 0.35) as u32 && line_is_bar(&column(left), left_reference) {
        left += 1;
    }
    let mut right = 0u32;
    let right_reference = median_u8(&column(width - 1));
    while right < (width as f32 * 0.35) as u32
        && line_is_bar(&column(width - 1 - right), right_reference)
    {
        right += 1;
    }
    if top < 2 {
        top = 0;
    }
    if bottom < 2 {
        bottom = 0;
    }
    if left < 2 {
        left = 0;
    }
    if right < 2 {
        right = 0;
    }
    if top == 0 && bottom == 0 && left == 0 && right == 0 {
        return grey.clone();
    }
    if width - left - right < width.max(96) / 3 || height - top - bottom < height.max(96) / 3 {
        return grey.clone();
    }
    image::imageops::crop_imm(grey, left, top, width - left - right, height - top - bottom)
        .to_image()
}

/// Compute the 256-bit PDQ hash of an encoded image.
pub fn pdq_hash(bytes: &[u8]) -> Option<PHash> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut grey = image::GrayImage::new(width, height);
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = pixel[3] as f64 / 255.0;
        let red = pixel[0] as f64 * alpha + 255.0 * (1.0 - alpha);
        let green = pixel[1] as f64 * alpha + 255.0 * (1.0 - alpha);
        let blue = pixel[2] as f64 * alpha + 255.0 * (1.0 - alpha);
        let luma = (red * 0.299 + green * 0.587 + blue * 0.114).round() as u8;
        grey.put_pixel(x, y, image::Luma([luma]));
    }
    let max_side = width.max(height);
    if max_side > 512 {
        let scale = 512.0 / max_side as f64;
        let scaled_width = ((width as f64 * scale).round() as u32).max(1);
        let scaled_height = ((height as f64 * scale).round() as u32).max(1);
        grey = image::imageops::resize(
            &grey,
            scaled_width,
            scaled_height,
            image::imageops::FilterType::Triangle,
        );
    }
    let grey = trim_uniform_borders(&grey);
    let grey = image::imageops::resize(&grey, 64, 64, image::imageops::FilterType::Lanczos3);

    const N: usize = 64;
    let mut cosine = [[0.0f64; N]; N];
    for (k, row) in cosine.iter_mut().enumerate() {
        for (n, value) in row.iter_mut().enumerate() {
            *value =
                (std::f64::consts::PI * k as f64 * (2 * n + 1) as f64 / (2.0 * N as f64)).cos();
        }
    }
    let mut rows = [[0.0f64; N]; N];
    for (y, row) in rows.iter_mut().enumerate() {
        for (k, value) in row.iter_mut().enumerate() {
            let mut sum = 0.0;
            for (n, coefficient) in cosine[k].iter().enumerate() {
                sum += grey.get_pixel(n as u32, y as u32).0[0] as f64 * coefficient;
            }
            *value = sum;
        }
    }
    let mut dct = [[0.0f64; N]; N];
    for (k, out_row) in dct.iter_mut().enumerate() {
        for (l, value) in out_row.iter_mut().enumerate() {
            let mut sum = 0.0;
            for (n, row) in rows.iter().enumerate() {
                sum += row[k] * cosine[l][n];
            }
            *value = sum;
        }
    }

    let mut block = [[0.0f64; 16]; 16];
    for row in 0..16 {
        for column in 0..16 {
            // Block columns are horizontal frequencies (k), rows are vertical
            // frequencies (l), matching upstream's dct[1:17, 1:17] layout.
            block[row][column] = dct[column + 1][row + 1];
        }
    }
    let min = block
        .iter()
        .flat_map(|row| row.iter())
        .copied()
        .fold(f64::INFINITY, f64::min);
    let max = block
        .iter()
        .flat_map(|row| row.iter())
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    if max - min < 10.0 {
        return None;
    }
    let mut even_values = block
        .iter()
        .flat_map(|row| row.iter().enumerate())
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, value)| *value)
        .collect::<Vec<_>>();
    even_values.sort_by(|left, right| left.total_cmp(right));
    let median = even_values[even_values.len() / 2];

    let mut words = [0u64; 4];
    for (row_index, row) in block.iter().enumerate() {
        for (column_index, value) in row.iter().enumerate() {
            let bit = if column_index % 2 == 1 {
                *value > median
            } else {
                *value > 0.0
            };
            let bit_index = row_index * 16 + column_index;
            if bit {
                words[bit_index / 64] |= 1u64 << (63 - bit_index % 64);
            }
        }
    }
    Some(PHash { words })
}

pub async fn backfill_phashes(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let rows = media_rows(state).await?;
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let mut processed = 0i64;
    let mut hashed = 0i64;
    let mut failed = 0i64;
    for (index, row) in rows.iter().enumerate() {
        processed += 1;
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                rows.len() as i64,
                Some(&row.filename),
                json!({ "processed": processed, "hashed": hashed, "failed": failed }),
            );
        }
        let path = match resolve_media_path(state, &row.path) {
            Ok(path) => path,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        if let Some(hash) = pdq_hash(&bytes).map(PHash::to_hex) {
            sqlx::query("UPDATE media SET phash = $1 WHERE id = $2")
                .bind(hash)
                .bind(row.id)
                .execute(pool)
                .await?;
            hashed += 1;
        } else {
            failed += 1;
        }
    }
    Ok(json!({
        "running": false, "total": rows.len(), "processed": processed,
        "hashed": hashed, "failed": failed, "current_file": Value::Null,
        "error": Value::Null, "started_at": Value::Null, "finished_at": Value::Null
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdq_hash_is_stable_hex_and_mirror_consistent() {
        let mut image = image::RgbImage::new(32, 32);
        for y in 0..32u32 {
            for x in 0..32u32 {
                image.put_pixel(
                    x,
                    y,
                    image::Rgb([(x * 8) as u8, (y * 8) as u8, ((x + y) * 4) as u8]),
                );
            }
        }
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        let first = pdq_hash(&bytes).unwrap();
        assert_eq!(first, pdq_hash(&bytes).unwrap());
        let hex = first.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(first, PHash::from_hex(&hex).unwrap());
        assert_eq!(first.hamming(first), 0);
        assert_eq!(first.mirror().mirror(), first);
        assert_eq!(first.mirror().hamming(first), 128);
        assert_eq!(PHash::similarity_percent(0), 100.0);
    }

    #[test]
    fn mirrored_image_hashes_to_the_mirrored_phash() {
        let mut image = image::RgbImage::new(32, 32);
        for y in 0..32u32 {
            for x in 0..32u32 {
                image.put_pixel(
                    x,
                    y,
                    image::Rgb([(x * 9) as u8, (y * 7) as u8, ((x * y) % 251) as u8]),
                );
            }
        }
        let mut original = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut original),
                image::ImageFormat::Png,
            )
            .unwrap();
        let mirrored = image::imageops::flip_horizontal(&image);
        let mut flipped = Vec::new();
        mirrored
            .write_to(
                &mut std::io::Cursor::new(&mut flipped),
                image::ImageFormat::Png,
            )
            .unwrap();
        let hash = pdq_hash(&original).unwrap();
        assert_eq!(pdq_hash(&flipped).unwrap(), hash.mirror());
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    fn phash(words: [u64; 4]) -> PHash {
        PHash { words }
    }

    proptest! {
        #[test]
        fn exp_phash_hex_roundtrip(words in prop::array::uniform4(any::<u64>())) {
            let hash = phash(words);
            prop_assert_eq!(PHash::from_hex(&hash.to_hex()), Some(hash));
        }

        #[test]
        fn exp_phash_hamming_self_is_zero(words in prop::array::uniform4(any::<u64>())) {
            let hash = phash(words);
            prop_assert_eq!(hash.hamming(hash), 0);
        }

        #[test]
        fn exp_phash_hamming_is_symmetric(
            left in prop::array::uniform4(any::<u64>()),
            right in prop::array::uniform4(any::<u64>())
        ) {
            let left = phash(left);
            let right = phash(right);
            prop_assert_eq!(left.hamming(right), right.hamming(left));
        }

        // Counterexample by inspection: all-ones vs all-zeros words have distance 256.
        #[test]
        fn exp_phash_hamming_is_at_most_256(
            left in prop::array::uniform4(any::<u64>()),
            right in prop::array::uniform4(any::<u64>())
        ) {
            let left = phash(left);
            let right = phash(right);
            prop_assert!(left.hamming(right) <= 256);
        }
    }
}
