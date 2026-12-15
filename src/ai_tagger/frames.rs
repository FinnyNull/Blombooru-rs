//! Multi-frame sampling and external frame preparation (upstream v2.1.0).
//!
//! Videos are sampled with ffmpeg at evenly spaced timestamps; animated GIFs
//! are decoded through the `image` crate. Near-duplicate and blank frames are
//! skipped before inference. Frames destined for external taggers are flattened
//! onto white, capped to a maximum side and encoded as lossless PNG bytes.

use super::{TaggerSettings, DEFAULT_EXTERNAL_FRAME_MAX_SIDE};
use image::{DynamicImage, ImageEncoder, Rgb, RgbImage};
use std::collections::HashSet;
use std::io::BufReader;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy)]
pub struct MultiFrameConfig {
    pub enabled: bool,
    pub max_frames: usize,
    pub consistency_percent: u32,
    pub dedup_max_distance: u32,
}

impl Default for MultiFrameConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_frames: 12,
            consistency_percent: 30,
            dedup_max_distance: 31,
        }
    }
}

impl MultiFrameConfig {
    pub fn effective_max_frames(&self) -> usize {
        if self.enabled {
            self.max_frames.clamp(1, 32)
        } else {
            1
        }
    }

    pub fn consistency(&self) -> f64 {
        self.consistency_percent.clamp(1, 100) as f64 / 100.0
    }
}

pub fn clamp_multi_frame_max_frames(value: i64) -> u32 {
    value.clamp(1, 32) as u32
}

pub fn clamp_multi_frame_consistency(value: i64) -> u32 {
    value.clamp(1, 100) as u32
}

pub fn white_test_png(side: u32) -> Vec<u8> {
    let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(
        side.max(1),
        side.max(1),
        Rgb([255, 255, 255]),
    ));
    encode_frame_png(&image, side.max(1))
}

/// Flatten transparency onto white RGB, cap the longest side and encode PNG.
pub fn encode_frame_png(image: &DynamicImage, max_side: u32) -> Vec<u8> {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut rgb = RgbImage::new(width, height);
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = pixel[3] as u32;
        let blend = |channel: u8| -> u8 {
            ((channel as u32 * alpha + 255 * (255 - alpha) + 127) / 255).min(255) as u8
        };
        rgb.put_pixel(
            x,
            y,
            Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]),
        );
    }
    let limit = max_side.max(DEFAULT_EXTERNAL_FRAME_MAX_SIDE);
    let (width, height) = rgb.dimensions();
    let resized = if width.max(height) > limit {
        let scale = limit as f64 / width.max(height) as f64;
        let new_width = ((width as f64 * scale).round() as u32).max(1);
        let new_height = ((height as f64 * scale).round() as u32).max(1);
        image::imageops::resize(
            &rgb,
            new_width,
            new_height,
            image::imageops::FilterType::Triangle,
        )
    } else {
        rgb
    };
    let mut out = Vec::new();
    let (width, height) = resized.dimensions();
    image::codecs::png::PngEncoder::new_with_quality(
        &mut out,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    )
    .write_image(
        resized.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgb8,
    )
    .ok();
    out
}

fn thumbnail(image: &DynamicImage) -> (Vec<u8>, bool) {
    let small = image
        .resize_exact(24, 24, image::imageops::FilterType::Triangle)
        .to_rgb8();
    let mut luma = Vec::with_capacity(24 * 24);
    let mut min = 255u8;
    let mut max = 0u8;
    let mut total = 0u64;
    for pixel in small.pixels() {
        let value =
            ((pixel[0] as u32 * 77 + pixel[1] as u32 * 150 + pixel[2] as u32 * 29) >> 8) as u8;
        min = min.min(value);
        max = max.max(value);
        total += value as u64;
        luma.push(value);
    }
    let mean = total as f64 / luma.len().max(1) as f64;
    // Only near-white flashes or near-black fades count as blank; solid
    // saturated colors are legitimate keyframes.
    let uniform = (max as i32 - min as i32) < 8;
    let blank = uniform && (mean > 245.0 || mean < 10.0);
    (luma, blank)
}

fn frame_distance(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 255.0;
    }
    let total: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(left, right)| (*left as i32 - *right as i32).unsigned_abs() as u64)
        .sum();
    total as f64 / a.len() as f64
}

/// Keep up to `max_frames` distinct, non-blank frames while preserving order.
pub fn select_distinct_frames(
    candidates: Vec<DynamicImage>,
    max_frames: usize,
    dedup_max_distance: u32,
) -> Vec<DynamicImage> {
    if candidates.is_empty() {
        return candidates;
    }
    let max_frames = max_frames.max(1);
    let mut kept: Vec<DynamicImage> = Vec::new();
    let mut kept_thumbnails: Vec<Vec<u8>> = Vec::new();
    for candidate in candidates {
        if kept.len() >= max_frames {
            break;
        }
        let (thumb, blank) = thumbnail(&candidate);
        if blank && !kept.is_empty() {
            continue;
        }
        // Mean absolute luma difference threshold scales with the configured
        // near-duplicate distance (default 31 -> ~2.0/255).
        let threshold = 0.5 + 0.05 * f64::from(dedup_max_distance.min(64));
        if kept_thumbnails
            .iter()
            .any(|existing| frame_distance(&thumb, existing) < threshold)
        {
            continue;
        }
        kept_thumbnails.push(thumb);
        kept.push(candidate);
    }
    if kept.is_empty() {
        return Vec::new();
    }
    kept
}

fn sample_indices(total: usize, limit: usize) -> Vec<usize> {
    if total == 0 {
        return Vec::new();
    }
    if total <= limit {
        return (0..total).collect();
    }
    if limit <= 1 {
        return vec![total / 2];
    }
    let mut indices = Vec::with_capacity(limit);
    let mut seen = HashSet::new();
    for slot in 0..limit {
        let index = ((slot as f64) * (total as f64 - 1.0) / (limit as f64 - 1.0)).round() as usize;
        let index = index.min(total - 1);
        if seen.insert(index) {
            indices.push(index);
        }
    }
    indices
}

fn sample_gif_frames(
    path: &Path,
    max_frames: usize,
    dedup_max_distance: u32,
) -> Option<Vec<DynamicImage>> {
    use image::AnimationDecoder;
    let file = std::fs::File::open(path).ok()?;
    let decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file)).ok()?;
    let frames = decoder.into_frames().collect_frames().ok()?;
    if frames.is_empty() {
        return None;
    }
    // Bound memory/work for huge animations: inspect at most 128 evenly spaced
    // frames before near-duplicate filtering.
    let total = frames.len();
    let candidates = if total <= 96 {
        frames
    } else {
        sample_indices(total, 96)
            .into_iter()
            .filter_map(|index| frames.get(index).cloned())
            .collect()
    };
    let images: Vec<DynamicImage> = candidates
        .into_iter()
        .map(|frame| DynamicImage::ImageRgba8(frame.into_buffer()))
        .collect();
    let selected = select_distinct_frames(images, max_frames, dedup_max_distance);
    (!selected.is_empty()).then_some(selected)
}

fn probe_duration(path: &Path) -> Option<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value = text.trim().parse::<f64>().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn read_video_frame(path: &Path, timestamp: f64) -> Option<DynamicImage> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss"])
        .arg(format!("{timestamp:.3}"))
        .arg("-i")
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ])
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    image::load_from_memory(&output.stdout).ok()
}

fn sample_video_frames(
    path: &Path,
    max_frames: usize,
    dedup_max_distance: u32,
) -> Option<Vec<DynamicImage>> {
    let duration = probe_duration(path);
    let mut candidates = Vec::new();
    match duration {
        Some(duration) => {
            let count = max_frames.clamp(1, 32);
            for slot in 0..count {
                let timestamp = duration * (slot as f64 + 0.5) / count as f64;
                if let Some(frame) = read_video_frame(path, timestamp) {
                    candidates.push(frame);
                }
            }
        }
        None => {
            if let Some(frame) = read_video_frame(path, 0.0) {
                candidates.push(frame);
            }
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let selected = select_distinct_frames(candidates, max_frames, dedup_max_distance);
    (!selected.is_empty()).then_some(selected)
}

fn is_video_extension(ext: &str) -> bool {
    matches!(ext, "mp4" | "webm" | "mov" | "m4v" | "mkv" | "avi")
}

/// Sample frames from any supported media file. Falls back to a single image
/// for static pictures and animated formats without multi-frame decoding.
pub fn sample_file_frames(
    path: &Path,
    max_frames: usize,
    dedup_max_distance: u32,
) -> Vec<DynamicImage> {
    let ext = crate::media::extension(path.to_string_lossy().as_ref());
    let max_frames = max_frames.max(1);
    if is_video_extension(&ext) {
        if let Some(frames) = sample_video_frames(path, max_frames, dedup_max_distance) {
            return frames;
        }
        return Vec::new();
    }
    if ext == "gif" {
        if let Some(frames) = sample_gif_frames(path, max_frames, dedup_max_distance) {
            return frames;
        }
    }
    match crate::media::load_image(path) {
        Ok(image) => vec![image],
        Err(_) => Vec::new(),
    }
}

/// Sample frames and encode each one as flattened PNG for external taggers.
pub fn prepare_external_frames(
    path: &Path,
    multi_frame: &MultiFrameConfig,
    max_side: u32,
) -> Vec<Vec<u8>> {
    let frames = sample_file_frames(
        path,
        multi_frame.effective_max_frames(),
        multi_frame.dedup_max_distance,
    );
    frames
        .iter()
        .map(|frame| encode_frame_png(frame, max_side))
        .filter(|bytes| !bytes.is_empty())
        .collect()
}

/// Sample frames for local multi-frame inference; returns RGB images.
pub fn prepare_local_frames(path: &Path, multi_frame: &MultiFrameConfig) -> Vec<DynamicImage> {
    sample_file_frames(
        path,
        multi_frame.effective_max_frames(),
        multi_frame.dedup_max_distance,
    )
}

pub fn multi_frame_config(settings: &TaggerSettings, dedup_max_distance: u32) -> MultiFrameConfig {
    MultiFrameConfig {
        enabled: settings.multi_frame_enabled,
        max_frames: settings.multi_frame_max_frames.clamp(1, 32) as usize,
        consistency_percent: settings.multi_frame_consistency.clamp(1, 100),
        dedup_max_distance,
    }
}

/// Build the frame max side from a per-model inference config (`input_size`).
pub fn frame_max_side(inference_config: Option<&serde_json::Value>) -> u32 {
    let input_size = inference_config
        .and_then(|config| config.get("input_size"))
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .unwrap_or(448) as u32;
    DEFAULT_EXTERNAL_FRAME_MAX_SIDE.max(input_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use std::io::Cursor;

    fn encode_dynamic(image: &DynamicImage, format: image::ImageFormat) -> Vec<u8> {
        let mut out = Vec::new();
        image.write_to(&mut Cursor::new(&mut out), format).unwrap();
        out
    }

    #[test]
    fn encodes_flattened_png_with_size_cap() {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(4, 2, Rgba([10, 20, 30, 0])));
        let png = encode_frame_png(&image, 768);
        let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
        // Transparent pixels become white, not black.
        assert_eq!(decoded.dimensions(), (4, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 255, 255]);
    }

    #[test]
    fn samples_static_and_animated_gif_frames() {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-frames-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let still = DynamicImage::ImageRgba8(RgbaImage::from_pixel(8, 8, Rgba([200, 10, 10, 255])));
        let still_path = dir.join("still.png");
        std::fs::write(&still_path, encode_dynamic(&still, image::ImageFormat::Png)).unwrap();
        assert_eq!(sample_file_frames(&still_path, 12, 31).len(), 1);

        // Build a 4-frame animated GIF with visibly different colors.
        let gif_path = dir.join("anim.gif");
        let file = std::fs::File::create(&gif_path).unwrap();
        let mut encoder = image::codecs::gif::GifEncoder::new(file);
        encoder
            .set_repeat(image::codecs::gif::Repeat::Infinite)
            .unwrap();
        let colors = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ];
        for color in colors {
            let frame = image::Frame::from_parts(
                RgbaImage::from_pixel(16, 16, Rgba(color)),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            );
            encoder.encode_frame(frame).unwrap();
        }
        drop(encoder);
        let frames = sample_file_frames(&gif_path, 12, 31);
        assert_eq!(frames.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_near_duplicate_and_blank_frames() {
        let red = DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([255, 0, 0, 255])));
        let red_again = red.clone();
        let white =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([255, 255, 255, 255])));
        let blue = DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([0, 0, 255, 255])));
        let selected = select_distinct_frames(vec![red, red_again, white, blue], 12, 31);
        assert_eq!(selected.len(), 2);
    }
}
