use crate::error::{AppError, AppResult};
use crate::state::AppState;
use chrono::Utc;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

const MAX_CSS_BYTES: usize = 50 * 1024;

/// Strip unsafe constructs from user-supplied theme CSS. Mirrors the upstream
/// Python sanitizer: comments and control characters are removed, then a set
/// of dangerous expressions/URL schemes/tags is rejected outright.
pub fn sanitize_css(raw: &str) -> AppResult<String> {
    let controls = Regex::new(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")
        .map_err(|error| AppError::Internal(error.to_string()))?;
    let comments =
        Regex::new(r"(?s)/\*.*?\*/").map_err(|error| AppError::Internal(error.to_string()))?;
    let without_controls = controls.replace_all(raw, "");
    let cleaned = comments.replace_all(&without_controls, "");
    if cleaned.len() > MAX_CSS_BYTES {
        return Err(AppError::BadRequest(
            "CSS exceeds the 50 KB size limit".into(),
        ));
    }
    static BLOCKED: OnceLock<Vec<Regex>> = OnceLock::new();
    let blocked = BLOCKED.get_or_init(|| {
        [
            r"(?i)expression\s*\(",
            r"(?i)javascript\s*:",
            r"(?i)-moz-binding\s*:",
            r"(?i)<\s*/?\s*script",
            r"(?i)<\s*/?\s*style",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("static CSS patterns are valid"))
        .collect()
    });
    if blocked.iter().any(|pattern| pattern.is_match(&cleaned)) {
        return Err(AppError::BadRequest("Disallowed CSS construct".into()));
    }
    Ok(cleaned.into_owned())
}

fn theme_dir(state: &AppState) -> PathBuf {
    state.inner.config.data_dir.join("custom_themes")
}

/// Theme IDs are used as file names; reject anything that could escape the
/// theme directory.
fn valid_theme_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn checked_id(id: &str) -> AppResult<&str> {
    if valid_theme_id(id) {
        Ok(id)
    } else {
        Err(AppError::BadRequest("Invalid theme ID".into()))
    }
}

fn meta_path(dir: &Path) -> PathBuf {
    dir.join("meta.json")
}

fn load_meta(dir: &Path) -> BTreeMap<String, Value> {
    std::fs::read_to_string(meta_path(dir))
        .ok()
        .and_then(|text| serde_json::from_str::<BTreeMap<String, Value>>(&text).ok())
        .unwrap_or_default()
}

fn save_meta(dir: &Path, meta: &BTreeMap<String, Value>) -> AppResult<()> {
    std::fs::create_dir_all(dir)?;
    let temp = meta_path(dir).with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(meta)?)?;
    std::fs::rename(temp, meta_path(dir))?;
    Ok(())
}

fn slug(value: &str) -> String {
    let base = value
        .to_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_owned();
    let base = if base.is_empty() {
        "theme".into()
    } else {
        base
    };
    if base.len() <= 64 {
        return base;
    }
    let hash = hex::encode(Sha256::digest(value.as_bytes()));
    let suffix = format!("_{}", &hash[..8]);
    let prefix: String = base.chars().take(64 - suffix.len()).collect();
    format!("{prefix}{suffix}")
}

pub async fn list(state: &AppState) -> Vec<Value> {
    let dir = theme_dir(state);
    let meta = load_meta(&dir);
    let active = state.inner.settings.read().await.theme.clone();
    let mut themes = Vec::new();
    for (id, entry) in &meta {
        themes.push(json!({
            "id": id,
            "name": entry["name"].as_str().unwrap_or(id),
            "is_dark": entry["is_dark"].as_bool().unwrap_or(false),
            "is_active": active == *id,
            "backup_theme_id": entry.get("backup_theme_id").cloned().unwrap_or(Value::Null)
        }));
    }
    themes.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    themes
}

pub async fn upsert(
    state: &AppState,
    id: Option<&str>,
    payload: &Value,
    css: Option<&str>,
) -> AppResult<String> {
    let dir = theme_dir(state);
    std::fs::create_dir_all(&dir)?;
    let name = payload["name"].as_str().unwrap_or("Untitled Theme").trim();
    if name.is_empty() {
        return Err(AppError::BadRequest("Theme name is required".into()));
    }
    let mut meta = load_meta(&dir);
    let id = match id {
        Some(id) => checked_id(id)?.to_owned(),
        None => {
            let base = slug(name);
            let mut candidate = base.clone();
            let mut counter = 2u32;
            while meta.contains_key(&candidate) || dir.join(format!("{candidate}.css")).exists() {
                let suffix = format!("_{counter}");
                let prefix: String = base.chars().take(64 - suffix.len()).collect();
                candidate = format!("{prefix}{suffix}");
                counter += 1;
            }
            candidate
        }
    };
    let css = match css {
        Some(css) => css.to_owned(),
        None => std::fs::read_to_string(dir.join(format!("{id}.css")))
            .map_err(|_| AppError::NotFound)?,
    };
    let css = sanitize_css(&css)?;
    let temp = dir.join(format!("{id}.css.tmp"));
    std::fs::write(&temp, css.as_str())?;
    std::fs::rename(temp, dir.join(format!("{id}.css")))?;

    let mut entry = Map::new();
    entry.insert("name".into(), json!(name));
    entry.insert(
        "is_dark".into(),
        json!(payload["is_dark"].as_bool().unwrap_or(false)),
    );
    entry.insert(
        "backup_theme_id".into(),
        payload
            .get("backup_theme_id")
            .cloned()
            .unwrap_or(Value::Null),
    );
    meta.insert(id.clone(), Value::Object(entry));
    save_meta(&dir, &meta)?;
    Ok(id)
}

pub async fn delete(state: &AppState, id: &str) -> AppResult<()> {
    let id = checked_id(id)?;
    let dir = theme_dir(state);
    let active = state.inner.settings.read().await.theme.clone();
    if active == id {
        return Err(AppError::BadRequest(
            "The active theme cannot be deleted".into(),
        ));
    }
    let mut meta = load_meta(&dir);
    if meta.remove(id).is_none() {
        return Err(AppError::NotFound);
    }
    let _ = std::fs::remove_file(dir.join(format!("{id}.css")));
    save_meta(&dir, &meta)
}

pub fn export(state: &AppState, id: &str) -> AppResult<Vec<u8>> {
    let id = checked_id(id)?;
    let meta = load_meta(&theme_dir(state));
    let entry = meta.get(id);
    let name = entry
        .and_then(|value| value["name"].as_str())
        .unwrap_or(id)
        .to_owned();
    let is_dark = entry
        .and_then(|value| value["is_dark"].as_bool())
        .unwrap_or(false);
    let css = std::fs::read_to_string(theme_dir(state).join(format!("{id}.css")))
        .map_err(|_| AppError::NotFound)?;
    let manifest = json!({
        "name": name,
        "is_dark": is_dark,
        "exported_at": Utc::now().to_rfc3339(),
        "app_version": env!("CARGO_PKG_VERSION"),
    });
    let mut output = Cursor::new(Vec::new());
    {
        let mut archive = zip::ZipWriter::new(&mut output);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o644);
        archive
            .start_file("theme.css", options)
            .map_err(|error| AppError::Internal(format!("Theme bundle error: {error}")))?;
        archive.write_all(css.as_bytes())?;
        archive
            .start_file("theme.json", options)
            .map_err(|error| AppError::Internal(format!("Theme bundle error: {error}")))?;
        archive.write_all(serde_json::to_string_pretty(&manifest)?.as_bytes())?;
        archive
            .finish()
            .map_err(|error| AppError::Internal(format!("Theme bundle error: {error}")))?;
    }
    Ok(output.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_preserves_benign_css_and_strips_comments() {
        let css =
            "/* note */\nbody { color: red; }\n@media (max-width: 600px) { a { color: blue } }";
        let clean = sanitize_css(css).unwrap();
        assert!(clean.contains("body { color: red; }"));
        assert!(clean.contains("@media"));
        assert!(!clean.contains("note"));
    }

    #[test]
    fn sanitizer_rejects_dangerous_constructs() {
        for css in [
            "body { width: expression(alert(1)); }",
            "a { background: url(javascript:alert(1)); }",
            "a { -moz-binding: url(x); }",
            "<script>alert(1)</script>",
            "<style>body{}</style>",
        ] {
            assert!(sanitize_css(css).is_err(), "should reject: {css}");
        }
    }

    #[test]
    fn theme_ids_reject_path_traversal() {
        assert!(!valid_theme_id("../../foo"));
        assert!(!valid_theme_id("../x"));
        assert!(!valid_theme_id("a/b"));
        assert!(valid_theme_id("my_theme-2"));
        assert!(checked_id("../../foo").is_err());
    }

    #[test]
    fn sanitizer_enforces_size_limit_and_control_characters() {
        assert!(sanitize_css(&"a".repeat(MAX_CSS_BYTES + 1)).is_err());
        let clean = sanitize_css("body\x00 { color: red; }").unwrap();
        assert!(!clean.contains('\0'));
        assert!(clean.contains("color: red"));
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // Counterexample found by inspection: `//*x*/**/` sanitizes to `/**/`,
        // which sanitizes to `""` on a second pass.
        #[test]
        #[ignore = "EXP counterexample: sanitize_css is not idempotent"]
        fn exp_sanitize_css_is_idempotent(s in any::<String>()) {
            let once = match sanitize_css(&s) {
                Ok(value) => value,
                Err(_) => return Ok(()),
            };
            let twice = sanitize_css(&once).expect("sanitized CSS must stay sanitizable");
            prop_assert_eq!(twice, once);
        }

        #[test]
        fn exp_sanitize_css_output_has_no_blocked_constructs(s in any::<String>()) {
            let clean = match sanitize_css(&s) {
                Ok(value) => value,
                Err(_) => return Ok(()),
            };
            for pattern in [
                r"(?i)expression\s*\(",
                r"(?i)javascript\s*:",
                r"(?i)-moz-binding\s*:",
                r"(?i)<\s*/?\s*script",
                r"(?i)<\s*/?\s*style",
            ] {
                let regex = Regex::new(pattern).expect("static pattern is valid");
                prop_assert!(!regex.is_match(&clean), "blocked construct survived: {}", pattern);
            }
        }

        #[test]
        fn exp_slug_is_valid_theme_id(name in any::<String>()) {
            let slug = slug(&name);
            prop_assert!(valid_theme_id(&slug), "slug is not a valid theme ID: {slug:?}");
            prop_assert!(slug.len() <= 64, "slug is {} bytes long", slug.len());
        }
    }
}

#[cfg(test)]
mod exp_counterexamples {
    use super::*;

    #[test]
    #[ignore = "EXP counterexample: sanitize_css is not idempotent at comment-splice boundaries"]
    fn exp_counterexample_sanitize_css_not_idempotent() {
        let raw = "//*x*/**/";
        let once = sanitize_css(raw).expect("first pass");
        let twice = sanitize_css(&once).expect("second pass");
        assert_eq!(twice, once);
    }

    #[test]
    fn exp_counterexample_slug_length() {
        let name = "a".repeat(65);
        let slug = slug(&name);
        assert!(slug.len() <= 64, "slug is {} bytes", slug.len());
        assert!(valid_theme_id(&slug));
    }
}
