use crate::ai_tagger::{INPUT_SIZE, NUM_CLASSES};
use crate::error::{AppError, AppResult};
use crate::media::{extension, load_image};
use image::{DynamicImage, Rgb, RgbImage};
use ndarray::Array4;
use std::path::Path;
use std::process::Command;

pub fn load_media_image(path: &Path) -> AppResult<DynamicImage> {
    let ext = extension(path.to_string_lossy().as_ref());
    if matches!(ext.as_str(), "mp4" | "webm" | "mov" | "m4v" | "mkv" | "avi") {
        let output =
            std::env::temp_dir().join(format!("blombooru-ai-{}.png", uuid::Uuid::new_v4()));
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-i",
                path.to_str().unwrap_or(""),
                "-frames:v",
                "1",
                output.to_str().unwrap_or(""),
            ])
            .status()
            .map_err(|error| AppError::Internal(format!("ffmpeg is required: {error}")))?;
        if !status.success() {
            return Err(AppError::BadRequest("Unable to extract video frame".into()));
        }
        let result = load_image(&output);
        let _ = std::fs::remove_file(output);
        result.map_err(AppError::from)
    } else {
        load_image(path).map_err(AppError::from)
    }
}

#[allow(dead_code)]
pub fn prepare_image(image: DynamicImage) -> AppResult<Array4<f32>> {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err(AppError::BadRequest("Image has no pixels".into()));
    }

    let mut rgb = RgbImage::new(width, height);
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = pixel[3] as u32;
        let inv = 255 - alpha;
        rgb.put_pixel(
            x,
            y,
            Rgb([
                ((pixel[0] as u32 * alpha + 255 * inv) / 255) as u8,
                ((pixel[1] as u32 * alpha + 255 * inv) / 255) as u8,
                ((pixel[2] as u32 * alpha + 255 * inv) / 255) as u8,
            ]),
        );
    }

    let scale = INPUT_SIZE as f64 / width.max(height) as f64;
    let resized_width = ((width as f64 * scale).floor() as u32).max(1);
    let resized_height = ((height as f64 * scale).floor() as u32).max(1);
    let resized = if resized_width == width && resized_height == height {
        DynamicImage::ImageRgb8(rgb)
    } else {
        DynamicImage::ImageRgb8(image::imageops::resize(
            &rgb,
            resized_width,
            resized_height,
            image::imageops::FilterType::Triangle,
        ))
    };

    let mut canvas = RgbImage::new(INPUT_SIZE, INPUT_SIZE);
    let offset_x = (INPUT_SIZE - resized_width) / 2;
    let offset_y = (INPUT_SIZE - resized_height) / 2;
    for (x, y, pixel) in resized.to_rgb8().enumerate_pixels() {
        canvas.put_pixel(x + offset_x, y + offset_y, *pixel);
    }

    let mut tensor = Array4::<f32>::zeros((1, 3, INPUT_SIZE as usize, INPUT_SIZE as usize));
    for (x, y, pixel) in canvas.enumerate_pixels() {
        for channel in 0..3 {
            tensor[[0, channel, y as usize, x as usize]] =
                (pixel[channel] as f32 / 255.0) * 2.0 - 1.0;
        }
    }
    Ok(tensor)
}

#[allow(dead_code)]
pub fn validate_scores(scores: &[f32]) -> AppResult<()> {
    if scores.len() < NUM_CLASSES {
        return Err(AppError::Internal(format!(
            "Model returned {} scores, expected {NUM_CLASSES}",
            scores.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_nchw_tensor_with_upscaling_and_black_padding() {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 4, Rgb([255, 0, 0])));
        let tensor = prepare_image(image).unwrap();

        assert_eq!(
            tensor.shape(),
            &[1, 3, INPUT_SIZE as usize, INPUT_SIZE as usize]
        );
        assert_eq!(tensor[[0, 0, 0, 0]], -1.0);
        assert_eq!(tensor[[0, 1, 0, 0]], -1.0);
        assert_eq!(tensor[[0, 2, 0, 0]], -1.0);

        let center_x = (INPUT_SIZE as usize - 2 * INPUT_SIZE as usize / 4) / 2;
        let center_y = INPUT_SIZE as usize / 2;
        assert!((tensor[[0, 0, center_y, center_x]] - 1.0).abs() < f32::EPSILON);
        assert_eq!(tensor[[0, 1, center_y, center_x]], -1.0);
        assert_eq!(tensor[[0, 2, center_y, center_x]], -1.0);
    }

    #[test]
    fn rejects_incomplete_model_output() {
        assert!(validate_scores(&[0.0; NUM_CLASSES]).is_ok());
        assert!(validate_scores(&[0.0; NUM_CLASSES - 1]).is_err());
    }
}
