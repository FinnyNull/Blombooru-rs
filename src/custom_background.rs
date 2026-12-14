//! Standalone custom background wallpapers (upstream v2.1.0).
//!
//! Wallpapers can either reference a media post (`media_id`) or an uploaded
//! standalone image (`uploaded_filename`) stored in `<data_dir>/custom_backgrounds`.
//! Uploaded files are validated, metadata-stripped (static images re-encoded)
//! and written atomically under a content-addressed `bg_<hex>.<ext>` name.

use crate::error::{AppError, AppResult};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use image::ImageEncoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const MAX_WALLPAPER_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_WALLPAPER_DIMENSION: u32 = 16_384;
pub const MAX_WALLPAPER_PIXELS: u64 = 64_000_000;
pub const MAX_ANIMATED_FRAMES: usize = 1000;

const ALLOWED_SIZES: [&str; 4] = ["cover", "contain", "tile", "auto"];
const BLOCKED_PREFIXES: [&[u8]; 5] = [b"<svg", b"<?xml", b"<!doctype", b"<html", b"<script"];

#[derive(Debug, Clone)]
pub struct StoredBackground {
    pub filename: String,
    pub size_bytes: usize,
}

pub fn backgrounds_dir(data_dir: &Path) -> PathBuf {
    let dir = data_dir.join("custom_backgrounds");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn is_valid_background_filename(filename: &str) -> bool {
    let Some(rest) = filename.strip_prefix("bg_") else {
        return false;
    };
    let Some((stem, ext)) = rest.rsplit_once('.') else {
        return false;
    };
    if !(16..=64).contains(&stem.len()) {
        return false;
    }
    if !stem
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    matches!(ext, "jpg" | "png" | "webp" | "gif" | "avif")
}

pub fn extension_for_format(format: image::ImageFormat) -> Option<&'static str> {
    match format {
        image::ImageFormat::Jpeg => Some("jpg"),
        image::ImageFormat::Png => Some("png"),
        image::ImageFormat::WebP => Some("webp"),
        image::ImageFormat::Gif => Some("gif"),
        image::ImageFormat::Avif => Some("avif"),
        _ => None,
    }
}

pub fn mime_for_filename(filename: &str) -> &'static str {
    match Path::new(filename).extension().and_then(|e| e.to_str()) {
        Some("jpg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("avif") => "image/avif",
        _ => "application/octet-stream",
    }
}

/// Resolve a validated wallpaper filename inside `custom_backgrounds`,
/// rejecting traversal, symlinks and non-regular files.
pub fn get_background_file_path(data_dir: &Path, filename: &str) -> Option<PathBuf> {
    if !is_valid_background_filename(filename) {
        return None;
    }
    let base = backgrounds_dir(data_dir).canonicalize().ok()?;
    let candidate = base.join(filename);
    let meta = std::fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let resolved = candidate.canonicalize().ok()?;
    (resolved.parent() == Some(base.as_path()) && resolved.is_file()).then_some(resolved)
}

pub fn background_version_token(filename: &str) -> String {
    if !is_valid_background_filename(filename) {
        return String::new();
    }
    let stem = filename
        .strip_prefix("bg_")
        .and_then(|rest| rest.rsplit_once('.').map(|(stem, _)| stem))
        .unwrap_or("");
    stem.chars().take(12).collect()
}

pub fn sanitize_custom_background(raw: &Value) -> Value {
    let base = json!({
        "enabled": false,
        "media_id": Value::Null,
        "uploaded_filename": Value::Null,
        "blur": 0,
        "brightness": 100,
        "saturation": 100,
        "contrast": 100,
        "zoom": 100,
        "size": "cover",
        "position_x": 50,
        "position_y": 50,
        "opacity": 30
    });
    let Some(map) = raw.as_object() else {
        return base;
    };
    let clamp = |key: &str, lo: i64, hi: i64, fallback: i64| -> i64 {
        match map.get(key) {
            Some(Value::Bool(_)) => fallback,
            Some(Value::Number(number)) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|f| f as i64))
                .map(|v| v.clamp(lo, hi))
                .unwrap_or(fallback),
            Some(Value::String(text)) => text
                .trim()
                .parse::<i64>()
                .map(|v| v.clamp(lo, hi))
                .unwrap_or(fallback),
            _ => fallback,
        }
    };
    let uploaded = map
        .get("uploaded_filename")
        .and_then(Value::as_str)
        .filter(|name| is_valid_background_filename(name))
        .map(str::to_owned);
    let mut media_id = match map.get("media_id") {
        Some(Value::Bool(_)) => None,
        Some(Value::Number(number)) => number.as_i64().filter(|id| *id > 0),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok().filter(|id| *id > 0),
        _ => None,
    };
    if uploaded.is_some() {
        media_id = None;
    }
    let size = map
        .get("size")
        .and_then(Value::as_str)
        .filter(|size| ALLOWED_SIZES.contains(size))
        .unwrap_or("cover");
    let enabled = map
        .get("enabled")
        .map(|value| match value {
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_i64().unwrap_or(0) != 0,
            Value::String(text) => matches!(text.as_str(), "true" | "1" | "on"),
            _ => false,
        })
        .unwrap_or(false);
    json!({
        "enabled": enabled,
        "media_id": media_id,
        "uploaded_filename": uploaded,
        "blur": clamp("blur", 0, 50, 0),
        "brightness": clamp("brightness", 0, 200, 100),
        "saturation": clamp("saturation", 0, 200, 100),
        "contrast": clamp("contrast", 0, 200, 100),
        "zoom": clamp("zoom", 10, 500, 100),
        "size": size,
        "position_x": clamp("position_x", 0, 100, 50),
        "position_y": clamp("position_y", 0, 100, 50),
        "opacity": clamp("opacity", 0, 100, 30)
    })
}

/// Render URL for the active background if enabled and present on disk.
pub fn custom_background_render_url(data_dir: &Path, bg: &Value) -> Option<String> {
    if !bg.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    if let Some(uploaded) = bg.get("uploaded_filename").and_then(Value::as_str) {
        if get_background_file_path(data_dir, uploaded).is_some() {
            return Some(format!(
                "/api/custom-background/file?v={}",
                background_version_token(uploaded)
            ));
        }
    }
    let media_id = bg.get("media_id").and_then(Value::as_i64).filter(|id| *id > 0)?;
    Some(format!("/api/media/{media_id}/file"))
}

fn blocked_prefix(raw: &[u8]) -> bool {
    let head: Vec<u8> = raw
        .iter()
        .take(512)
        .map(|b| b.to_ascii_lowercase())
        .collect();
    let start = head
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(head.len());
    let head = &head[start..];
    BLOCKED_PREFIXES
        .iter()
        .any(|prefix| head.starts_with(prefix))
}

fn exif_orientation(raw: &[u8]) -> Option<image::metadata::Orientation> {
    let mut cursor = Cursor::new(raw);
    let exif = exif::Reader::new()
        .read_from_container(&mut cursor)
        .ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    let value = field.value.get_uint(0)?;
    image::metadata::Orientation::from_exif(value as u8)
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0
        || height == 0
        || width > MAX_WALLPAPER_DIMENSION
        || height > MAX_WALLPAPER_DIMENSION
        || (width as u64).saturating_mul(height as u64) > MAX_WALLPAPER_PIXELS
    {
        return Err("Image dimensions exceed allowed limits".into());
    }
    Ok(())
}

fn is_animated_webp(raw: &[u8]) -> bool {
    raw.len() >= 21 && &raw[12..16] == b"VP8X" && (raw[20] & 0x02) != 0
}

fn is_animated_avif(raw: &[u8]) -> bool {
    if raw.len() < 32 || &raw[4..8] != b"ftyp" {
        return false;
    }
    let major = &raw[8..12];
    if major == b"avis" {
        return true;
    }
    raw[..raw.len().min(128)]
        .windows(4)
        .any(|window| window == b"avis")
}

/// Detect animated GIF/WebP/AVIF and verify GIF frame count stays bounded.
fn detect_animation(raw: &[u8], format: image::ImageFormat) -> Result<bool, String> {
    match format {
        image::ImageFormat::Gif => {
            use image::AnimationDecoder;
            let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(raw))
                .map_err(|_| "File is not a valid image".to_string())?;
            let mut frames = 0usize;
            for frame in decoder.into_frames() {
                frame.map_err(|_| "File is not a valid image".to_string())?;
                frames += 1;
                if frames > MAX_ANIMATED_FRAMES {
                    return Err("Animated image exceeds frame limit".into());
                }
            }
            Ok(frames > 1)
        }
        image::ImageFormat::WebP => Ok(is_animated_webp(raw)),
        image::ImageFormat::Avif => Ok(is_animated_avif(raw)),
        _ => Ok(false),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetFormat {
    Jpeg,
    Png,
    Webp,
    Gif,
    Avif,
}

impl TargetFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Gif => "gif",
            Self::Avif => "avif",
        }
    }
}

fn encode_static(image: &image::DynamicImage, target: TargetFormat) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match target {
        TargetFormat::Jpeg => {
            let rgba = image.to_rgba8();
            let (width, height) = rgba.dimensions();
            let mut rgb = image::RgbImage::new(width, height);
            for (x, y, pixel) in rgba.enumerate_pixels() {
                let alpha = pixel[3] as u32;
                // Flatten transparency onto black, matching upstream's PIL path.
                let blend = |channel: u8| -> u8 {
                    ((channel as u32 * alpha + 127) / 255).min(255) as u8
                };
                rgb.put_pixel(
                    x,
                    y,
                    image::Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]),
                );
            }
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
                .encode(rgb.as_raw(), width, height, image::ColorType::Rgb8.into())
                .map_err(|error| format!("Unable to encode image: {error}"))?;
        }
        TargetFormat::Png => {
            let rgba = image.to_rgba8();
            let (width, height) = rgba.dimensions();
            image::codecs::png::PngEncoder::new_with_quality(
                &mut out,
                image::codecs::png::CompressionType::Default,
                image::codecs::png::FilterType::Adaptive,
            )
            .write_image(
                rgba.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|error| format!("Unable to encode image: {error}"))?;
        }
        TargetFormat::Webp => {
            out = crate::media::encode_webp(image, 95.0)
                .map_err(|error| format!("Unable to encode image: {error}"))?;
        }
        TargetFormat::Avif => {
            out = crate::media::encode_avif(image, 90)
                .map_err(|error| format!("Unable to encode image: {error}"))?;
        }
        TargetFormat::Gif => {
            image
                .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Gif)
                .map_err(|error| format!("Unable to encode image: {error}"))?;
        }
    }
    Ok(out)
}

fn validate_image(raw: &[u8]) -> Result<(image::ImageFormat, bool), String> {
    if raw.is_empty() {
        return Err("Uploaded file is empty".into());
    }
    if raw.len() > MAX_WALLPAPER_BYTES {
        return Err(format!(
            "Image exceeds {} MB limit",
            MAX_WALLPAPER_BYTES / (1024 * 1024)
        ));
    }
    if blocked_prefix(raw) {
        return Err("Unsupported or unsafe image format".into());
    }
    let format = image::guess_format(raw).map_err(|_| "File is not a valid image".to_string())?;
    let supported = matches!(
        format,
        image::ImageFormat::Jpeg
            | image::ImageFormat::Png
            | image::ImageFormat::WebP
            | image::ImageFormat::Gif
            | image::ImageFormat::Avif
            | image::ImageFormat::Bmp
            | image::ImageFormat::Tiff
    );
    if !supported {
        return Err("Unsupported image format".into());
    }
    let (width, height) = image::ImageReader::with_format(Cursor::new(raw), format)
        .into_dimensions()
        .map_err(|_| "File is not a valid image".to_string())?;
    validate_dimensions(width, height)?;
    let animated = detect_animation(raw, format)?;
    if !animated {
        // Fully decode static images up front to reject truncated/corrupt input.
        image::load_from_memory_with_format(raw, format)
            .map_err(|_| "File is not a valid image".to_string())?;
    }
    Ok((format, animated))
}

fn atomic_write(data_dir: &Path, filename: &str, data: &[u8]) -> Result<PathBuf, String> {
    if !is_valid_background_filename(filename) {
        return Err("Invalid background filename".into());
    }
    let base = backgrounds_dir(data_dir)
        .canonicalize()
        .map_err(|error| format!("Unable to resolve background directory: {error}"))?;
    let target = base.join(filename);
    if target.parent() != Some(base.as_path()) {
        return Err("Illegal background target path".into());
    }
    let tmp = base.join(format!(".tmp_{}", uuid::Uuid::new_v4().simple()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &target)
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Unable to store background image: {error}"));
    }
    Ok(target)
}

/// Validate, sanitize and atomically store an uploaded wallpaper. The
/// currently active saved wallpaper (if any) is kept alongside the new file.
pub fn validate_and_store_uploaded_background(
    data_dir: &Path,
    raw: &[u8],
    active_filename: Option<&str>,
) -> Result<StoredBackground, String> {
    let (format, animated) = validate_image(raw)?;
    let (final_bytes, target_format) = if animated {
        let ext = extension_for_format(format)
            .ok_or_else(|| "Unsupported image format".to_string())?;
        (raw.to_vec(), ext)
    } else {
        let target = match format {
            image::ImageFormat::Bmp | image::ImageFormat::Tiff => TargetFormat::Webp,
            image::ImageFormat::Jpeg => TargetFormat::Jpeg,
            image::ImageFormat::Png => TargetFormat::Png,
            image::ImageFormat::WebP => TargetFormat::Webp,
            image::ImageFormat::Gif => TargetFormat::Gif,
            image::ImageFormat::Avif => TargetFormat::Avif,
            _ => return Err("Unsupported image format".into()),
        };
        let mut image = image::load_from_memory_with_format(raw, format)
            .map_err(|_| "File is not a valid image".to_string())?;
        if let Some(orientation) = exif_orientation(raw) {
            image.apply_orientation(orientation);
        }
        let (width, height) = (image.width(), image.height());
        validate_dimensions(width, height)?;
        (encode_static(&image, target)?, target.extension())
    };
    if final_bytes.len() > MAX_WALLPAPER_BYTES {
        return Err(format!(
            "Processed image exceeds {} MB limit",
            MAX_WALLPAPER_BYTES / (1024 * 1024)
        ));
    }
    let digest = hex::encode(Sha256::digest(&final_bytes));
    let filename = format!("bg_{}.{}", &digest[..32], target_format);
    if get_background_file_path(data_dir, &filename).is_none() {
        atomic_write(data_dir, &filename, &final_bytes)?;
    }
    // Keep only the active saved file (if any) and this newly uploaded file.
    cleanup_orphaned_custom_backgrounds(
        data_dir,
        active_filename,
        Duration::ZERO,
        Some(&[&filename]),
    );
    Ok(StoredBackground {
        filename,
        size_bytes: final_bytes.len(),
    })
}

/// Validate and atomically import a wallpaper from a backup archive without
/// re-encoding it.
pub fn validate_and_import_background_bytes(
    data_dir: &Path,
    raw: &[u8],
    target_filename: &str,
    expected_sha256: Option<&str>,
) -> Result<String, String> {
    if !is_valid_background_filename(target_filename) {
        return Err(format!(
            "Illegal custom background filename: {target_filename:?}"
        ));
    }
    if let Some(expected) = expected_sha256.filter(|value| !value.is_empty()) {
        let actual = hex::encode(Sha256::digest(raw));
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err("Backup custom background checksum mismatch".into());
        }
    }
    let format = image::guess_format(raw).map_err(|_| "File is not a valid image".to_string())?;
    let expected_ext = extension_for_format(format)
        .ok_or_else(|| "Unsupported custom background format".to_string())?;
    let target_ext = Path::new(target_filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("");
    let compatible = target_ext == expected_ext
        || (target_ext == "jpg" && format == image::ImageFormat::Jpeg);
    if !compatible {
        return Err("Unsupported custom background extension".into());
    }
    validate_image(raw)?;
    atomic_write(data_dir, target_filename, raw)?;
    Ok(target_filename.to_string())
}

/// Delete unreferenced regular files in `custom_backgrounds` (skipping symlinks).
/// `active_filename` is kept when provided. Temp files are only removed when
/// older than 60 seconds unless `max_age` is zero.
pub fn cleanup_orphaned_custom_backgrounds(
    data_dir: &Path,
    active_filename: Option<&str>,
    max_age: Duration,
    keep_filenames: Option<&[&str]>,
) -> usize {
    let dir = data_dir.join("custom_backgrounds");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut keep: Vec<String> = Vec::new();
    if let Some(active) = active_filename.filter(|name| is_valid_background_filename(name)) {
        keep.push(active.to_string());
    }
    for name in keep_filenames.into_iter().flatten() {
        if is_valid_background_filename(name) {
            keep.push((*name).to_string());
        }
    }
    let now = SystemTime::now();
    let tmp_threshold = if max_age.is_zero() {
        Duration::from_secs(60)
    } else {
        max_age.max(Duration::from_secs(60))
    };
    let mut deleted = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.iter().any(|kept| kept == &name) {
            continue;
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or_default();
        let is_tmp = name.starts_with(".tmp_") || name.ends_with(".tmp");
        let threshold = if is_tmp { tmp_threshold } else { max_age };
        if age < threshold {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            deleted += 1;
        }
    }
    if deleted > 0 {
        tracing::info!("Custom background cleanup removed {deleted} orphaned file(s)");
    }
    deleted
}

/// Build a hardened response for serving an uploaded wallpaper image.
pub async fn background_file_response(
    path: PathBuf,
    filename: &str,
    cache_control: &str,
) -> Response {
    let mut response = crate::media::serve_file(path).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(mime_for_filename(filename)),
    );
    if let Ok(value) = HeaderValue::from_str(cache_control) {
        headers.insert(header::CACHE_CONTROL, value);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline"),
    );
    response
}

/// Public handler helper: resolve the currently enabled uploaded background
/// for rendering in templates.
pub fn active_uploaded_filename(settings: &crate::settings::Settings) -> Option<String> {
    let bg = sanitize_custom_background(
        settings
            .extra
            .get("custom_background")
            .unwrap_or(&Value::Null),
    );
    bg.get("uploaded_filename")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub fn not_found_json(detail: &str) -> Response {
    (StatusCode::NOT_FOUND, axum::Json(json!({ "detail": detail }))).into_response()
}

pub fn bad_request_json(detail: &str) -> Response {
    (StatusCode::BAD_REQUEST, axum::Json(json!({ "detail": detail }))).into_response()
}

/// Sanitize the `custom_background` settings block after an admin settings
/// update and drop orphaned wallpapers when that block was changed.
pub fn finalize_settings_update(
    data_dir: &Path,
    settings: &mut crate::settings::Settings,
    background_updated: bool,
) -> AppResult<()> {
    if let Some(raw) = settings.extra.get("custom_background").cloned() {
        let mut bg = sanitize_custom_background(&raw);
        if let Some(filename) = bg
            .get("uploaded_filename")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            if get_background_file_path(data_dir, &filename).is_none() {
                return Err(AppError::BadRequest(
                    "Uploaded background file not found".into(),
                ));
            }
            bg["media_id"] = Value::Null;
        }
        let enabled = bg.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let media_id = bg.get("media_id").and_then(Value::as_i64);
        let uploaded = bg.get("uploaded_filename").and_then(Value::as_str);
        if enabled && media_id.is_none() && uploaded.is_none() {
            bg["enabled"] = json!(false);
        }
        settings.extra.insert("custom_background".into(), bg);
    }
    if background_updated {
        let active = settings
            .extra
            .get("custom_background")
            .and_then(|bg| bg.get("uploaded_filename"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        cleanup_orphaned_custom_backgrounds(data_dir, active.as_deref(), Duration::ZERO, None);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-custom-bg-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([12, 34, 56, 200]));
        let mut out = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn validates_background_filenames() {
        assert!(is_valid_background_filename(
            "bg_0123456789abcdef0123456789abcdef.png"
        ));
        assert!(is_valid_background_filename(
            "bg_0123456789abcdef.webp"
        ));
        assert!(!is_valid_background_filename("bg_short.png"));
        assert!(!is_valid_background_filename(
            "bg_0123456789ABCDEF0123456789abcdef.png"
        ));
        assert!(!is_valid_background_filename(
            "../bg_0123456789abcdef0123456789abcdef.png"
        ));
        assert!(!is_valid_background_filename(
            "bg_0123456789abcdef0123456789abcdef.svg"
        ));
        assert_eq!(
            background_version_token("bg_0123456789abcdef0123456789abcdef.jpg"),
            "0123456789ab"
        );
    }

    #[test]
    fn sanitizes_and_clamps_settings() {
        let sanitized = sanitize_custom_background(&json!({
            "enabled": true,
            "media_id": 7,
            "uploaded_filename": "bg_0123456789abcdef0123456789abcdef.png",
            "blur": 999,
            "brightness": -5,
            "zoom": true,
            "size": "stretch",
            "opacity": "55",
            "position_x": 500
        }));
        assert_eq!(sanitized["enabled"], json!(true));
        assert_eq!(sanitized["media_id"], Value::Null);
        assert_eq!(
            sanitized["uploaded_filename"],
            json!("bg_0123456789abcdef0123456789abcdef.png")
        );
        assert_eq!(sanitized["blur"], json!(50));
        assert_eq!(sanitized["brightness"], json!(0));
        assert_eq!(sanitized["zoom"], json!(100));
        assert_eq!(sanitized["size"], json!("cover"));
        assert_eq!(sanitized["opacity"], json!(55));
        assert_eq!(sanitized["position_x"], json!(100));
        let invalid = sanitize_custom_background(&json!({
            "uploaded_filename": "../../etc/passwd",
            "media_id": 4
        }));
        assert_eq!(invalid["uploaded_filename"], Value::Null);
        assert_eq!(invalid["media_id"], json!(4));
    }

    #[test]
    fn accepts_png_and_rejects_svg_or_oversized() {
        let dir = temp_dir("upload");
        let stored =
            validate_and_store_uploaded_background(&dir, &png_bytes(16, 16), None).unwrap();
        assert!(is_valid_background_filename(&stored.filename));
        assert!(stored.filename.ends_with(".png"));
        let path = get_background_file_path(&dir, &stored.filename).unwrap();
        let saved = std::fs::read(path).unwrap();
        assert!(image::guess_format(&saved).is_ok());

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
        assert!(validate_and_store_uploaded_background(&dir, svg, None).is_err());
        assert!(validate_and_store_uploaded_background(&dir, b"", None).is_err());

        let huge = vec![0u8; MAX_WALLPAPER_BYTES + 1];
        assert!(validate_and_store_uploaded_background(&dir, &huge, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_keeps_active_and_new_files() {
        let dir = temp_dir("cleanup");
        let first =
            validate_and_store_uploaded_background(&dir, &png_bytes(8, 8), None).unwrap();
        let second = validate_and_store_uploaded_background(
            &dir,
            &png_bytes(9, 9),
            Some(&first.filename),
        )
        .unwrap();
        assert!(get_background_file_path(&dir, &first.filename).is_some());
        // With no active filename, the first upload is orphaned.
        let remaining = cleanup_orphaned_custom_backgrounds(
            &dir,
            None,
            Duration::ZERO,
            Some(&[&second.filename]),
        );
        assert_eq!(remaining, 1);
        assert!(get_background_file_path(&dir, &first.filename).is_none());
        assert!(get_background_file_path(&dir, &second.filename).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_url_prefers_uploaded_file() {
        let dir = temp_dir("render");
        let stored =
            validate_and_store_uploaded_background(&dir, &png_bytes(4, 4), None).unwrap();
        let url = custom_background_render_url(
            &dir,
            &json!({ "enabled": true, "media_id": 3, "uploaded_filename": stored.filename }),
        )
        .unwrap();
        assert!(url.starts_with("/api/custom-background/file?v="));
        let fallback = custom_background_render_url(
            &dir,
            &json!({ "enabled": true, "media_id": 3, "uploaded_filename": Value::Null }),
        )
        .unwrap();
        assert_eq!(fallback, "/api/media/3/file");
        assert!(custom_background_render_url(&dir, &json!({ "enabled": false })).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
