//! Per-model inference configuration and preprocessing (upstream v2.1.0).
//!
//! Ports upstream's `ModelInferenceConfig`, clamping and `prepare_image` /
//! `apply_output_postprocessing` behavior. The built-in pixai defaults match
//! the Rust port's original fixed preprocessing so existing results do not
//! change unless the admin edits advanced parameters.

use ndarray::Array4;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const VALID_INPUT_LAYOUTS: [&str; 3] = ["auto", "nhwc", "nchw"];
pub const VALID_COLOR_SPACES: [&str; 2] = ["bgr", "rgb"];
pub const VALID_RESIZE_MODES: [&str; 3] = ["pad_white", "pad_black", "stretch"];
pub const VALID_INTERPOLATIONS: [&str; 3] = ["bicubic", "bilinear", "lanczos"];
pub const VALID_NORMALIZATIONS: [&str; 5] = [
    "none_255",
    "zero_to_one",
    "minus_one_to_one",
    "imagenet",
    "custom",
];
pub const VALID_OUTPUT_ACTIVATIONS: [&str; 3] = ["auto", "sigmoid", "none"];
pub const IMAGENET_MEAN: [f64; 3] = [0.485, 0.456, 0.406];
pub const IMAGENET_STD: [f64; 3] = [0.229, 0.224, 0.225];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelInferenceConfig {
    pub batch_size: u32,
    pub temperature: f64,
    pub input_size: u32,
    pub input_layout: String,
    pub color_space: String,
    pub resize_mode: String,
    pub interpolation: String,
    pub normalization: String,
    pub norm_mean: [f64; 3],
    pub norm_std: [f64; 3],
    pub output_activation: String,
    pub output_index: u32,
}

impl Default for ModelInferenceConfig {
    fn default() -> Self {
        Self {
            batch_size: 1,
            temperature: 1.0,
            input_size: 448,
            input_layout: "nhwc".into(),
            color_space: "bgr".into(),
            resize_mode: "pad_white".into(),
            interpolation: "bicubic".into(),
            normalization: "none_255".into(),
            norm_mean: [0.5, 0.5, 0.5],
            norm_std: [0.5, 0.5, 0.5],
            output_activation: "none".into(),
            output_index: 0,
        }
    }
}

impl ModelInferenceConfig {
    /// Defaults for the built-in pixai model, matching the Rust port's
    /// original fixed preprocessing (the export applies sigmoid itself).
    pub fn pixai_default() -> Self {
        Self {
            batch_size: 1,
            temperature: 1.0,
            input_size: super::INPUT_SIZE,
            input_layout: "nchw".into(),
            color_space: "rgb".into(),
            resize_mode: "pad_black".into(),
            interpolation: "bilinear".into(),
            normalization: "minus_one_to_one".into(),
            norm_mean: [0.5, 0.5, 0.5],
            norm_std: [0.5, 0.5, 0.5],
            output_activation: "none".into(),
            output_index: 0,
        }
    }
}

fn clamp_int(value: Option<&Value>, low: i64, high: i64, default: i64) -> i64 {
    let parsed = match value {
        Some(Value::Number(number)) => number
            .as_f64()
            .or_else(|| number.as_i64().map(|v| v as f64)),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    let value = parsed
        .filter(|value| value.is_finite())
        .map(|value| value.round() as i64)
        .unwrap_or(default);
    value.clamp(low, high)
}

fn clamp_float(value: Option<&Value>, low: f64, high: f64, default: f64, decimals: i32) -> f64 {
    let parsed = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    let value = parsed
        .filter(|value| value.is_finite())
        .unwrap_or(default)
        .clamp(low, high);
    let factor = 10_f64.powi(decimals);
    (value * factor).round() / factor
}

fn clean_enum(value: Option<&Value>, allowed: &[&str], default: &str) -> String {
    if let Some(Value::String(text)) = value {
        let lowered = text.trim().to_lowercase();
        if allowed.contains(&lowered.as_str()) {
            return lowered;
        }
    }
    if allowed.contains(&default) {
        default.to_string()
    } else {
        allowed[0].to_string()
    }
}

fn clamp_vec3(value: Option<&Value>, low: f64, high: f64, default: [f64; 3]) -> [f64; 3] {
    if let Some(Value::Array(items)) = value {
        if items.len() == 3 {
            return [
                clamp_float(items.first(), low, high, default[0], 6),
                clamp_float(items.get(1), low, high, default[1], 6),
                clamp_float(items.get(2), low, high, default[2], 6),
            ];
        }
    }
    [
        clamp_float(None, low, high, default[0], 6),
        clamp_float(None, low, high, default[1], 6),
        clamp_float(None, low, high, default[2], 6),
    ]
}

/// Validate and clamp a model inference config dictionary against strict bounds.
pub fn clamp_model_config(
    raw: Option<&Value>,
    base: &ModelInferenceConfig,
) -> ModelInferenceConfig {
    let empty = serde_json::Map::new();
    let data = raw.and_then(Value::as_object).unwrap_or(&empty);
    let get = |key: &str| data.get(key);
    ModelInferenceConfig {
        batch_size: clamp_int(get("batch_size"), 1, 64, base.batch_size as i64) as u32,
        temperature: clamp_float(get("temperature"), 0.05, 5.0, base.temperature, 4),
        input_size: clamp_int(get("input_size"), 64, 2048, base.input_size as i64) as u32,
        input_layout: clean_enum(
            get("input_layout"),
            &VALID_INPUT_LAYOUTS,
            &base.input_layout,
        ),
        color_space: clean_enum(get("color_space"), &VALID_COLOR_SPACES, &base.color_space),
        resize_mode: clean_enum(get("resize_mode"), &VALID_RESIZE_MODES, &base.resize_mode),
        interpolation: clean_enum(
            get("interpolation"),
            &VALID_INTERPOLATIONS,
            &base.interpolation,
        ),
        normalization: clean_enum(
            get("normalization"),
            &VALID_NORMALIZATIONS,
            &base.normalization,
        ),
        norm_mean: clamp_vec3(get("norm_mean"), -10.0, 10.0, base.norm_mean),
        norm_std: clamp_vec3(get("norm_std"), 0.001, 10.0, base.norm_std),
        output_activation: clean_enum(
            get("output_activation"),
            &VALID_OUTPUT_ACTIVATIONS,
            &base.output_activation,
        ),
        output_index: clamp_int(get("output_index"), 0, 15, base.output_index as i64) as u32,
    }
}

/// Merge a partial config object over `base` and clamp the result.
pub fn merge_model_config(base: &ModelInferenceConfig, overrides: &Value) -> ModelInferenceConfig {
    let mut merged = serde_json::to_value(base).unwrap_or_else(|_| json!({}));
    if let (Some(target), Some(source)) = (merged.as_object_mut(), overrides.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    clamp_model_config(Some(&merged), base)
}

fn filter_type(interpolation: &str) -> image::imageops::FilterType {
    match interpolation {
        "nearest" => image::imageops::FilterType::Nearest,
        "bilinear" => image::imageops::FilterType::Triangle,
        "bicubic" => image::imageops::FilterType::CatmullRom,
        "lanczos" => image::imageops::FilterType::Lanczos3,
        _ => image::imageops::FilterType::CatmullRom,
    }
}

/// Prepare an image tensor using the model's inference configuration.
/// Returns the tensor and its shape (NCHW or NHWC are both `Array4`).
pub fn prepare_image_with_config(
    image: &image::DynamicImage,
    config: &ModelInferenceConfig,
) -> Vec<f32> {
    let size = config.input_size.clamp(64, 2048);
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut rgb = image::RgbImage::new(width.max(1), height.max(1));
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = pixel[3] as u32;
        let inv = 255 - alpha;
        rgb.put_pixel(
            x,
            y,
            image::Rgb([
                ((pixel[0] as u32 * alpha + 255 * inv) / 255) as u8,
                ((pixel[1] as u32 * alpha + 255 * inv) / 255) as u8,
                ((pixel[2] as u32 * alpha + 255 * inv) / 255) as u8,
            ]),
        );
    }
    let (width, height) = rgb.dimensions();
    let resample = filter_type(&config.interpolation);
    let canvas = match config.resize_mode.as_str() {
        "stretch" => {
            if width != size || height != size {
                image::imageops::resize(&rgb, size, size, resample)
            } else {
                rgb
            }
        }
        "pad_white" => {
            let max_dim = width.max(height);
            let mut square =
                image::RgbImage::from_pixel(max_dim, max_dim, image::Rgb([255, 255, 255]));
            let pad_left = (max_dim - width) / 2;
            let pad_top = (max_dim - height) / 2;
            image::imageops::replace(&mut square, &rgb, pad_left as i64, pad_top as i64);
            if max_dim != size {
                image::imageops::resize(&square, size, size, resample)
            } else {
                square
            }
        }
        _ => {
            // pad_black: scale to fit inside size x size, then center pad black.
            let scale = size as f64 / width.max(height) as f64;
            let new_width = ((width as f64 * scale).floor() as u32).max(1).min(size);
            let new_height = ((height as f64 * scale).floor() as u32).max(1).min(size);
            let resized = if new_width == width && new_height == height {
                rgb
            } else {
                image::imageops::resize(&rgb, new_width, new_height, resample)
            };
            let mut canvas = image::RgbImage::new(size, size);
            let offset_x = (size - new_width) / 2;
            let offset_y = (size - new_height) / 2;
            image::imageops::replace(&mut canvas, &resized, offset_x as i64, offset_y as i64);
            canvas
        }
    };
    let norm = config.normalization.as_str();
    let logits = config.input_layout == "nchw" || config.input_layout == "auto";
    let mut tensor = vec![0.0_f32; (size * size * 3) as usize];
    for (x, y, pixel) in canvas.enumerate_pixels() {
        for channel in 0..3usize {
            let src_channel = if config.color_space == "bgr" {
                2 - channel
            } else {
                channel
            };
            let raw = pixel[src_channel] as f64;
            let value = match norm {
                "zero_to_one" => raw / 255.0,
                "minus_one_to_one" => (raw / 255.0 - 0.5) / 0.5,
                "imagenet" => (raw / 255.0 - IMAGENET_MEAN[channel]) / IMAGENET_STD[channel],
                "custom" => {
                    (raw / 255.0 - config.norm_mean[channel]) / config.norm_std[channel].max(1e-6)
                }
                _ => raw,
            } as f32;
            let index = if logits {
                (channel * (size * size) as usize) + (y * size + x) as usize
            } else {
                ((y * size + x) as usize) * 3 + channel
            };
            tensor[index] = value;
        }
    }
    tensor
}

pub fn tensor_shape(config: &ModelInferenceConfig) -> (usize, usize, usize, usize) {
    let size = config.input_size.clamp(64, 2048) as usize;
    if config.input_layout == "nchw" || config.input_layout == "auto" {
        (1, 3, size, size)
    } else {
        (1, size, size, 3)
    }
}

pub fn prepare_tensor_with_config(
    image: &image::DynamicImage,
    config: &ModelInferenceConfig,
) -> Array4<f32> {
    let (n, a, b, c) = tensor_shape(config);
    let flat = prepare_image_with_config(image, config);
    Array4::from_shape_vec((n, a, b, c), flat).unwrap_or_else(|_| Array4::zeros((n, a, b, c)))
}

fn stable_sigmoid(value: f64) -> f64 {
    if value >= 0.0 {
        1.0 / (1.0 + (-value).exp())
    } else {
        let exp = value.exp();
        exp / (1.0 + exp)
    }
}

/// Apply output activation ('sigmoid', 'none', or 'auto') and temperature scaling.
/// Returns the processed probabilities and the resolved activation name.
pub fn apply_output_postprocessing(
    raw: &[f32],
    output_activation: &str,
    temperature: f64,
) -> (Vec<f32>, String) {
    let temp = temperature.max(0.05);
    let act = output_activation.trim().to_lowercase();
    let resolved = match act.as_str() {
        "auto" => {
            let out_of_range = raw
                .iter()
                .any(|value| *value < -1e-4 || *value > 1.0 + 1e-4);
            if out_of_range {
                "sigmoid"
            } else {
                "none"
            }
        }
        "sigmoid" => "sigmoid",
        _ => "none",
    };
    if resolved == "sigmoid" {
        let scaled: Vec<f32> = raw
            .iter()
            .map(|value| {
                let scaled = if (temp - 1.0).abs() < 1e-6 {
                    *value as f64
                } else {
                    *value as f64 / temp
                };
                stable_sigmoid(scaled) as f32
            })
            .collect();
        return (scaled, "sigmoid".into());
    }
    if (temp - 1.0).abs() < 1e-6 {
        return (raw.to_vec(), "none".into());
    }
    let scaled = raw
        .iter()
        .map(|value| {
            let clipped = (*value as f64).clamp(1e-7, 1.0 - 1e-7);
            stable_sigmoid((clipped / (1.0 - clipped)).ln() / temp) as f32
        })
        .collect();
    (scaled, "none".into())
}

/// Build the tensor metadata reported by `/api/ai-tagger/models`.
pub fn config_json(config: &ModelInferenceConfig) -> Value {
    serde_json::to_value(config).unwrap_or_else(|_| json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_model_config_bounds_and_enums() {
        let base = ModelInferenceConfig::pixai_default();
        let clamped = clamp_model_config(
            Some(&json!({
                "batch_size": 999,
                "temperature": 0.0,
                "input_size": 8,
                "input_layout": "bogus",
                "normalization": "custom",
                "norm_mean": [99, -99, 0.5],
                "norm_std": [0, 1, 2],
                "output_index": 99
            })),
            &base,
        );
        assert_eq!(clamped.batch_size, 64);
        assert_eq!(clamped.temperature, 0.05);
        assert_eq!(clamped.input_size, 64);
        assert_eq!(clamped.input_layout, "nchw");
        assert_eq!(clamped.normalization, "custom");
        assert_eq!(clamped.norm_mean, [10.0, -10.0, 0.5]);
        assert_eq!(clamped.norm_std, [0.001, 1.0, 2.0]);
        assert_eq!(clamped.output_index, 15);
    }

    #[test]
    fn pixai_default_tensor_matches_legacy_preprocessing() {
        use image::{DynamicImage, Rgb, RgbImage};
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 4, Rgb([255, 0, 0])));
        let config = ModelInferenceConfig::pixai_default();
        let tensor = prepare_tensor_with_config(&image, &config);
        assert_eq!(tensor.shape(), &[1, 3, SUPER_SIZE, SUPER_SIZE]);
        assert_eq!(tensor[[0, 0, 0, 0]], -1.0);
        let center_y = SUPER_SIZE / 2;
        let center_x = (SUPER_SIZE - SUPER_SIZE / 2) / 2;
        assert!((tensor[[0, 0, center_y, center_x]] - 1.0).abs() < f32::EPSILON);
    }

    const SUPER_SIZE: usize = crate::ai_tagger::INPUT_SIZE as usize;

    #[test]
    fn applies_sigmoid_and_temperature_postprocessing() {
        let (probs, resolved) = apply_output_postprocessing(&[-2.0, 0.0, 2.0], "sigmoid", 1.0);
        assert_eq!(resolved, "sigmoid");
        assert!((probs[1] - 0.5).abs() < 1e-6);
        assert!(probs[2] > 0.88 && probs[0] < 0.12);

        let (same, resolved) = apply_output_postprocessing(&[0.2, 0.8], "auto", 1.0);
        assert_eq!(resolved, "none");
        assert_eq!(same, vec![0.2, 0.8]);
        let (acted, resolved) = apply_output_postprocessing(&[-1.0, 2.0], "auto", 1.0);
        assert_eq!(resolved, "sigmoid");
        assert!(acted[1] > 0.8);
    }
}
