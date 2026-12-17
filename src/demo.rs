use crate::error::{AppError, AppResult};
use crate::media::{
    generate_video_thumbnail, image_dimensions, load_image, media_type, probe_video,
};
use crate::models::{Media, MediaResponse, Tag};
use crate::settings::Settings;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;
use walkdir::WalkDir;

pub fn load_settings(data_dir: &Path) -> AppResult<Settings> {
    let path = data_dir.join("settings.json");
    if path.exists() {
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        return Ok(serde_json::from_value(value)?);
    }
    let settings = Settings::default();
    if let Err(error) = save_settings(data_dir, &settings) {
        eprintln!(
            "warning: could not save default settings to {} ({error}); continuing with in-memory defaults",
            data_dir.join("settings.json").display()
        );
    }
    Ok(settings)
}

pub fn save_settings(data_dir: &Path, settings: &Settings) -> AppResult<()> {
    let path = data_dir.join("settings.json");
    let temp = data_dir.join("settings.json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(settings)?)?;
    std::fs::rename(temp, path)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct DemoItem {
    pub media: Media,
    pub source_path: PathBuf,
    pub tags: Vec<Tag>,
}

impl DemoItem {
    pub fn response(&self) -> MediaResponse {
        MediaResponse::from_media(self.media.clone(), self.tags.clone(), false)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DemoJobStatus {
    pub running: bool,
    pub current: usize,
    pub total: usize,
    pub current_file: Option<String>,
    pub generated: usize,
    pub skipped: usize,
    pub failed: usize,
    pub deleted: usize,
    pub orphans_deleted: usize,
    pub result: Option<Value>,
    pub error: Option<String>,
}

#[derive(Clone, Default)]
pub struct DemoJobs {
    inner: Arc<Mutex<BTreeMap<String, DemoJobStatus>>>,
}

impl DemoJobs {
    fn start(&self, name: &str, total: usize) -> bool {
        let mut jobs = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if jobs
            .get("generate_missing_thumbnails")
            .is_some_and(|status| status.running)
            || jobs
                .get("regenerate_all_thumbnails")
                .is_some_and(|status| status.running)
        {
            return false;
        }
        jobs.insert(
            name.to_owned(),
            DemoJobStatus {
                running: true,
                total,
                ..DemoJobStatus::default()
            },
        );
        true
    }

    fn update(&self, name: &str, update: impl FnOnce(&mut DemoJobStatus)) {
        let mut jobs = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(status) = jobs.get_mut(name) {
            update(status);
        }
    }

    fn finish(&self, name: &str, result: Value) {
        self.update(name, |status| {
            status.running = false;
            status.current = status.total;
            status.current_file = None;
            status.result = Some(result);
        });
    }

    fn fail(&self, name: &str, error: String) {
        self.update(name, |status| {
            status.running = false;
            status.error = Some(error);
        });
    }

    pub fn get(&self, name: &str) -> Option<DemoJobStatus> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(name)
            .cloned()
    }

    pub fn all(&self) -> BTreeMap<String, DemoJobStatus> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[derive(Debug)]
pub struct DemoLibrary {
    root: PathBuf,
    original_root: PathBuf,
    data_dir: PathBuf,
    tags: std::sync::Mutex<crate::demo_tags::TagMap>,
    items: RwLock<Vec<DemoItem>>,
}

impl DemoLibrary {
    pub async fn scan(root: PathBuf, data_dir: PathBuf) -> AppResult<Self> {
        for name in ["original", "cache", "thumbnails", "transcoded"] {
            crate::config::ensure_dir(&root.join(name));
        }
        let original_root = root.join("original");
        let scan_root = original_root.clone();
        let media_root = root.clone();
        let tags = crate::demo_tags::load(&data_dir);
        let scan_tags = tags.clone();
        let items =
            tokio::task::spawn_blocking(move || scan_sync(&scan_root, &media_root, &scan_tags))
                .await
                .map_err(|error| AppError::Internal(error.to_string()))??;
        Ok(Self {
            root,
            original_root,
            data_dir,
            tags: std::sync::Mutex::new(tags),
            items: RwLock::new(items),
        })
    }

    pub async fn rescan(&self) -> AppResult<usize> {
        let scan_root = self.original_root.clone();
        let media_root = self.root.clone();
        let tags = crate::demo_tags::load(&self.data_dir);
        if let Ok(mut stored) = self.tags.lock() {
            *stored = tags.clone();
        }
        let items = tokio::task::spawn_blocking(move || scan_sync(&scan_root, &media_root, &tags))
            .await
            .map_err(|error| AppError::Internal(error.to_string()))??;
        let count = items.len();
        *self.items.write().await = items;
        Ok(count)
    }

    pub async fn regenerate_thumbnails(
        &self,
        regenerate_all: bool,
        jobs: &DemoJobs,
    ) -> AppResult<Value> {
        let job_name = if regenerate_all {
            "regenerate_all_thumbnails"
        } else {
            "generate_missing_thumbnails"
        };
        let items = self.items().await;
        if !jobs.start(job_name, items.len()) {
            return Err(AppError::Conflict(
                "Thumbnail maintenance is already running".into(),
            ));
        }

        let media_root = self.root.clone();
        let jobs_for_worker = jobs.clone();
        let job_name_for_worker = job_name.to_owned();
        let worker = tokio::task::spawn_blocking(move || {
            thumbnail_job_worker(
                &media_root,
                &items,
                regenerate_all,
                &jobs_for_worker,
                &job_name_for_worker,
            )
        })
        .await;
        let result = match worker {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                jobs.fail(job_name, error.to_string());
                return Err(error);
            }
            Err(error) => {
                let error = AppError::Internal(error.to_string());
                jobs.fail(job_name, error.to_string());
                return Err(error);
            }
        };

        if let Err(error) = self.rescan().await {
            jobs.fail(job_name, error.to_string());
            return Err(error);
        }
        jobs.finish(job_name, result.clone());
        Ok(result)
    }

    pub async fn items(&self) -> Vec<DemoItem> {
        self.items.read().await.clone()
    }

    pub async fn get(&self, id: i64) -> Option<DemoItem> {
        self.items
            .read()
            .await
            .iter()
            .find(|item| item.media.id == id)
            .cloned()
    }

    pub async fn replace(&self, item: DemoItem) {
        if let Ok(mut stored) = self.tags.lock() {
            stored.insert(item.media.hash.clone(), item.tags.clone());
            if let Err(error) = crate::demo_tags::save(&self.data_dir, &stored) {
                tracing::error!("failed to persist demo media tags: {error}");
            }
        }
        let mut items = self.items.write().await;
        if let Some(existing) = items
            .iter_mut()
            .find(|candidate| candidate.media.id == item.media.id)
        {
            *existing = item;
        }
    }
}

fn scan_sync(
    original_root: &Path,
    media_root: &Path,
    tags: &crate::demo_tags::TagMap,
) -> AppResult<Vec<DemoItem>> {
    let mut items = Vec::new();
    for entry in WalkDir::new(original_root).follow_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                eprintln!(
                    "warning: skipping unreadable media path {} ({error}); continuing scan",
                    error
                        .path()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| original_root.display().to_string())
                );
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some((file_type, mime_type)) = media_type(path.to_string_lossy().as_ref(), "") else {
            continue;
        };
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let hash = match hash_file(path) {
            Ok(hash) => hash,
            Err(_) => continue,
        };
        let relative = match path.strip_prefix(original_root) {
            Ok(relative) => relative,
            Err(_) => continue,
        };
        let relative_string = relative.to_string_lossy().replace('\\', "/");
        let source_relative = format!("original/{relative_string}");
        let filename = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("media")
            .to_owned();

        let (width, height, duration) = if file_type == "video" {
            match probe_video(path) {
                Ok(value) => value,
                Err(_) => continue,
            }
        } else {
            let dimensions = image_dimensions(path).ok();
            (
                dimensions.map(|(width, _)| width as i32),
                dimensions.map(|(_, height)| height as i32),
                None,
            )
        };

        let transcoded_path = find_transcoded(media_root, relative, &hash);
        let thumbnail_path = match find_thumbnail(media_root, &hash, path) {
            Some(relative) => Some(relative),
            None => generate_thumbnail(
                media_root,
                path,
                &hash,
                file_type,
                transcoded_path.as_deref(),
            ),
        };

        let uploaded_at = metadata
            .modified()
            .ok()
            .map(DateTime::<Utc>::from)
            .unwrap_or_else(Utc::now);
        items.push((
            relative_string.clone(),
            DemoItem {
                source_path: path.to_owned(),
                tags: tags.get(&hash).cloned().unwrap_or_default(),
                media: Media {
                    id: 0,
                    filename,
                    path: source_relative,
                    transcoded_path,
                    thumbnail_path,
                    hash,
                    file_type: file_type.to_owned(),
                    mime_type: mime_type.to_owned(),
                    file_size: metadata.len() as i64,
                    width,
                    height,
                    duration,
                    rating: "safe".into(),
                    star_rating: 0.0,
                    uploaded_at,
                    custom_date: uploaded_at,
                    is_shared: false,
                    share_uuid: None,
                    share_ai_metadata: false,
                    share_language: None,
                    source: None,
                    description: None,
                    parent_id: None,
                    parent_sort_position: None,
                },
            },
        ));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(items
        .into_iter()
        .enumerate()
        .map(|(index, (_, mut item))| {
            item.media.id = index as i64 + 1;
            item
        })
        .collect())
}

fn thumbnail_job_worker(
    media_root: &Path,
    items: &[DemoItem],
    regenerate_all: bool,
    jobs: &DemoJobs,
    job_name: &str,
) -> AppResult<Value> {
    let thumbnail_dir = media_root.join("thumbnails");
    let mut registered = HashSet::new();
    for item in items {
        if let Some(relative) = find_thumbnail(media_root, &item.media.hash, &item.source_path) {
            if let Ok(path) = media_root.join(relative).canonicalize() {
                registered.insert(path);
            }
        }
    }

    let mut deleted = 0;
    let mut orphans_deleted = 0;
    if thumbnail_dir.exists() {
        for entry in WalkDir::new(&thumbnail_dir).follow_links(false) {
            let entry = entry.map_err(|error| AppError::Io(error.into()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_owned());
            let should_delete = regenerate_all || !registered.contains(&canonical);
            if should_delete && std::fs::remove_file(path).is_ok() {
                deleted += 1;
                if !regenerate_all {
                    orphans_deleted += 1;
                }
            }
        }
    }

    jobs.update(job_name, |status| {
        status.deleted = deleted;
        status.orphans_deleted = orphans_deleted;
    });

    let generated = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let processed = AtomicUsize::new(0);
    let next = AtomicUsize::new(0);
    let workers = crate::media::thumbnail_worker_count().min(items.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= items.len() {
                    break;
                }
                let item = &items[index];
                if !regenerate_all
                    && find_thumbnail(media_root, &item.media.hash, &item.source_path).is_some()
                {
                    skipped.fetch_add(1, Ordering::Relaxed);
                } else if !item.source_path.is_file() {
                    failed.fetch_add(1, Ordering::Relaxed);
                } else if generate_thumbnail(
                    media_root,
                    &item.source_path,
                    &item.media.hash,
                    &item.media.file_type,
                    item.media.transcoded_path.as_deref(),
                )
                .is_some()
                {
                    generated.fetch_add(1, Ordering::Relaxed);
                } else {
                    failed.fetch_add(1, Ordering::Relaxed);
                }

                let done = processed.fetch_add(1, Ordering::Relaxed) + 1;
                jobs.update(job_name, |status| {
                    status.current = done;
                    status.current_file = Some(item.media.filename.clone());
                    status.generated = generated.load(Ordering::Relaxed);
                    status.skipped = skipped.load(Ordering::Relaxed);
                    status.failed = failed.load(Ordering::Relaxed);
                });
            });
        }
    });

    Ok(json!({
        "total": items.len(),
        "deleted": deleted,
        "orphans_deleted": orphans_deleted,
        "generated": generated.load(Ordering::Relaxed),
        "skipped": skipped.load(Ordering::Relaxed),
        "failed": failed.load(Ordering::Relaxed)
    }))
}

fn hash_file(path: &Path) -> AppResult<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Thumbnails are keyed strictly by content hash. A legacy filename-stem
/// fallback can attach a stale thumbnail to a different image (same stem,
/// different extension, or a replaced file), so it is deliberately excluded.
fn find_thumbnail(media_root: &Path, hash: &str, _source: &Path) -> Option<String> {
    let thumbnail_dir = media_root.join("thumbnails");
    for ext in ["jpg", "webp", "jpeg", "png"] {
        let path = thumbnail_dir.join(format!("{hash}.{ext}"));
        if path.is_file() {
            return path
                .strip_prefix(media_root)
                .ok()
                .map(|path| path.to_string_lossy().replace('\\', "/"));
        }
    }
    None
}

fn find_transcoded(media_root: &Path, relative: &Path, hash: &str) -> Option<String> {
    let transcoded_dir = media_root.join("transcoded");
    let mut candidates = Vec::new();
    for ext in ["mp4", "webm", "webp", "jpg"] {
        candidates.push(transcoded_dir.join(format!("{hash}.{ext}")));
        candidates.push(appended_extension(&transcoded_dir.join(relative), ext));
        candidates.push(transcoded_dir.join(relative).with_extension(ext));
    }
    for path in candidates {
        if path.is_file() {
            return path
                .strip_prefix(media_root)
                .ok()
                .map(|path| path.to_string_lossy().replace('\\', "/"));
        }
    }
    None
}

fn generate_thumbnail(
    media_root: &Path,
    source: &Path,
    hash: &str,
    file_type: &str,
    transcoded_path: Option<&str>,
) -> Option<String> {
    let thumbnail_dir = media_root.join("thumbnails");
    if std::fs::create_dir_all(&thumbnail_dir).is_err() {
        return None;
    }
    let thumbnail_path = thumbnail_dir.join(format!("{hash}.jpg"));
    let thumbnail_source = transcoded_path
        .and_then(|path| media_root.join(path).canonicalize().ok())
        .unwrap_or_else(|| source.to_owned());
    let result: AppResult<()> = if file_type == "video" {
        generate_video_thumbnail(&thumbnail_source, &thumbnail_path)
    } else {
        let image = load_image(&thumbnail_source).ok()?;
        let thumbnail = image.thumbnail(400, 400);
        thumbnail
            .save_with_format(&thumbnail_path, image::ImageFormat::Jpeg)
            .ok()?;
        Ok(())
    };
    if result.is_err() {
        return None;
    }
    thumbnail_path
        .strip_prefix(media_root)
        .ok()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
}

fn appended_extension(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".");
    name.push(extension);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn scan_sync_tolerates_missing_root() {
        let root =
            std::env::temp_dir().join(format!("blombooru-demo-missing-{}", uuid::Uuid::new_v4()));
        let items = scan_sync(
            &root.join("original"),
            &root,
            &crate::demo_tags::TagMap::new(),
        )
        .unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn scans_original_recursively_and_ignores_output_directories() {
        let root = std::env::temp_dir().join(format!("blombooru-demo-{}", uuid::Uuid::new_v4()));
        let original = root.join("original/nested");
        std::fs::create_dir_all(&original).unwrap();
        for name in ["cache", "thumbnails", "transcoded"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }

        let mut image = RgbImage::new(2, 2);
        image.put_pixel(0, 0, Rgb([255, 0, 0]));
        image.save(original.join("test.png")).unwrap();
        std::fs::write(root.join("cache/ignored.png"), b"not media").unwrap();

        let items = scan_sync(
            &root.join("original"),
            &root,
            &crate::demo_tags::TagMap::new(),
        )
        .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].media.path, "original/nested/test.png");
        assert!(items[0].media.thumbnail_path.is_some());
        assert!(root.join("thumbnails").is_dir());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn thumbnails_are_matched_by_hash_not_by_filename() {
        let root = std::env::temp_dir().join(format!("blombooru-thumb-{}", uuid::Uuid::new_v4()));
        let thumbnails = root.join("thumbnails");
        let original = root.join("original");
        std::fs::create_dir_all(&thumbnails).unwrap();
        std::fs::create_dir_all(&original).unwrap();
        let source = original.join("photo.png");
        std::fs::write(&source, b"not decoded here").unwrap();

        // A stale legacy thumbnail named after the file stem must not be used.
        std::fs::write(thumbnails.join("photo.jpg"), b"stale").unwrap();
        assert!(find_thumbnail(&root, "abc123", &source).is_none());

        std::fs::write(thumbnails.join("abc123.jpg"), b"correct").unwrap();
        assert_eq!(
            find_thumbnail(&root, "abc123", &source).as_deref(),
            Some("thumbnails/abc123.jpg")
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn thumbnail_job_removes_legacy_stem_thumbnails() {
        let root =
            std::env::temp_dir().join(format!("blombooru-thumbjob-{}", uuid::Uuid::new_v4()));
        let original = root.join("original");
        std::fs::create_dir_all(&original).unwrap();
        let mut image = RgbImage::new(4, 4);
        image.put_pixel(0, 0, Rgb([10, 20, 30]));
        image.save(original.join("picture.png")).unwrap();

        let items = scan_sync(&original, &root, &crate::demo_tags::TagMap::new()).unwrap();
        let legacy = root.join("thumbnails/picture.jpg");
        std::fs::write(&legacy, b"stale").unwrap();

        let jobs = DemoJobs::default();
        jobs.start("generate_missing_thumbnails", items.len());
        thumbnail_job_worker(&root, &items, false, &jobs, "generate_missing_thumbnails").unwrap();
        assert!(!legacy.exists(), "legacy stem thumbnail should be removed");

        std::fs::remove_dir_all(root).unwrap();
    }
}
