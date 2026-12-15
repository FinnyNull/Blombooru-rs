//! User-uploaded custom ONNX tagger models (upstream v2.1.0).
//!
//! Ports upstream `custom_models.py` and the label/config parsing helpers from
//! `registry.py`: uploaded `.onnx` + label files (+ optional config/weights)
//! are staged, validated, stored under `<data_dir>/custom_models/<slug>` and
//! registered in `<data_dir>/custom_models.json`.

use super::model_config::{clamp_model_config, ModelInferenceConfig, IMAGENET_MEAN, IMAGENET_STD};
use super::{TagData, MODEL_NAME};
use ort::session::Session;
use ort::value::ValueType;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CUSTOM_MODEL_PREFIX: &str = "custom:";
const ALLOWED_MODEL_EXTS: [&str; 1] = ["onnx"];
const ALLOWED_LABEL_EXTS: [&str; 3] = ["csv", "json", "txt"];
const ALLOWED_EXTRA_EXTS: [&str; 5] = ["data", "onnx_data", "pb", "bin", "weights"];
const CONFIG_JSON_FILENAMES: [&str; 3] = [
    "config.json",
    "preprocessor_config.json",
    "model_config.json",
];

pub fn is_custom_model_id(model_id: &str) -> bool {
    model_id.starts_with(CUSTOM_MODEL_PREFIX)
}

pub fn custom_models_dir(data_dir: &Path) -> PathBuf {
    let dir = data_dir.join("custom_models");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn meta_path(data_dir: &Path) -> PathBuf {
    data_dir.join("custom_models.json")
}

pub fn sanitize_uploaded_filename(raw_name: &str) -> Result<String, String> {
    if raw_name.is_empty() {
        return Err("Uploaded file is missing a filename".into());
    }
    if raw_name.contains('\0') {
        return Err("Filename contains null bytes".into());
    }
    let normalized = raw_name.trim().replace('\\', "/");
    let base = normalized
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if base.is_empty() || base == "." || base == ".." || base.starts_with('.') {
        return Err(format!("Invalid filename: '{raw_name}'"));
    }
    if base.chars().count() > 200 {
        return Err("Filename is too long".into());
    }
    if base.chars().any(|ch| (ch as u32) < 0x20 || ch == '\u{7f}') {
        return Err(format!(
            "Filename contains invalid control characters: '{base}'"
        ));
    }
    Ok(base)
}

pub fn classify_uploaded_filename(filename: &str) -> Result<(String, &'static str), String> {
    let safe = sanitize_uploaded_filename(filename)?;
    let lower = safe.to_lowercase();
    if CONFIG_JSON_FILENAMES.contains(&lower.as_str()) {
        return Ok((safe, "config"));
    }
    let ext = Path::new(&lower)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if ALLOWED_MODEL_EXTS.contains(&ext) {
        return Ok((safe, "model"));
    }
    if ALLOWED_LABEL_EXTS.contains(&ext) {
        return Ok((safe, "label"));
    }
    if ALLOWED_EXTRA_EXTS.contains(&ext) {
        return Ok((safe, "extra"));
    }
    Err(format!(
        "Unsupported file type '{safe}'. Allowed extensions: .onnx (model), .csv/.json/.txt (labels or config.json), .data/.onnx_data/.pb/.bin/.weights (external weights)."
    ))
}

pub fn normalize_category_name(raw: Option<&Value>) -> String {
    match raw {
        None | Some(Value::Null) | Some(Value::Bool(_)) => "general".into(),
        Some(Value::Number(number)) => {
            let cat = number.as_i64().unwrap_or(0);
            match cat {
                0 => "general",
                1 => "artist",
                3 => "copyright",
                4 => "character",
                5 => "meta",
                9 => "rating",
                _ => "general",
            }
            .into()
        }
        Some(Value::String(text)) => {
            let lowered = text.trim().to_lowercase();
            if let Ok(number) = lowered.parse::<i64>() {
                return normalize_category_name(Some(&json!(number)));
            }
            match lowered.as_str() {
                "general" | "gen" => "general",
                "character" | "char" => "character",
                "copyright" | "series" | "ip" => "copyright",
                "artist" | "style" | "creator" => "artist",
                "meta" | "metadata" | "year" => "meta",
                "rating" => "rating",
                _ => "general",
            }
            .into()
        }
        _ => "general".into(),
    }
}

fn finalize_labels(
    names: Vec<String>,
    categories: Vec<String>,
    label_format: &'static str,
    is_pixai: bool,
) -> Result<(TagData, &'static str, bool), String> {
    if names.is_empty() || !names.iter().any(|name| !name.trim().is_empty()) {
        return Err("Label file contains no valid tags".into());
    }
    let tag_data = TagData::from_parts(names, categories).map_err(|error| error.to_string())?;
    Ok((tag_data, label_format, is_pixai))
}

/// Parse tag labels from CSV, JSON (PixAI v1.0/v0.9, Camie, dict, list), or TXT.
pub fn parse_label_file(path: &Path) -> Result<(TagData, &'static str, bool), String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_lowercase();
    if extension == "json" {
        let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        let data: Value = serde_json::from_str(&text)
            .map_err(|error| format!("Invalid JSON label file: {error}"))?;
        if let Some(categories) = data.get("categories").and_then(Value::as_array) {
            let max_end = categories
                .iter()
                .filter_map(|cat| {
                    let offset = cat.get("offset")?.as_u64()? as usize;
                    let tags = cat.get("tags")?.as_array()?;
                    Some(offset + tags.len())
                })
                .max()
                .unwrap_or(0);
            let declared = data.get("num_classes").and_then(Value::as_u64).unwrap_or(0) as usize;
            let num_classes = declared.max(max_end);
            if num_classes == 0 {
                return Err("PixAI label JSON contains no tag classes".into());
            }
            let mut names = vec![String::new(); num_classes];
            let mut cats = vec!["general".to_string(); num_classes];
            for cat in categories {
                let cat_name = normalize_category_name(cat.get("name"));
                let offset = cat.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(tags) = cat.get("tags").and_then(Value::as_array) {
                    for (index, tag) in tags.iter().enumerate() {
                        if offset + index < num_classes {
                            names[offset + index] = value_to_string(tag);
                            cats[offset + index] = cat_name.clone();
                        }
                    }
                }
            }
            return finalize_labels(names, cats, "pixai_json", true);
        }
        if data.get("tag_map").map(Value::is_object).unwrap_or(false)
            && data.get("tag_split").map(Value::is_object).unwrap_or(false)
        {
            let tag_map = data["tag_map"].as_object().cloned().unwrap_or_default();
            if tag_map.is_empty() {
                return Err("tag_map in label JSON is empty".into());
            }
            let num_classes = tag_map
                .values()
                .filter_map(|value| value.as_u64())
                .max()
                .unwrap_or(0) as usize
                + 1;
            let mut names = vec![String::new(); num_classes];
            let mut cats = vec!["general".to_string(); num_classes];
            let gen_count = data["tag_split"]
                .get("gen_tag_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let char_count = data["tag_split"]
                .get("character_tag_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            for (tag, idx_val) in tag_map {
                let Some(index) = idx_val.as_u64().map(|v| v as usize) else {
                    continue;
                };
                if index < num_classes {
                    names[index] = tag;
                    cats[index] = if index >= gen_count && index < gen_count + char_count {
                        "character".into()
                    } else {
                        "general".into()
                    };
                }
            }
            return finalize_labels(names, cats, "pixai_v09_json", true);
        }
        // Camie Tagger metadata schema
        let tag_mapping = data
            .get("dataset_info")
            .and_then(|info| info.get("tag_mapping"))
            .cloned()
            .or_else(|| data.get("tag_mapping").cloned());
        let idx_to_tag = tag_mapping
            .as_ref()
            .and_then(|mapping| mapping.get("idx_to_tag"))
            .or_else(|| data.get("idx_to_tag"));
        if let Some(Value::Object(idx_map)) = idx_to_tag {
            if idx_map.is_empty() {
                return Err("idx_to_tag in label JSON is empty".into());
            }
            let num_classes = idx_map
                .keys()
                .filter_map(|key| key.parse::<usize>().ok())
                .max()
                .unwrap_or(0)
                + 1;
            let mut names = vec![String::new(); num_classes];
            let mut cats = vec!["general".to_string(); num_classes];
            let tag_to_cat = tag_mapping
                .as_ref()
                .and_then(|mapping| mapping.get("tag_to_category"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (key, tag) in idx_map {
                if let Ok(index) = key.parse::<usize>() {
                    if index < num_classes {
                        let tag_str = value_to_string(tag);
                        names[index] = tag_str.clone();
                        cats[index] = normalize_category_name(tag_to_cat.get(&tag_str));
                    }
                }
            }
            return finalize_labels(names, cats, "camie_json", false);
        }
        if let Some(object) = data.as_object() {
            if !object.is_empty()
                && object
                    .values()
                    .all(|value| value.is_i64() || value.is_u64())
            {
                let max_index = object
                    .values()
                    .filter_map(|value| value.as_i64())
                    .max()
                    .unwrap_or(-1);
                if max_index < 0 {
                    return Err("Tag index in JSON cannot be negative".into());
                }
                let mut names = vec![String::new(); max_index as usize + 1];
                for (tag, index) in object {
                    if let Some(idx) = index.as_i64() {
                        if idx >= 0 {
                            names[idx as usize] = tag.clone();
                        }
                    }
                }
                let general_categories = vec!["general".to_string(); names.len()];
                return finalize_labels(names, general_categories, "dict_json", false);
            }
            if object
                .keys()
                .all(|key| key.chars().all(|ch| ch.is_ascii_digit()))
            {
                let max_index = object
                    .keys()
                    .filter_map(|key| key.parse::<usize>().ok())
                    .max()
                    .unwrap_or(0);
                let mut names = vec![String::new(); max_index + 1];
                let mut cats = vec!["general".to_string(); max_index + 1];
                for (key, value) in object {
                    let Ok(index) = key.parse::<usize>() else {
                        continue;
                    };
                    if let Some(entry) = value.as_object() {
                        names[index] = entry
                            .get("name")
                            .or_else(|| entry.get("tag"))
                            .map(value_to_string)
                            .unwrap_or_default();
                        cats[index] = normalize_category_name(entry.get("category"));
                    } else {
                        names[index] = value_to_string(value);
                    }
                }
                return finalize_labels(names, cats, "dict_json", false);
            }
        }
        if let Some(items) = data.as_array() {
            if items.is_empty() {
                return Err("Unsupported JSON label file structure".into());
            }
            let mut names = Vec::with_capacity(items.len());
            let mut cats = Vec::with_capacity(items.len());
            for item in items {
                if let Some(entry) = item.as_object() {
                    names.push(
                        entry
                            .get("name")
                            .or_else(|| entry.get("tag"))
                            .map(value_to_string)
                            .unwrap_or_default(),
                    );
                    cats.push(normalize_category_name(entry.get("category")));
                } else {
                    names.push(value_to_string(item));
                    cats.push("general".into());
                }
            }
            return finalize_labels(names, cats, "list_json", false);
        }
        return Err("Unsupported JSON label file structure".into());
    }
    if extension == "txt" {
        let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        let names: Vec<String> = text
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        let cats = vec!["general".to_string(); names.len()];
        return finalize_labels(names, cats, "txt", false);
    }
    // CSV label file
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .has_headers(true)
        .from_path(path)
        .map_err(|error| format!("Failed to read CSV label file: {error}"))?;
    let headers: Vec<String> = reader
        .headers()
        .map_err(|error| error.to_string())?
        .iter()
        .map(|header| header.trim_start_matches('\u{feff}').trim().to_lowercase())
        .collect();
    if headers.is_empty() {
        return Err("CSV label file is empty".into());
    }
    let name_index = headers
        .iter()
        .position(|header| matches!(header.as_str(), "name" | "tag" | "tag_name"));
    let category_index = headers.iter().position(|header| header == "category");
    let name_index = match name_index {
        Some(index) => index,
        None if headers.len() == 1 => 0,
        None => return Err("CSV label file must contain a 'name' or 'tag' column".into()),
    };
    let mut names: Vec<String> = Vec::new();
    let mut cats: Vec<String> = Vec::new();
    if name_index == 0 && !matches!(headers[0].as_str(), "name" | "tag" | "tag_name") {
        // Headerless single-column CSV: the first row is actually a tag name.
    }
    for record in reader.records() {
        let record = record.map_err(|error| error.to_string())?;
        let name = record.get(name_index).unwrap_or("").trim().to_string();
        if name.is_empty() {
            continue;
        }
        names.push(name);
        cats.push(
            category_index
                .and_then(|index| record.get(index))
                .map(|text| normalize_category_name(Some(&json!(text))))
                .unwrap_or_else(|| "general".into()),
        );
    }
    if names.is_empty() {
        return Err("CSV label file is empty".into());
    }
    finalize_labels(names, cats, "csv", false)
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

struct ParsedConfig {
    overrides: Map<String, Value>,
    suggested_name: Option<String>,
    num_classes: Option<usize>,
    hf_hub_id: Option<String>,
    architecture: Option<String>,
}

fn close_vec3(a: [f64; 3], b: [f64; 3]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() <= 1e-3)
}

fn vec3_from(value: &Value) -> Option<[f64; 3]> {
    let items = value.as_array()?;
    if items.len() != 3 {
        return None;
    }
    Some([items[0].as_f64()?, items[1].as_f64()?, items[2].as_f64()?])
}

fn parse_model_config_json(config_path: &Path) -> Result<ParsedConfig, String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|error| format!("Failed to read config '{}': {error}", config_path.display()))?;
    let raw: Value = serde_json::from_str(&text).map_err(|error| {
        format!(
            "Failed to parse config '{}': {error}",
            config_path.display()
        )
    })?;
    let Some(raw_object) = raw.as_object() else {
        return Err(format!(
            "Config file '{}' must be a JSON object.",
            config_path.display()
        ));
    };
    let mut merged = Map::new();
    if let Some(pretrained) = raw_object.get("pretrained_cfg").and_then(Value::as_object) {
        for (key, value) in pretrained {
            merged.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in raw_object {
        merged.insert(key.clone(), value.clone());
    }
    let mut overrides = Map::new();
    // 1. Input shape / size
    let size_spec = merged
        .get("test_input_size")
        .or_else(|| merged.get("input_size"));
    if let Some(Value::Array(items)) = size_spec {
        if matches!(items.len(), 3 | 4) && items.iter().all(|v| v.as_u64().is_some_and(|n| n > 0)) {
            let dims: Vec<u64> = if items.len() == 4 {
                items[1..].iter().filter_map(Value::as_u64).collect()
            } else {
                items.iter().filter_map(Value::as_u64).collect()
            };
            if dims[0] == 3 && dims.len() >= 3 {
                overrides.insert("input_layout".into(), json!("nchw"));
                overrides.insert("input_size".into(), json!(dims[1]));
            } else if dims[2] == 3 {
                overrides.insert("input_layout".into(), json!("nhwc"));
                overrides.insert("input_size".into(), json!(dims[0]));
            }
        }
    } else if let Some(size) = size_spec.and_then(Value::as_u64) {
        overrides.insert("input_size".into(), json!(size));
    } else if let Some(size_obj) = merged.get("size").and_then(Value::as_object) {
        if let Some(dim) = size_obj
            .get("height")
            .or_else(|| size_obj.get("width"))
            .or_else(|| size_obj.get("shortest_edge"))
            .and_then(Value::as_u64)
        {
            overrides.insert("input_size".into(), json!(dim));
        }
    }
    // 2. Interpolation
    if let Some(interp) = merged.get("interpolation").and_then(Value::as_str) {
        let mapped = match interp.trim().to_lowercase().as_str() {
            "bicubic" | "cubic" => Some("bicubic"),
            "bilinear" | "linear" => Some("bilinear"),
            "lanczos" => Some("lanczos"),
            _ => None,
        };
        if let Some(mapped) = mapped {
            overrides.insert("interpolation".into(), json!(mapped));
        }
    } else if let Some(resample) = merged.get("resample").and_then(Value::as_i64) {
        let mapped = match resample {
            1 => Some("lanczos"),
            2 => Some("bilinear"),
            3 => Some("bicubic"),
            _ => None,
        };
        if let Some(mapped) = mapped {
            overrides.insert("interpolation".into(), json!(mapped));
        }
    }
    // 3. Crop / resize mode
    if let Some(crop_mode) = merged.get("crop_mode").and_then(Value::as_str) {
        match crop_mode.trim().to_lowercase().as_str() {
            "squash" => {
                overrides.insert("resize_mode".into(), json!("stretch"));
            }
            "border" | "pad" | "letterbox" => {
                let black = match merged.get("fill_color") {
                    Some(Value::Number(number)) => number.as_i64() == Some(0),
                    Some(Value::Array(items)) => {
                        items.len() == 3 && items.iter().all(|v| v.as_i64() == Some(0))
                    }
                    _ => false,
                };
                overrides.insert(
                    "resize_mode".into(),
                    json!(if black { "pad_black" } else { "pad_white" }),
                );
            }
            _ => {}
        }
    }
    // 4. Mean / std normalization & color space
    let raw_mean = merged.get("mean").or_else(|| merged.get("image_mean"));
    let raw_std = merged.get("std").or_else(|| merged.get("image_std"));
    if let (Some(mean_value), Some(std_value)) = (raw_mean, raw_std) {
        if let (Some(mean), Some(std)) = (vec3_from(mean_value), vec3_from(std_value)) {
            overrides.insert("color_space".into(), json!("rgb"));
            overrides.insert("norm_mean".into(), json!(mean));
            overrides.insert("norm_std".into(), json!(std));
            let normalization = if close_vec3(mean, IMAGENET_MEAN) && close_vec3(std, IMAGENET_STD)
            {
                "imagenet"
            } else if close_vec3(mean, [0.5; 3]) && close_vec3(std, [0.5; 3]) {
                "minus_one_to_one"
            } else if close_vec3(mean, [0.0; 3]) && close_vec3(std, [1.0; 3]) {
                "zero_to_one"
            } else {
                "custom"
            };
            overrides.insert("normalization".into(), json!(normalization));
        }
    } else if merged.get("do_rescale").and_then(Value::as_bool) == Some(false) {
        overrides.insert("normalization".into(), json!("none_255"));
    }
    let suggested_name = merged
        .get("hf_hub_id")
        .and_then(Value::as_str)
        .and_then(|value| value.trim().split('/').next_back().map(str::to_string))
        .or_else(|| {
            merged
                .get("architecture")
                .and_then(Value::as_str)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        });
    let num_classes = merged
        .get("num_classes")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .map(|value| value as usize);
    let hf_hub_id = merged
        .get("hf_hub_id")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let architecture = merged
        .get("architecture")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(ParsedConfig {
        overrides,
        suggested_name,
        num_classes,
        hf_hub_id,
        architecture,
    })
}

fn is_model_config_json(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| !ext.eq_ignore_ascii_case("json"))
        .unwrap_or(true)
    {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    for key in ["categories", "tag_map", "idx_to_tag", "tag_mapping"] {
        if map.contains_key(key) {
            return false;
        }
    }
    if map
        .get("dataset_info")
        .and_then(Value::as_object)
        .is_some_and(|info| info.contains_key("tag_mapping"))
    {
        return false;
    }
    [
        "input_size",
        "test_input_size",
        "pretrained_cfg",
        "mean",
        "std",
        "image_mean",
        "image_std",
        "interpolation",
        "crop_mode",
        "architecture",
        "hf_hub_id",
    ]
    .iter()
    .any(|key| map.contains_key(*key))
}

struct Inspection {
    model_info: Value,
    default_config: ModelInferenceConfig,
    warnings: Vec<String>,
    suggested_name: Option<String>,
}

fn inspect_onnx_and_labels(
    model_path: &Path,
    label_path: &Path,
    config_paths: &[PathBuf],
) -> Result<Inspection, String> {
    let (tag_data, label_format, is_pixai) = parse_label_file(label_path)?;
    let num_labels = tag_data.num_labels();
    let environment = super::runtime::ort_environment().map_err(|error| error.to_string())?;
    let session = Session::builder(&environment)
        .map_err(|error| {
            format!(
                "Failed to load ONNX model '{}': {error}",
                model_path.display()
            )
        })?
        .with_intra_threads(2)
        .map_err(|error| format!("Failed to configure ONNX session: {error}"))?
        .commit_from_file(model_path)
        .map_err(|error| {
            format!(
                "Failed to load ONNX model '{}': {error}",
                model_path.display()
            )
        })?;
    let inputs = session.inputs();
    if inputs.is_empty() {
        return Err("ONNX model defines no input tensors".into());
    }
    let outputs = session.outputs();
    if outputs.is_empty() {
        return Err("ONNX model defines no output tensors".into());
    }
    let input0 = &inputs[0];
    let input_name = input0.name().to_string();
    let (mut input_shape, mut input_dtype) = (Vec::<i64>::new(), "float32".to_string());
    if let ValueType::Tensor { ty, shape, .. } = input0.dtype() {
        input_shape = shape.iter().copied().collect();
        if matches!(ty, ort::value::TensorElementType::Float16) {
            input_dtype = "float16".into();
        }
    }
    let is_nchw = input_shape.len() == 4 && input_shape[1] == 3;
    let static_spatial_size = if is_nchw {
        let h = input_shape.get(2).copied().filter(|v| *v > 0);
        let w = input_shape.get(3).copied().filter(|v| *v > 0);
        h.or(w)
    } else {
        let h = input_shape.get(1).copied().filter(|v| *v > 0);
        let w = input_shape.get(2).copied().filter(|v| *v > 0);
        h.or(w)
    };
    let detected_size = static_spatial_size.unwrap_or(if is_nchw { 1008 } else { 448 });
    let fixed_batch_one = input_shape.first().copied() == Some(1);
    let mut outputs_meta = Vec::new();
    for (index, output) in outputs.iter().enumerate() {
        let (shape, ty) = match output.dtype() {
            ValueType::Tensor { ty, shape, .. } => (
                shape.iter().copied().map(Value::from).collect::<Vec<_>>(),
                format!("{ty:?}"),
            ),
            other => (Vec::new(), format!("{other:?}")),
        };
        outputs_meta.push(json!({
            "index": index,
            "name": output.name(),
            "shape": shape,
            "type": ty
        }));
    }
    let matching_output_indices: Vec<usize> = outputs_meta
        .iter()
        .filter(|out| {
            out["shape"]
                .as_array()
                .and_then(|shape| shape.last())
                .and_then(Value::as_i64)
                == Some(num_labels as i64)
        })
        .filter_map(|out| out["index"].as_u64().map(|v| v as usize))
        .collect();
    let mut warnings = Vec::new();
    let detected_output_index = if let Some(index) = matching_output_indices.last().copied() {
        index.min(15)
    } else {
        if let Some(first) = outputs_meta.first() {
            let first_last = first["shape"]
                .as_array()
                .and_then(|shape| shape.last())
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if first_last > 0 && first_last != num_labels as i64 {
                warnings.push(format!(
                    "Output tensor '{}' has {} classes, while label file '{}' defines {} tags.",
                    first["name"].as_str().unwrap_or(""),
                    first_last,
                    label_path.display(),
                    num_labels
                ));
            }
        }
        0
    };
    let raw_default = if label_format == "camie_json" {
        ModelInferenceConfig {
            batch_size: 1,
            temperature: 1.0,
            input_size: detected_size as u32,
            input_layout: if is_nchw {
                "nchw".into()
            } else {
                "nhwc".into()
            },
            color_space: "rgb".into(),
            resize_mode: "pad_white".into(),
            interpolation: "bilinear".into(),
            normalization: "imagenet".into(),
            norm_mean: IMAGENET_MEAN,
            norm_std: IMAGENET_STD,
            output_activation: "sigmoid".into(),
            output_index: detected_output_index as u32,
        }
    } else if is_nchw {
        ModelInferenceConfig {
            batch_size: 1,
            temperature: 1.0,
            input_size: detected_size as u32,
            input_layout: "nchw".into(),
            color_space: "rgb".into(),
            resize_mode: "pad_black".into(),
            interpolation: "bilinear".into(),
            normalization: "minus_one_to_one".into(),
            norm_mean: [0.5; 3],
            norm_std: [0.5; 3],
            output_activation: if is_pixai {
                "sigmoid".into()
            } else {
                "auto".into()
            },
            output_index: detected_output_index as u32,
        }
    } else {
        ModelInferenceConfig {
            batch_size: 1,
            temperature: 1.0,
            input_size: detected_size as u32,
            input_layout: "nhwc".into(),
            color_space: "bgr".into(),
            resize_mode: "pad_white".into(),
            interpolation: "bicubic".into(),
            normalization: "none_255".into(),
            norm_mean: [0.5; 3],
            norm_std: [0.5; 3],
            output_activation: "auto".into(),
            output_index: detected_output_index as u32,
        }
    };
    let mut config_overrides: Map<String, Value> = Map::new();
    let mut suggested_name: Option<String> = None;
    let mut parsed_meta_extra: Map<String, Value> = Map::new();
    for cfg_path in config_paths {
        let parsed = parse_model_config_json(cfg_path)?;
        for (key, value) in parsed.overrides {
            config_overrides.insert(key, value);
        }
        if suggested_name.is_none() && parsed.suggested_name.is_some() {
            suggested_name = parsed.suggested_name;
        }
        if let Some(hf_hub_id) = parsed.hf_hub_id {
            parsed_meta_extra.insert("hf_hub_id".into(), json!(hf_hub_id));
        }
        if let Some(architecture) = parsed.architecture {
            parsed_meta_extra.insert("architecture".into(), json!(architecture));
        }
        if let Some(classes) = parsed.num_classes {
            if classes != num_labels {
                warnings.push(format!(
                    "Config '{}' declares num_classes={}, while label file '{}' defines {} tags.",
                    cfg_path.display(),
                    classes,
                    label_path.display(),
                    num_labels
                ));
            }
        }
    }
    if let Some(static_size) = static_spatial_size {
        if let Some(config_size) = config_overrides.get("input_size").and_then(Value::as_i64) {
            if config_size != static_size {
                warnings.push(format!(
                    "ONNX input tensor requires static size {static_size}, keeping {static_size} instead of config input_size {config_size}."
                ));
                config_overrides.insert("input_size".into(), json!(static_size));
            }
        }
    }
    let detected_config = clamp_model_config(Some(&Value::Object(config_overrides)), &raw_default);
    let mut model_info = Map::new();
    model_info.insert("input_name".into(), json!(input_name));
    model_info.insert("input_shape".into(), json!(input_shape));
    model_info.insert("input_dtype".into(), json!(input_dtype));
    model_info.insert("fixed_batch_one".into(), json!(fixed_batch_one));
    model_info.insert("outputs".into(), json!(outputs_meta));
    model_info.insert("num_labels".into(), json!(num_labels));
    model_info.insert("label_format".into(), json!(label_format));
    for (key, value) in parsed_meta_extra {
        model_info.insert(key, value);
    }
    Ok(Inspection {
        model_info: Value::Object(model_info),
        default_config: detected_config,
        warnings,
        suggested_name,
    })
}

fn slugify(name: &str) -> String {
    let ascii: String = name
        .to_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in ascii.chars() {
        if ch == '-' {
            if !last_dash {
                out.push(ch);
            }
            last_dash = true;
        } else {
            out.push(ch);
            last_dash = false;
        }
    }
    let trimmed = out.trim_matches(|ch| ch == '-' || ch == '.' || ch == '_');
    let shortened: String = trimmed.chars().take(64).collect();
    let final_slug = shortened.trim_matches(|ch| ch == '-' || ch == '.' || ch == '_');
    if final_slug.is_empty() {
        "model".into()
    } else {
        final_slug.to_string()
    }
}

fn load_meta(data_dir: &Path) -> BTreeMap<String, Value> {
    std::fs::read(meta_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.as_object().cloned())
        .map(|object| object.into_iter().collect())
        .unwrap_or_default()
}

fn save_meta(data_dir: &Path, meta: &BTreeMap<String, Value>) -> Result<(), String> {
    let target = meta_path(data_dir);
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = target.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    let map: Map<String, Value> = meta
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let bytes =
        serde_json::to_vec_pretty(&Value::Object(map)).map_err(|error| error.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|error| error.to_string())?;
    std::fs::rename(&tmp, &target).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        error.to_string()
    })
}

pub fn create_staging_dir(data_dir: &Path) -> Result<PathBuf, String> {
    let root = custom_models_dir(data_dir).join(".staging");
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let stage = root.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::create_dir_all(&stage).map_err(|error| error.to_string())?;
    Ok(stage)
}

pub fn cleanup_staging_dir(stage: &Path) {
    let _ = std::fs::remove_dir_all(stage);
}

pub fn safe_model_dir(data_dir: &Path, slug: &str) -> Result<PathBuf, String> {
    if slug.is_empty()
        || slug.contains('/')
        || slug.contains('\\')
        || slug.contains("..")
        || slug.starts_with('.')
    {
        return Err("Invalid custom model slug".into());
    }
    let root = custom_models_dir(data_dir)
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let candidate = root.join(slug);
    if candidate.parent() != Some(root.as_path()) {
        return Err("Custom model path escapes storage root".into());
    }
    Ok(candidate)
}

pub fn install_from_staging(
    data_dir: &Path,
    staging_dir: &Path,
    display_name: &str,
) -> Result<(Value, Vec<String>), String> {
    let mut model_files = Vec::new();
    let mut label_files = Vec::new();
    let mut config_files = Vec::new();
    let mut extra_files = Vec::new();
    let mut total_bytes = 0u64;
    let mut entries: Vec<PathBuf> = std::fs::read_dir(staging_dir)
        .map_err(|error| error.to_string())?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for item in entries {
        let meta = std::fs::symlink_metadata(&item).map_err(|error| error.to_string())?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Uploaded bundle contains invalid non-regular files".into());
        }
        let filename = item
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_string();
        let (_, role) = classify_uploaded_filename(&filename)?;
        total_bytes += meta.len();
        match role {
            "model" => model_files.push(item),
            "config" => config_files.push(item),
            "label" => {
                if is_model_config_json(&item) {
                    config_files.push(item);
                } else {
                    label_files.push(item);
                }
            }
            _ => extra_files.push(item),
        }
    }
    if model_files.is_empty() {
        return Err("Exactly one .onnx model file is required (none provided).".into());
    }
    if model_files.len() > 1 {
        return Err(format!(
            "Exactly one .onnx model file is allowed per custom model (got {}).",
            model_files.len()
        ));
    }
    if label_files.is_empty() {
        return Err("A tag label file (.csv, .json, or .txt) is required.".into());
    }
    if label_files.len() > 1 {
        return Err(format!(
            "Exactly one tag label file is allowed per custom model (got {}).",
            label_files.len()
        ));
    }
    let model_file = model_files[0].clone();
    let label_file = label_files[0].clone();
    let inspection = inspect_onnx_and_labels(&model_file, &label_file, &config_files)?;
    let mut clean_name = display_name.trim().to_string();
    if clean_name.is_empty() {
        if let Some(suggested) = &inspection.suggested_name {
            clean_name = suggested.clone();
        } else {
            let stem = model_file
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("")
                .trim()
                .to_string();
            clean_name = if stem.is_empty() || stem.eq_ignore_ascii_case("model") {
                "custom-onnx-model".into()
            } else {
                stem
            };
        }
    }
    clean_name = clean_name
        .chars()
        .take(80)
        .collect::<String>()
        .trim()
        .to_string();
    let mut meta = load_meta(data_dir);
    let mut existing_slugs: HashSet<String> = meta
        .values()
        .filter_map(|entry| {
            entry
                .get("slug")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    if let Ok(read_dir) = std::fs::read_dir(custom_models_dir(data_dir)) {
        for child in read_dir.flatten() {
            let path = child.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|v| v.to_str()) {
                    if !name.starts_with('.') {
                        existing_slugs.insert(name.to_string());
                    }
                }
            }
        }
    }
    let base_slug = slugify(&clean_name);
    let mut slug = base_slug.clone();
    let mut counter = 2;
    while existing_slugs.contains(&slug) {
        slug = format!("{base_slug}-{counter}");
        counter += 1;
        if counter > 10_000 {
            return Err("Could not generate a unique custom model identifier".into());
        }
    }
    let model_id = format!("{CUSTOM_MODEL_PREFIX}{slug}");
    let dest_dir = safe_model_dir(data_dir, &slug)?;
    if let Err(error) = std::fs::rename(staging_dir, &dest_dir) {
        return Err(format!("Unable to move uploaded model into place: {error}"));
    }
    let cfg_dict = super::model_config::config_json(&inspection.default_config);
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let entry = json!({
        "id": model_id,
        "slug": slug,
        "display_name": clean_name,
        "model_file": model_file.file_name().and_then(|v| v.to_str()).unwrap_or("model.onnx"),
        "label_file": label_file.file_name().and_then(|v| v.to_str()).unwrap_or("labels.csv"),
        "config_files": config_files.iter().filter_map(|p| p.file_name().and_then(|v| v.to_str())).collect::<Vec<_>>(),
        "extra_files": extra_files.iter().filter_map(|p| p.file_name().and_then(|v| v.to_str())).collect::<Vec<_>>(),
        "size_bytes": total_bytes,
        "model_info": inspection.model_info,
        "default_config": cfg_dict,
        "config": cfg_dict,
        "created_at": created_at
    });
    meta.insert(model_id, entry.clone());
    save_meta(data_dir, &meta)?;
    Ok((entry, inspection.warnings))
}

pub fn list_models(data_dir: &Path) -> Vec<Value> {
    load_meta(data_dir).into_values().collect()
}

pub fn get_model(data_dir: &Path, model_id: &str) -> Option<Value> {
    load_meta(data_dir).remove(model_id)
}

pub fn model_paths(data_dir: &Path, model_id: &str) -> Result<(PathBuf, PathBuf), String> {
    let entry = get_model(data_dir, model_id)
        .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
    let slug = entry
        .get("slug")
        .and_then(Value::as_str)
        .ok_or_else(|| "Custom model entry is missing slug".to_string())?;
    let model_dir = safe_model_dir(data_dir, slug)?;
    let model_fname = sanitize_uploaded_filename(
        entry
            .get("model_file")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    let label_fname = sanitize_uploaded_filename(
        entry
            .get("label_file")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    let model_path = model_dir.join(&model_fname);
    let label_path = model_dir.join(&label_fname);
    if !model_path.is_file() || !label_path.is_file() {
        return Err("Custom model files are missing on disk".into());
    }
    Ok((model_path, label_path))
}

pub fn entry_default_config(entry: &Value) -> ModelInferenceConfig {
    let base = ModelInferenceConfig::default();
    let raw = entry.get("default_config");
    clamp_model_config(raw, &base)
}

pub fn entry_effective_config(entry: &Value) -> ModelInferenceConfig {
    let default_cfg = entry_default_config(entry);
    clamp_model_config(entry.get("config"), &default_cfg)
}

pub fn effective_config(data_dir: &Path, model_id: &str) -> Result<ModelInferenceConfig, String> {
    let entry = get_model(data_dir, model_id)
        .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
    Ok(entry_effective_config(&entry))
}

pub fn update_config(
    data_dir: &Path,
    model_id: &str,
    raw_config: &Value,
) -> Result<ModelInferenceConfig, String> {
    let mut meta = load_meta(data_dir);
    let entry = meta
        .get_mut(model_id)
        .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
    let default_cfg = entry_default_config(entry);
    let mut merged =
        serde_json::to_value(entry_effective_config(entry)).unwrap_or_else(|_| json!({}));
    if let (Some(target), Some(source)) = (merged.as_object_mut(), raw_config.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    let clamped = clamp_model_config(Some(&merged), &default_cfg);
    entry["config"] = super::model_config::config_json(&clamped);
    save_meta(data_dir, &meta)?;
    Ok(clamped)
}

pub fn delete_model(data_dir: &Path, model_id: &str) -> Result<Value, String> {
    let mut meta = load_meta(data_dir);
    let entry = meta
        .remove(model_id)
        .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
    if let Some(slug) = entry.get("slug").and_then(Value::as_str) {
        if let Ok(model_dir) = safe_model_dir(data_dir, slug) {
            if model_dir.is_dir() {
                let _ = std::fs::remove_dir_all(model_dir);
            }
        }
    }
    save_meta(data_dir, &meta)?;
    Ok(entry)
}

/// Build a `/api/ai-tagger/models` descriptor for a custom model entry.
pub fn descriptor(entry: &Value, loaded_model: Option<&str>) -> Value {
    let model_id = entry.get("id").and_then(Value::as_str).unwrap_or("");
    let default_cfg = entry_default_config(entry);
    let effective_cfg = entry_effective_config(entry);
    let model_info = entry
        .get("model_info")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let fixed_batch_one = model_info
        .get("fixed_batch_one")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let size_bytes = entry.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
    json!({
        "id": model_id,
        "name": model_id,
        "display_name": entry.get("display_name").and_then(Value::as_str).unwrap_or(model_id),
        "is_custom": true,
        "is_downloaded": true,
        "is_loaded": loaded_model == Some(model_id),
        "is_downloading": false,
        "download_size_mb": (size_bytes as f64 / (1024.0 * 1024.0)).round() / 10.0,
        "optimal_batch_size": default_cfg.batch_size,
        "fixed_batch_one": fixed_batch_one,
        "speed_rank": 99,
        "accuracy_rank": 99,
        "default_config": super::model_config::config_json(&default_cfg),
        "effective_config": super::model_config::config_json(&effective_cfg),
        "model_info": model_info
    })
}

/// Effective inference config for a local model id (built-in pixai or custom).
pub fn local_model_config(
    data_dir: &Path,
    model_settings: &BTreeMap<String, Value>,
    model_name: &str,
) -> ModelInferenceConfig {
    if model_name == MODEL_NAME {
        let base = ModelInferenceConfig::pixai_default();
        match model_settings.get(MODEL_NAME) {
            Some(overrides) if overrides.is_object() => {
                super::model_config::merge_model_config(&base, overrides)
            }
            _ => base,
        }
    } else {
        effective_config(data_dir, model_name).unwrap_or_default()
    }
}
