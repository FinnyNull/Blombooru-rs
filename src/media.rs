use crate::db;
use crate::error::{AppError, AppResult};
use crate::models::{Media, MediaResponse};
use crate::state::AppState;
use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use bytes::Bytes;
use image::ImageDecoder;
use image::ImageEncoder;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use tokio::fs;
use tower::ServiceExt;
use tower_http::services::ServeFile;

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff", "jxl", "heic", "heif", "avif",
];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "webm", "mov", "m4v", "mkv", "avi"];

pub fn sanitize_filename(filename: &str) -> String {
    let base = Path::new(filename)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("upload");
    let cleaned: String = base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if cleaned.is_empty() {
        "upload".into()
    } else {
        cleaned.chars().take(240).collect()
    }
}

pub fn extension(filename: &str) -> String {
    Path::new(filename)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_lowercase()
}

pub fn media_type(filename: &str, detected: &str) -> Option<(&'static str, &'static str)> {
    // Trust the sniffed content first: a file's extension can disagree with
    // what was actually uploaded.
    if let Some(kind) = canonical_mime(detected) {
        return Some(kind);
    }
    let ext = extension(filename);
    if ext == "gif" {
        return Some(("gif", "image/gif"));
    }
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Some(("image", mime_for_extension(&ext, "image/jpeg")));
    }
    if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        return Some(("video", mime_for_extension(&ext, "video/mp4")));
    }
    None
}

/// Map a detected MIME type to the media type/mime we can actually decode.
pub(crate) fn canonical_mime(mime: &str) -> Option<(&'static str, &'static str)> {
    match mime {
        "image/jpeg" => Some(("image", "image/jpeg")),
        "image/png" => Some(("image", "image/png")),
        "image/webp" => Some(("image", "image/webp")),
        "image/gif" => Some(("gif", "image/gif")),
        "image/bmp" => Some(("image", "image/bmp")),
        "image/tiff" => Some(("image", "image/tiff")),
        "image/jxl" => Some(("image", "image/jxl")),
        "image/heic" | "image/heif" => Some(("image", "image/heic")),
        "image/avif" => Some(("image", "image/avif")),
        "video/mp4" => Some(("video", "video/mp4")),
        "video/webm" => Some(("video", "video/webm")),
        "video/quicktime" => Some(("video", "video/quicktime")),
        "video/x-m4v" => Some(("video", "video/x-m4v")),
        "video/x-matroska" => Some(("video", "video/x-matroska")),
        "video/x-msvideo" => Some(("video", "video/x-msvideo")),
        _ => None,
    }
}

fn mime_for_extension(ext: &str, fallback: &'static str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "heic" | "heif" => "image/heic",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "m4v" => "video/x-m4v",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        _ => fallback,
    }
}

pub fn image_dimensions(path: &Path) -> image::ImageResult<(u32, u32)> {
    if extension(path.to_string_lossy().as_ref()) == "jxl" {
        let decoder = jxl_oxide::integration::JxlDecoder::new(File::open(path)?)?;
        return Ok(decoder.dimensions());
    }
    image::image_dimensions(path)
}

pub fn load_image(path: &Path) -> image::ImageResult<image::DynamicImage> {
    // The `image` crate cannot decode JPEG XL, so detect the container
    // signature or bare codestream regardless of the file name/extension.
    let mut header = [0u8; 12];
    let read = {
        let mut file = File::open(path).map_err(image::ImageError::IoError)?;
        std::io::Read::read(&mut file, &mut header).map_err(image::ImageError::IoError)?
    };
    let is_jxl =
        header[..read].starts_with(&[0xff, 0x0a]) || (read >= 8 && &header[4..8] == b"JXL ");
    if is_jxl {
        let bytes = std::fs::read(path).map_err(image::ImageError::IoError)?;
        let decoder = jxl_oxide::integration::JxlDecoder::new(std::io::Cursor::new(bytes))?;
        return image::DynamicImage::from_decoder(decoder);
    }
    image::ImageReader::open(path)
        .map_err(image::ImageError::IoError)?
        .with_guessed_format()
        .map_err(image::ImageError::IoError)?
        .decode()
}

/// A thumbnail produced while an upload was staged. Reusing it at commit
/// time avoids decoding the original image a second time.
#[derive(Debug, Clone)]
pub struct PreviewSource {
    pub thumbnail: PathBuf,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: Option<f64>,
}

/// Directory part of a client-supplied relative path (folder uploads). The
/// file name is sanitized separately, so this keeps only the folder segments
/// and drops anything that could escape the library.
pub(crate) fn relative_upload_dir(relative_path: &str) -> String {
    let mut segments: Vec<String> = Vec::new();
    for part in relative_path.split(['/', '\\']) {
        let part = part.trim();
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        let cleaned: String = part
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let cleaned = cleaned.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
        if !cleaned.is_empty() {
            segments.push(cleaned.chars().take(64).collect());
        }
    }
    // The last segment is the file name; the caller already sanitized it.
    segments.pop();
    // Drop library prefixes such as `original/Images/` so a path relative to
    // the media root does not nest inside the folder again.
    while segments.first().is_some_and(|first| {
        matches!(
            first.to_ascii_lowercase().as_str(),
            "original" | "images" | "video"
        )
    }) {
        segments.remove(0);
    }
    segments.truncate(6);
    segments.join("/")
}

fn original_relative_path(folder: &str, directory: &str, name: &str) -> String {
    if directory.is_empty() {
        format!("original/{folder}/{name}")
    } else {
        format!("original/{folder}/{directory}/{name}")
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn process_upload(
    state: &AppState,
    bytes: Bytes,
    filename: &str,
    relative_path: Option<&str>,
    rating: &str,
    tag_names: &[String],
    source: Option<&str>,
    description: Option<&str>,
    preview: Option<PreviewSource>,
) -> AppResult<MediaResponse> {
    let pool = state.pool()?;
    if bytes.is_empty() {
        return Err(AppError::BadRequest("Uploaded file is empty".into()));
    }
    if bytes.len() as u64 > state.inner.config.max_upload_mb * 1024 * 1024 {
        return Err(AppError::PayloadTooLarge);
    }
    let filename = sanitize_filename(filename);
    let detected = infer::get(&bytes)
        .map(|kind| kind.mime_type())
        .unwrap_or("application/octet-stream");
    let (file_type, mime_type) = media_type(&filename, detected)
        .ok_or_else(|| AppError::BadRequest("Unsupported media type".into()))?;
    let hash = hex::encode(Sha256::digest(&bytes));
    if db::find_media_by_hash(pool, &hash).await?.is_some() {
        return Err(AppError::Conflict("This media already exists".into()));
    }

    let rating = normalize_rating(rating)?;
    let ext = upload_extension(&filename, mime_type);
    // Keep the original's readable name under original/Images or original/Video.
    let folder = if file_type == "video" {
        "Video"
    } else {
        "Images"
    };
    let stem = Path::new(&filename)
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("media");
    let short_hash = hash.get(..12).unwrap_or(hash.as_str());
    // Folder uploads keep their folder structure instead of being flattened
    // into the root of Images/ or Video/.
    let directory = relative_path.map(relative_upload_dir).unwrap_or_default();
    let mut stored_name = format!("{stem}.{ext}");
    let mut original_rel = original_relative_path(folder, &directory, &stored_name);
    let mut original_path = state.inner.config.media_dir.join(&original_rel);
    let mut attempt = 0u32;
    while original_path.exists() {
        attempt += 1;
        let suffix = if attempt == 1 {
            short_hash.to_owned()
        } else {
            format!("{short_hash}-{attempt}")
        };
        stored_name = format!("{stem}-{suffix}.{ext}");
        original_rel = original_relative_path(folder, &directory, &stored_name);
        original_path = state.inner.config.media_dir.join(&original_rel);
    }
    if let Some(parent) = original_path.parent() {
        fs::create_dir_all(parent).await?;
    }
    fs::write(&original_path, &bytes).await?;

    let media_root = state.inner.config.media_dir.clone();
    let processing = match preview {
        Some(preview) => tokio::task::spawn_blocking({
            let file_type = file_type.to_owned();
            let file_hash = hash.clone();
            let media_root = media_root.clone();
            move || process_preview(&file_type, &media_root, &file_hash, &preview)
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?,
        None => tokio::task::spawn_blocking({
            let path = original_path.clone();
            let file_type = file_type.to_owned();
            let file_hash = hash.clone();
            let media_root = media_root.clone();
            move || process_file(&path, &file_type, &media_root, &file_hash)
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?,
    };

    let processing = match processing {
        Ok(value) => value,
        Err(error) => {
            let _ = fs::remove_file(&original_path).await;
            return Err(error);
        }
    };

    let result = finalize_media(
        state,
        &filename,
        &original_rel,
        &hash,
        file_type,
        mime_type,
        bytes.len() as i64,
        rating,
        source,
        description,
        tag_names,
        processing,
    )
    .await;

    match result {
        Ok(media) => Ok(media),
        Err(error) => {
            // A concurrent upload of the same bytes can commit the same
            // hash after this request wrote the file. Only clean up when no
            // row references the file we just wrote.
            if let Ok(Some(_)) = db::find_media_by_hash(pool, &hash).await {
                return Err(AppError::Conflict("This media already exists".into()));
            }
            let _ = fs::remove_file(&original_path).await;
            Err(error)
        }
    }
}

/// Register a file that already lives inside the library, without copying or
/// moving it. Only the thumbnail is written, under `thumbnails/`.
#[allow(clippy::too_many_arguments)]
pub async fn import_existing(
    state: &AppState,
    source_path: &Path,
    filename: &str,
    rating: &str,
    tag_names: &[String],
    source: Option<&str>,
    description: Option<&str>,
    preview: Option<PreviewSource>,
) -> AppResult<MediaResponse> {
    let pool = state.pool()?;
    let media_root = state.inner.media_root.clone();
    let path = source_path.canonicalize().map_err(|_| AppError::NotFound)?;
    if !path.starts_with(&media_root) || !path.is_file() {
        return Err(AppError::Forbidden);
    }
    let filename = sanitize_filename(filename);
    let (file_type, mime_type) = media_type(&filename, "")
        .ok_or_else(|| AppError::BadRequest("Unsupported media type".into()))?;
    let file_size = tokio::fs::metadata(&path).await?.len() as i64;
    let original_rel = path
        .strip_prefix(&media_root)
        .unwrap_or(&path)
        .to_string_lossy()
        .replace('\\', "/");
    // The admin scan just hashed this file; reuse that result instead of
    // reading the whole original a second time.
    let data_dir = state.inner.config.data_dir.clone();
    let stamp = crate::hash_index::file_stamp(&path);
    let cached = {
        let index = crate::hash_index::HashIndex::load(&data_dir);
        stamp
            .and_then(|(size, mtime)| index.lookup(&original_rel, size, mtime))
            .map(str::to_owned)
    };
    let hash = match cached {
        Some(hash) => hash,
        None => {
            let hash = tokio::task::spawn_blocking({
                let path = path.clone();
                move || crate::hash_index::sha256_file(&path)
            })
            .await
            .map_err(|error| AppError::Internal(error.to_string()))?
            .map_err(|error| AppError::Internal(format!("Unable to hash media: {error}")))?;
            if let Some((size, mtime)) = stamp {
                let mut index = crate::hash_index::HashIndex::load(&data_dir);
                index.insert(original_rel.clone(), size, mtime, hash.clone());
                index.save(&data_dir);
            }
            hash
        }
    };
    if db::find_media_by_hash(pool, &hash).await?.is_some() {
        return Err(AppError::Conflict("This media already exists".into()));
    }
    let rating = normalize_rating(rating)?;

    let thumb_root = state.inner.config.media_dir.clone();
    let processing = match preview {
        Some(preview) => tokio::task::spawn_blocking({
            let file_type = file_type.to_owned();
            let file_hash = hash.clone();
            let media_root = thumb_root.clone();
            move || process_preview(&file_type, &media_root, &file_hash, &preview)
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?,
        None => tokio::task::spawn_blocking({
            let path = path.clone();
            let file_type = file_type.to_owned();
            let file_hash = hash.clone();
            let media_root = thumb_root.clone();
            move || process_file(&path, &file_type, &media_root, &file_hash)
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?,
    };
    let processing = processing?;

    finalize_media(
        state,
        &filename,
        &original_rel,
        &hash,
        file_type,
        mime_type,
        file_size,
        rating,
        source,
        description,
        tag_names,
        processing,
    )
    .await
}

/// Write the thumbnail/transcoded files and the media row. Shared by uploads
/// (which just wrote a new original) and in-place imports (which keep the
/// original exactly where the user put it).
#[allow(clippy::too_many_arguments)]
async fn finalize_media(
    state: &AppState,
    filename: &str,
    original_rel: &str,
    hash: &str,
    file_type: &str,
    mime_type: &str,
    file_size: i64,
    rating: &str,
    source: Option<&str>,
    description: Option<&str>,
    tag_names: &[String],
    processing: ProcessedFile,
) -> AppResult<MediaResponse> {
    let pool = state.pool()?;
    let thumbnail_rel = processing.thumbnail_path;
    let thumbnail_cleanup = thumbnail_rel.clone();
    let transcoded_rel = processing.transcoded_path;
    let transcoded_cleanup = transcoded_rel.clone();
    let tags = db::get_or_create_tags(pool, tag_names).await?;
    let result: AppResult<MediaResponse> = async {
        let mut tx = pool.begin().await?;
        let media = sqlx::query_as::<_, Media>(
            "INSERT INTO media (filename, path, thumbnail_path, transcoded_path, hash, file_type, mime_type, file_size, width, height, \
             duration, rating, source, description) VALUES ($1, $2, $3, $4, $5, $6::media_type_enum, $7, $8, $9, $10, $11, \
             $12::rating_enum, $13, $14) RETURNING id, filename, path, transcoded_path, thumbnail_path, hash, \
             file_type::text AS file_type, mime_type, file_size, width, height, duration, rating::text AS rating, star_rating, \
             uploaded_at, custom_date, is_shared, share_uuid, share_ai_metadata, share_language, source, description, \
             parent_id, parent_sort_position",
        )
        .bind(filename)
        .bind(original_rel)
        .bind(&thumbnail_rel)
        .bind(&transcoded_rel)
        .bind(hash)
        .bind(file_type)
        .bind(mime_type)
        .bind(file_size)
        .bind(processing.width)
        .bind(processing.height)
        .bind(processing.duration)
        .bind(rating)
        .bind(source)
        .bind(description)
        .fetch_one(&mut *tx)
        .await?;

        for tag in &tags {
            sqlx::query(
                "INSERT INTO media_tags (media_id, tag_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(media.id)
            .bind(tag.id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("UPDATE tags SET post_count = (SELECT count(*) FROM media_tags WHERE tag_id = tags.id) WHERE id = ANY($1)")
            .bind(tags.iter().map(|tag| tag.id).collect::<Vec<_>>())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if media.file_type == "image" {
            let state = state.clone();
            let media = media.clone();
            tokio::spawn(async move {
                crate::routes::media::prewarm_renditions(&state, &media).await;
            });
        }
        Ok(MediaResponse::from_media(media, tags, false))
    }
    .await;

    if result.is_err() {
        // Another row may already own this hash (a concurrent upload won the
        // race); the thumbnail is shared by content, so leave it alone.
        let owned = matches!(db::find_media_by_hash(pool, hash).await, Ok(Some(_)));
        if !owned {
            if let Some(thumbnail) = thumbnail_cleanup {
                let _ = fs::remove_file(state.inner.config.media_dir.join(thumbnail)).await;
            }
            if let Some(transcoded) = transcoded_cleanup {
                let _ = fs::remove_file(state.inner.config.media_dir.join(transcoded)).await;
            }
        }
    }
    result
}

struct ProcessedFile {
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<f64>,
    thumbnail_path: Option<String>,
    transcoded_path: Option<String>,
}

/// Encode a dynamic image as AVIF. The `image` crate is built with the rayon
/// feature so ravif spreads the encode across several cores; speed 9 keeps
/// full-size downloads near a second while still beating JPEG on size.
pub(crate) fn encode_avif(image: &image::DynamicImage, quality: u8) -> AppResult<Vec<u8>> {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut out = Vec::new();
    image::codecs::avif::AvifEncoder::new_with_speed_quality(&mut out, 9, quality)
        .write_image(rgba.as_raw(), width, height, image::ColorType::Rgba8.into())
        .map_err(|error| AppError::Internal(format!("Unable to encode AVIF: {error}")))?;
    Ok(out)
}

/// Encode a dynamic image as lossy WebP using the bundled libwebp.
pub(crate) fn encode_webp(image: &image::DynamicImage, quality: f32) -> AppResult<Vec<u8>> {
    let encoded = match image {
        image::DynamicImage::ImageRgb8(buffer) => webp::Encoder::new(
            buffer.as_raw(),
            webp::PixelLayout::Rgb,
            buffer.width(),
            buffer.height(),
        )
        .encode(quality),
        image::DynamicImage::ImageRgba8(buffer) => webp::Encoder::new(
            buffer.as_raw(),
            webp::PixelLayout::Rgba,
            buffer.width(),
            buffer.height(),
        )
        .encode(quality),
        other => {
            let rgba = other.to_rgba8();
            let (width, height) = rgba.dimensions();
            webp::Encoder::new(rgba.as_raw(), webp::PixelLayout::Rgba, width, height)
                .encode(quality)
        }
    };
    Ok(encoded.to_vec())
}

/// Number of parallel workers used for batch thumbnail generation.
pub(crate) fn thumbnail_worker_count() -> usize {
    4
}

/// Write a 400 px WebP thumbnail, preserving alpha and discarding metadata.
pub(crate) fn write_thumbnail_webp(image: &image::DynamicImage, target: &Path) -> AppResult<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let thumbnail = image.thumbnail(400, 400);
    std::fs::write(target, encode_webp(&thumbnail, 85.0)?)?;
    Ok(())
}

/// Convert a HEIC/HEIF/AVIF still image into a universally readable JPEG.
/// `heif-convert` (libheif-examples on Debian) is preferred; ffmpeg with libheif support is
/// the fallback.
pub fn transcode_heic(source: &Path, target: &Path) -> AppResult<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let heif_ok = Command::new("heif-convert")
        .arg(source)
        .arg(target)
        .status()
        .is_ok_and(|status| status.success());
    let ffmpeg_ok = if heif_ok {
        false
    } else {
        Command::new("ffmpeg")
            .arg("-y")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(source)
            .arg("-q:v")
            .arg("2")
            .arg(target)
            .status()
            .is_ok_and(|status| status.success())
    };
    if heif_ok || ffmpeg_ok {
        // heif-convert appends `-1`, `-2`, ... when the file holds multiple
        // images; adopt the first one as the requested output and drop the
        // rest. Single-image files write the target directly.
        if !target.exists() {
            if let (Some(stem), Some(ext)) = (
                target.file_stem().and_then(|value| value.to_str()),
                target.extension().and_then(|value| value.to_str()),
            ) {
                let first = target.with_file_name(format!("{stem}-1.{ext}"));
                if first.exists() {
                    let _ = std::fs::rename(&first, target);
                }
                for index in 2..=16 {
                    let extra = target.with_file_name(format!("{stem}-{index}.{ext}"));
                    let _ = std::fs::remove_file(extra);
                }
            }
        }
        if target.exists() {
            return Ok(());
        }
    }
    Err(AppError::BadRequest(
        "HEIC/HEIF/AVIF decoding requires heif-convert (libheif-examples) or ffmpeg with HEIF support".into(),
    ))
}

fn process_heic(path: &Path, media_root: &Path, hash: &str) -> AppResult<ProcessedFile> {
    let transcoded = media_root.join("transcoded").join(format!("{hash}.jpg"));
    transcode_heic(path, &transcoded)?;
    let image = load_image(&transcoded)
        .map_err(|error| AppError::BadRequest(format!("Invalid HEIC/HEIF/AVIF image: {error}")))?;
    let width = i32::try_from(image.width()).ok();
    let height = i32::try_from(image.height()).ok();
    let thumb_path = media_root.join("thumbnails").join(format!("{hash}.webp"));
    write_thumbnail_webp(&image, &thumb_path)?;
    let relative = |target: &Path| {
        target
            .strip_prefix(media_root)
            .unwrap_or(target)
            .to_string_lossy()
            .replace('\\', "/")
    };
    Ok(ProcessedFile {
        width,
        height,
        duration: None,
        thumbnail_path: Some(relative(&thumb_path)),
        transcoded_path: Some(relative(&transcoded)),
    })
}

fn process_file(
    path: &Path,
    file_type: &str,
    media_root: &Path,
    hash: &str,
) -> AppResult<ProcessedFile> {
    if file_type == "video" {
        return process_video(path, media_root, hash);
    }
    if matches!(
        extension(path.to_string_lossy().as_ref()).as_str(),
        "heic" | "heif" | "avif"
    ) {
        return process_heic(path, media_root, hash);
    }
    let image = load_image(path)
        .map_err(|error| AppError::BadRequest(format!("Invalid image: {error}")))?;
    let width = i32::try_from(image.width()).ok();
    let height = i32::try_from(image.height()).ok();
    let thumb_path = media_root.join("thumbnails").join(format!("{hash}.webp"));
    write_thumbnail_webp(&image, &thumb_path)?;
    let relative = thumb_path.strip_prefix(media_root).unwrap_or(&thumb_path);
    Ok(ProcessedFile {
        width,
        height,
        duration: None,
        thumbnail_path: Some(relative.to_string_lossy().replace('\\', "/")),
        transcoded_path: None,
    })
}

/// Finish an upload using the thumbnail that was already produced while the
/// file was staged. Encoding a 400 px preview to WebP is far cheaper than
/// decoding a 15+ megapixel original a second time.
fn process_preview(
    file_type: &str,
    media_root: &Path,
    hash: &str,
    preview: &PreviewSource,
) -> AppResult<ProcessedFile> {
    let directory = media_root.join("thumbnails");
    std::fs::create_dir_all(&directory)?;
    let target = if file_type == "video" {
        directory.join(format!("{hash}.jpg"))
    } else {
        directory.join(format!("{hash}.webp"))
    };
    if file_type == "video" {
        std::fs::copy(&preview.thumbnail, &target)?;
    } else {
        let image = load_image(&preview.thumbnail)
            .map_err(|error| AppError::BadRequest(format!("Invalid preview image: {error}")))?;
        write_thumbnail_webp(&image, &target)?;
    }
    let relative = target.strip_prefix(media_root).unwrap_or(&target);
    Ok(ProcessedFile {
        width: preview.width,
        height: preview.height,
        duration: preview.duration,
        thumbnail_path: Some(relative.to_string_lossy().replace('\\', "/")),
        transcoded_path: None,
    })
}

fn process_video(path: &Path, media_root: &Path, hash: &str) -> AppResult<ProcessedFile> {
    let (width, height, duration) = probe_video(path)?;
    let thumb_path = media_root.join("thumbnails").join(format!("{hash}.jpg"));
    if let Some(parent) = thumb_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let thumbnail_path = if generate_video_thumbnail(path, &thumb_path).is_ok() {
        let relative = thumb_path.strip_prefix(media_root).unwrap_or(&thumb_path);
        Some(relative.to_string_lossy().replace('\\', "/"))
    } else {
        None
    };
    Ok(ProcessedFile {
        width,
        height,
        duration,
        thumbnail_path,
        transcoded_path: None,
    })
}

pub(crate) fn probe_video(path: &Path) -> AppResult<(Option<i32>, Option<i32>, Option<f64>)> {
    let probe = Command::new("ffprobe")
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
        .map_err(|error| {
            AppError::Internal(format!("ffprobe is required for video uploads: {error}"))
        })?;
    if !probe.status.success() {
        return Err(AppError::BadRequest("Invalid or unsupported video".into()));
    }
    let json: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
    let stream = &json["streams"][0];
    let width = stream["width"]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok());
    let height = stream["height"]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok());
    let duration = stream["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok());
    Ok((width, height, duration))
}

pub(crate) fn generate_video_thumbnail(path: &Path, thumb_path: &Path) -> AppResult<()> {
    if let Some(parent) = thumb_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let status = Command::new("ffmpeg")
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
            thumb_path.to_str().unwrap_or(""),
        ])
        .status()
        .map_err(|error| {
            AppError::Internal(format!("ffmpeg is required for video uploads: {error}"))
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(AppError::BadRequest(
            "Unable to generate video thumbnail".into(),
        ))
    }
}

/// Extension an upload is stored under. A filename extension is kept only when
/// it is media we can decode; otherwise derive it from the sniffed MIME type so
/// the stored name never carries an unrelated extension such as `.html`.
pub(crate) fn upload_extension(filename: &str, mime_type: &str) -> &'static str {
    // Prefer the extension implied by the detected MIME type over the name the
    // client sent, so a renamed file is stored with its real format.
    if let Some(ext) = extension_for_mime(mime_type) {
        return ext;
    }
    let ext = extension(filename);
    if let Some(known) = IMAGE_EXTENSIONS
        .iter()
        .chain(VIDEO_EXTENSIONS.iter())
        .find(|known| **known == ext.as_str())
    {
        return known;
    }
    "bin"
}

fn extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" => Some("bmp"),
        "image/tiff" => Some("tiff"),
        "image/jxl" => Some("jxl"),
        "image/heic" | "image/heif" => Some("heic"),
        "image/avif" => Some("avif"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/quicktime" => Some("mov"),
        "video/x-m4v" => Some("m4v"),
        "video/x-matroska" => Some("mkv"),
        "video/x-msvideo" => Some("avi"),
        _ => None,
    }
}

pub fn normalize_rating(rating: &str) -> AppResult<&'static str> {
    match rating.to_lowercase().as_str() {
        "safe" => Ok("safe"),
        "questionable" => Ok("questionable"),
        "explicit" => Ok("explicit"),
        _ => Err(AppError::BadRequest("Invalid rating".into())),
    }
}

/// Regenerate the cached thumbnail after a media file is replaced.
pub fn regenerate_thumbnail(state: &AppState, hash: &str, bytes: &Bytes) -> Option<String> {
    let image = image::load_from_memory(bytes).ok()?;
    let directory = state.inner.config.media_dir.join("thumbnails");
    std::fs::create_dir_all(&directory).ok()?;
    let target = directory.join(format!("{hash}.webp"));
    write_thumbnail_webp(&image, &target).ok()?;
    // Drop thumbnails written by older versions.
    let _ = std::fs::remove_file(directory.join(format!("{hash}.jpg")));
    let _ = std::fs::remove_file(directory.join(format!("{hash}.avif")));
    Some(
        target
            .strip_prefix(&state.inner.media_root)
            .unwrap_or(&target)
            .to_string_lossy()
            .replace('\\', "/"),
    )
}

pub fn normalize_category(category: &str) -> AppResult<&'static str> {
    match category.to_lowercase().as_str() {
        "general" => Ok("general"),
        "artist" => Ok("artist"),
        "character" => Ok("character"),
        "copyright" => Ok("copyright"),
        "meta" => Ok("meta"),
        _ => Err(AppError::BadRequest("Invalid tag category".into())),
    }
}

pub async fn serve_file(path: PathBuf) -> Response {
    let Ok(request) = Request::builder().body(Body::empty()) else {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
        return response;
    };
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => {
            let (parts, body) = response.into_parts();
            Response::from_parts(parts, Body::new(body))
        }
        Err(_) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
            response
        }
    }
}

pub fn resolve_media_path(state: &AppState, relative: &str) -> AppResult<PathBuf> {
    let root = state.inner.media_root.clone();
    let path = root.join(relative);
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(&root) {
        return Err(AppError::Forbidden);
    }
    Ok(canonical)
}

fn stripped_image_format(ext: &str) -> Option<image::ImageFormat> {
    match ext {
        "jpg" | "jpeg" => Some(image::ImageFormat::Jpeg),
        "png" => Some(image::ImageFormat::Png),
        "webp" => Some(image::ImageFormat::WebP),
        _ => None,
    }
}

/// Write freshly encoded bytes to a temporary file in the target's directory,
/// then atomically rename it into place so concurrent readers never observe a
/// partially written rendition. On failure the temporary file is removed and
/// the error is propagated instead of leaving a damaged cache entry behind.
async fn write_stripped_atomically(target: &Path, bytes: &[u8]) -> AppResult<()> {
    let parent = target
        .parent()
        .ok_or_else(|| AppError::Internal("Invalid stripped path".into()))?;
    fs::create_dir_all(parent).await?;
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AppError::Internal("Invalid stripped path".into()))?;
    let temp = parent.join(format!("{name}.tmp-{}", uuid::Uuid::new_v4()));
    let result = async {
        fs::write(&temp, bytes).await?;
        fs::rename(&temp, target).await?;
        Ok::<_, AppError>(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&temp).await;
    }
    result
}

/// Resolve the bytes that may be served for a shared media item.
///
/// When the owner has disabled sharing of embedded metadata, never hand out the
/// original file (it can contain EXIF/XMP prompts, location, generator data,
/// etc.). Instead, create and cache a clean re-encoded copy.
pub async fn shared_file_path(state: &AppState, media: &Media) -> AppResult<PathBuf> {
    let original = resolve_media_path(state, &media.path)?;
    if media.share_ai_metadata {
        return Ok(original);
    }

    let ext = extension(&media.path);
    let root = state.inner.config.media_dir.canonicalize()?;
    let stripped = root
        .join("stripped")
        .join(format!("{}.{}", media.hash, ext));
    if stripped.exists() {
        return Ok(stripped);
    }

    if let Some(format) = stripped_image_format(&ext) {
        let bytes = tokio::task::spawn_blocking({
            let original = original.clone();
            move || -> AppResult<Vec<u8>> {
                let image = load_image(&original)
                    .map_err(|error| AppError::BadRequest(format!("Invalid image: {error}")))?;
                let mut bytes = Vec::new();
                image
                    .write_to(&mut Cursor::new(&mut bytes), format)
                    .map_err(|error| {
                        AppError::Internal(format!("Unable to strip image metadata: {error}"))
                    })?;
                Ok(bytes)
            }
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))??;
        write_stripped_atomically(&stripped, &bytes).await?;
    } else if media.file_type == "video" || ext == "gif" {
        let input = original.to_string_lossy().into_owned();
        let output = stripped.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || -> AppResult<()> {
            let status = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-loglevel",
                    "error",
                    "-i",
                    &input,
                    "-map_metadata",
                    "-1",
                    "-map_chapters",
                    "-1",
                    "-c",
                    "copy",
                    &output,
                ])
                .status()
                .map_err(|error| {
                    AppError::Internal(format!(
                        "ffmpeg is required to strip media metadata: {error}"
                    ))
                })?;
            if !status.success() {
                return Err(AppError::Internal("Unable to strip media metadata".into()));
            }
            Ok(())
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))??;
    } else if media.file_type == "image" {
        // Formats the image crate cannot rewrite in place (JPEG XL, and any
        // HEIC/AVIF copy without a transcoded rendition) are decoded and
        // re-encoded as JPEG: the re-encode drops EXIF/XMP, and JPEG is the
        // form browsers can display.
        let source = media
            .transcoded_path
            .as_deref()
            .and_then(|relative| resolve_media_path(state, relative).ok())
            .unwrap_or_else(|| original.clone());
        let target = root.join("stripped").join(format!("{}.jpg", media.hash));
        if target.exists() {
            return Ok(target);
        }
        let bytes = tokio::task::spawn_blocking(move || -> AppResult<Vec<u8>> {
            let image = load_image(&source)
                .map_err(|error| AppError::BadRequest(format!("Invalid image: {error}")))?;
            let rgb = image.to_rgb8();
            let (width, height) = rgb.dimensions();
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92)
                .encode(rgb.as_raw(), width, height, image::ColorType::Rgb8.into())
                .map_err(|error| {
                    AppError::Internal(format!("Unable to strip image metadata: {error}"))
                })?;
            Ok(out)
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))??;
        write_stripped_atomically(&target, &bytes).await?;
        return Ok(target);
    } else {
        return Err(AppError::BadRequest(
            "This file type cannot be shared without its embedded metadata".into(),
        ));
    }

    Ok(stripped)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_media(
    state: &AppState,
    media_id: i64,
    rating: Option<&str>,
    star_rating: Option<f32>,
    tags: Option<&[String]>,
    source: Option<Option<&str>>,
    description: Option<Option<&str>>,
    parent_id: Option<Option<i64>>,
    custom_date: Option<Option<chrono::DateTime<chrono::Utc>>>,
) -> AppResult<MediaResponse> {
    let pool = state.pool()?;
    let existing = db::find_media(pool, media_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let rating = match rating {
        Some(value) => normalize_rating(value)?,
        None => existing.rating.as_str(),
    };

    let star_rating = match star_rating {
        Some(value) => {
            let in_range = (0.0..=5.0).contains(&value);
            let half_step = ((value * 2.0).round() - value * 2.0).abs() < 1e-4;
            if !in_range || !half_step {
                return Err(AppError::BadRequest(
                    "star_rating must be between 0 and 5 in 0.5 increments".into(),
                ));
            }
            value
        }
        None => existing.star_rating,
    };
    let new_tags = if let Some(names) = tags {
        db::set_media_tags(pool, media_id, names).await?
    } else {
        db::media_tags(pool, media_id).await?
    };
    // An omitted field keeps the stored value; an explicit JSON null clears it.
    let source = match source {
        Some(value) => value.map(str::to_owned),
        None => existing.source.clone(),
    };
    let description = match description {
        Some(value) => value.map(str::to_owned),
        None => existing.description.clone(),
    };
    let parent_id = match parent_id {
        Some(value) => value,
        None => existing.parent_id,
    };
    let parent_changed = parent_id != existing.parent_id;
    if parent_changed {
        if let Some(new_parent) = parent_id {
            if new_parent == media_id {
                return Err(AppError::BadRequest(
                    "A post cannot be its own parent".into(),
                ));
            }
            let parent = db::find_media(pool, new_parent)
                .await?
                .ok_or_else(|| AppError::BadRequest("Parent post not found".into()))?;
            if parent.parent_id.is_some() {
                return Err(AppError::BadRequest(
                    "The parent post is itself a child; hierarchies are two levels".into(),
                ));
            }
            if db::has_children(pool, media_id).await? {
                return Err(AppError::BadRequest(
                    "A post with children cannot become a child".into(),
                ));
            }
        }
    }
    let custom_date = match custom_date {
        Some(value) => value,
        None => Some(existing.custom_date),
    };
    sqlx::query(
        "UPDATE media SET rating = $1::rating_enum, star_rating = $2, source = $3, description = $4, \
         parent_id = $5, custom_date = $6, updated_at = now() WHERE id = $7",
    )
    .bind(rating)
    .bind(star_rating)
    .bind(source)
    .bind(description)
    .bind(parent_id)
    .bind(custom_date)
    .bind(media_id)
    .execute(pool)
    .await?;
    if parent_changed {
        // A moved post starts at the end of its new parent's order.
        sqlx::query("UPDATE media SET parent_sort_position = NULL WHERE id = $1")
            .bind(media_id)
            .execute(pool)
            .await?;
    }
    let media = db::find_media(pool, media_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let has_children = db::has_children(pool, media_id).await?;
    let mut response = MediaResponse::from_media(media, new_tags, has_children);
    response.child_count =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media WHERE parent_id = $1")
            .bind(media_id)
            .fetch_one(pool)
            .await? as usize;
    Ok(response)
}

pub async fn delete_media_files(state: &AppState, media: &Media) -> AppResult<()> {
    for relative in [
        Some(media.path.as_str()),
        media.thumbnail_path.as_deref(),
        media.transcoded_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(path) = resolve_media_path(state, relative) {
            let _ = fs::remove_file(path).await;
        }
    }
    // Drop cached resized variants for this media.
    let cache_dir = state.inner.config.media_dir.join("cache");
    if let Ok(mut entries) = tokio::fs::read_dir(&cache_dir).await {
        let prefix = format!("{}-", media.hash);
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
    // Shared (metadata-stripped) renditions are keyed by hash as well.
    let stripped_dir = state.inner.config.media_dir.join("stripped");
    if let Ok(mut entries) = tokio::fs::read_dir(&stripped_dir).await {
        let prefix = format!("{}.", media.hash);
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
    Ok(())
}

pub async fn load_tags_for_response(
    pool: &sqlx::PgPool,
    media: Vec<Media>,
) -> AppResult<Vec<MediaResponse>> {
    let ids = media.iter().map(|item| item.id).collect::<Vec<_>>();
    let tags = db::tags_for_media_ids(pool, &ids).await?;
    let mut children = std::collections::HashMap::new();
    if !ids.is_empty() {
        let rows = sqlx::query_as::<_, (i64,)>("SELECT DISTINCT parent_id FROM media WHERE parent_id = ANY($1) AND parent_id IS NOT NULL")
            .bind(&ids)
            .fetch_all(pool)
            .await?;
        for (id,) in rows {
            children.insert(id, true);
        }
    }
    let mut counts = std::collections::HashMap::new();
    if !ids.is_empty() {
        let rows = sqlx::query_as::<_, (i64, i64)>(
            "SELECT parent_id, count(*) FROM media WHERE parent_id = ANY($1) AND parent_id IS NOT NULL GROUP BY parent_id",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?;
        for (parent_id, count) in rows {
            counts.insert(parent_id, count as usize);
        }
    }
    Ok(media
        .into_iter()
        .map(|item| {
            let id = item.id;
            let has_children = children.contains_key(&id);
            let item_tags = tags.get(&id).cloned().unwrap_or_default();
            let mut response = MediaResponse::from_media(item, item_tags, has_children);
            response.child_count = counts.get(&id).copied().unwrap_or(0);
            response
        })
        .collect())
}

pub async fn detail_response(
    state: &AppState,
    media: Media,
) -> AppResult<crate::models::MediaDetailResponse> {
    let pool = state.pool()?;
    let tags = db::media_tags(pool, media.id).await?;
    let has_children = db::has_children(pool, media.id).await?;
    let hierarchy_ids = if let Some(parent_id) = media.parent_id {
        sqlx::query_scalar::<_, i64>("SELECT id FROM media WHERE id = $1 OR parent_id = $1 ORDER BY (id = $1) DESC, parent_sort_position NULLS LAST, id")
            .bind(parent_id)
            .fetch_all(pool)
            .await?
    } else {
        sqlx::query_scalar::<_, i64>("SELECT id FROM media WHERE parent_id = $1 ORDER BY parent_sort_position NULLS LAST, id")
            .bind(media.id)
            .fetch_all(pool)
            .await?
    };
    let mut hierarchy = Vec::new();
    for id in hierarchy_ids {
        if let Some(item) = db::find_media(pool, id).await? {
            let item_tags = db::media_tags(pool, id).await?;
            let item_children = db::has_children(pool, id).await?;
            hierarchy.push(MediaResponse::from_media(item, item_tags, item_children));
        }
    }
    let description_html = media
        .description
        .as_ref()
        .map(|text| format!("<p>{}</p>", html_escape(text)));
    let share_ai_metadata = media.share_ai_metadata;
    let child_count =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media WHERE parent_id = $1")
            .bind(media.id)
            .fetch_one(pool)
            .await? as usize;
    let mut media_response = MediaResponse::from_media(media, tags, has_children);
    media_response.child_count = child_count;
    Ok(crate::models::MediaDetailResponse {
        media: media_response,
        description_html,
        hierarchy,
        share_ai_metadata,
    })
}

pub fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    // Every (kind, mime) pair `media_type` can return, from `canonical_mime`,
    // the special `gif` branch, and `mime_for_extension`.
    const KNOWN_MEDIA_TYPES: &[(&str, &str)] = &[
        ("image", "image/jpeg"),
        ("image", "image/png"),
        ("image", "image/webp"),
        ("gif", "image/gif"),
        ("image", "image/bmp"),
        ("image", "image/tiff"),
        ("image", "image/jxl"),
        ("image", "image/heic"),
        ("image", "image/avif"),
        ("video", "video/mp4"),
        ("video", "video/webm"),
        ("video", "video/quicktime"),
        ("video", "video/x-m4v"),
        ("video", "video/x-matroska"),
        ("video", "video/x-msvideo"),
    ];

    const DETECTED_MIMES: &[&str] = &[
        "image/jpeg",
        "image/png",
        "image/webp",
        "image/gif",
        "image/bmp",
        "image/tiff",
        "image/jxl",
        "image/heic",
        "image/heif",
        "image/avif",
        "video/mp4",
        "video/webm",
        "video/quicktime",
        "video/x-m4v",
        "video/x-matroska",
        "video/x-msvideo",
        "application/octet-stream",
        "text/html",
        "",
    ];

    // IMAGE_EXTENSIONS + VIDEO_EXTENSIONS + the "bin" fallback.
    const ACCEPTED_EXTENSIONS: &[&str] = &[
        "jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff", "jxl", "heic", "heif", "avif",
        "mp4", "webm", "mov", "m4v", "mkv", "avi", "bin",
    ];

    fn exp_relative_path() -> impl Strategy<Value = String> {
        const ATOMS: &[&str] = &[
            "../",
            "..\\",
            "..",
            ".",
            "/",
            "\\",
            "//",
            "\\\\",
            "a",
            "b b",
            "c.d",
            "original/",
            "Images/",
            "Video/",
            "file.png",
            " ",
            "\0",
            "\r\n",
        ];
        prop_oneof![
            any::<String>(),
            prop::collection::vec(prop::sample::select(ATOMS), 0..=16)
                .prop_map(|atoms| atoms.into_iter().collect::<String>()),
        ]
    }

    proptest! {
        #[test]
        fn exp_sanitize_filename_is_safe(s in prop_oneof![any::<String>(), "\\PC*"]) {
            let out = sanitize_filename(&s);
            prop_assert!(!out.is_empty(), "empty result for {:?}", s);
            prop_assert!(
                out.chars().count() <= 240,
                "{} chars in {:?}",
                out.chars().count(),
                out
            );
            prop_assert!(out.len() <= 255, "{} bytes in {:?}", out.len(), out);
            for ch in out.chars() {
                prop_assert!(
                    !matches!(ch, '/' | '\\' | '\0' | '\r' | '\n'),
                    "unsafe character {:?} in {:?}",
                    ch,
                    out
                );
            }
        }

        #[test]
        fn exp_sanitize_filename_four_byte_emoji_byte_length(
            s in Just("\u{1F600}".repeat(240)),
        ) {
            let out = sanitize_filename(&s);
            prop_assert!(
                out.len() <= 255,
                "{} UTF-8 bytes in {:?}",
                out.len(),
                out
            );
        }

        #[test]
        fn exp_html_escape_has_no_raw_angle_brackets(s in prop_oneof![any::<String>(), "\\PC*"]) {
            let out = html_escape(&s);
            prop_assert!(!out.contains('<'));
            prop_assert!(!out.contains('>'));
        }

        #[test]
        fn exp_html_escape_every_ampersand_starts_an_entity(
            s in prop_oneof![any::<String>(), "\\PC*"],
        ) {
            let out = html_escape(&s);
            const ENTITIES: &[&str] = &["&amp;", "&lt;", "&gt;", "&quot;", "&#39;"];
            for (index, ch) in out.char_indices() {
                if ch == '&' {
                    prop_assert!(
                        ENTITIES.iter().any(|entity| out[index..].starts_with(entity)),
                        "unknown entity at byte {} in {:?}",
                        index,
                        out
                    );
                }
            }
        }

        #[test]
        fn exp_extension_has_no_path_separators(s in prop_oneof![any::<String>(), "\\PC*"]) {
            let out = extension(&s);
            prop_assert!(!out.contains('/'), "slash in extension {:?}", out);
            // On Unix a backslash is not a path separator and can survive in an
            // extension; on Windows (this crate's target) it always is one.
            if cfg!(windows) {
                prop_assert!(!out.contains('\\'), "backslash in extension {:?}", out);
            }
        }

        #[test]
        fn exp_media_type_uses_known_table(
            name in prop_oneof![any::<String>(), "\\PC*"],
            detected in prop_oneof![
                any::<String>(),
                prop::sample::select(DETECTED_MIMES).prop_map(|mime: &str| mime.to_string()),
            ],
        ) {
            match media_type(&name, &detected) {
                None => {}
                Some((kind, mime)) => prop_assert!(
                    KNOWN_MEDIA_TYPES.contains(&(kind, mime)),
                    "unexpected pair ({:?}, {:?})",
                    kind,
                    mime
                ),
            }
        }

        #[test]
        fn exp_normalize_rating_result_is_in_domain(s in prop_oneof![any::<String>(), "\\PC*"]) {
            if let Ok(rating) = normalize_rating(&s) {
                prop_assert!(
                    matches!(rating, "safe" | "questionable" | "explicit"),
                    "unexpected rating {:?}",
                    rating
                );
            }
        }

        #[test]
        fn exp_normalize_rating_case_and_whitespace(
            base in prop::sample::select(vec!["safe", "questionable", "explicit"]),
            flip in prop::collection::vec(any::<bool>(), 0..=16),
            pad in prop::sample::select(vec!["", " ", "  ", "\t", "\r\n"]),
        ) {
            let varied: String = base
                .chars()
                .enumerate()
                .map(|(index, ch)| {
                    if flip.get(index).copied().unwrap_or(false) {
                        ch.to_ascii_uppercase()
                    } else {
                        ch
                    }
                })
                .collect();
            let input = format!("{pad}{varied}{pad}");
            if let Ok(rating) = normalize_rating(&input) {
                prop_assert_eq!(rating, base, "input {:?}", input);
            }
        }

        #[test]
        fn exp_relative_upload_dir_stays_inside_library(s in exp_relative_path()) {
            let out = relative_upload_dir(&s);
            prop_assert!(!out.starts_with('/'), "leading slash in {:?}", out);
            prop_assert!(!out.contains('\\'), "backslash in {:?}", out);
            if !out.is_empty() {
                for segment in out.split('/') {
                    prop_assert!(!segment.is_empty(), "empty segment in {:?}", out);
                    prop_assert_ne!(segment, "..", "parent segment in {:?}", out);
                    prop_assert_ne!(segment, ".", "current-dir segment in {:?}", out);
                }
            }
            let joined = Path::new("library_root").join(&out);
            for component in joined.components() {
                prop_assert!(
                    !matches!(
                        component,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    ),
                    "escaping component in {:?}",
                    out
                );
            }
        }

        #[test]
        fn exp_upload_extension_is_known_lowercase_and_clean(
            name in prop_oneof![any::<String>(), "\\PC*"],
            mime in prop_oneof![
                any::<String>(),
                prop::sample::select(DETECTED_MIMES).prop_map(|mime: &str| mime.to_string()),
            ],
        ) {
            let ext = upload_extension(&name, &mime);
            prop_assert!(ACCEPTED_EXTENSIONS.contains(&ext), "unaccepted {:?}", ext);
            let lower = ext.to_lowercase();
            prop_assert_eq!(ext, lower.as_str(), "non-lowercase {:?}", ext);
            prop_assert!(!ext.contains('.'));
            prop_assert!(!ext.contains('/') && !ext.contains('\\'));
        }
    }
}
