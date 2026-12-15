use crate::auth::authenticate;
use crate::error::AppResult;
use crate::state::AppState;
use axum::http::{HeaderMap, Uri};
use axum::response::Html;
use chrono::Datelike;
use minijinja::Value;
use serde_json::json;
use std::collections::BTreeMap;

pub type TemplateContext = BTreeMap<String, Value>;

fn json_value(value: serde_json::Value) -> Value {
    Value::from(minijinja::value::Serde(value))
}

fn json_for_script_str(value: &str) -> String {
    value
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

/// Serialize JSON for embedding inside an HTML `<script type="application/json">`
/// block. Escaping `<` prevents a stored value from closing the script element.
fn json_for_script(value: &serde_json::Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".into())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

pub async fn render(
    state: &AppState,
    template_name: &str,
    mut context: TemplateContext,
    headers: &HeaderMap,
    uri: &Uri,
) -> AppResult<Html<String>> {
    let settings = state.inner.settings.read().await.clone();
    let csp_nonce = headers
        .get("x-csp-nonce")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let auth = authenticate(state, headers, uri).await?;
    let is_admin = state.inner.demo_mode || auth.user.is_some();
    let translations = state.inner.translations_arc.clone();
    let translations_json = json_for_script_str(&state.inner.translations_json_arc);
    let language = settings.language.clone();
    let require_auth = settings.require_auth;
    let blur = settings.blur_explicit_thumbnails;
    let app_name = settings.app_name.clone();
    let custom_background = crate::custom_background::sanitize_custom_background(
        settings
            .extra
            .get("custom_background")
            .unwrap_or(&serde_json::Value::Null),
    );
    let custom_background_url = crate::custom_background::custom_background_render_url(
        &state.inner.config.data_dir,
        &custom_background,
    );
    let keybindings = settings
        .extra
        .get("keybindings")
        .cloned()
        .unwrap_or_else(|| json!({ "bindings": {} }));
    let theme_path = format!("/static/css/themes/{}.css", settings.theme);
    let sidebar_filter_mode = settings.sidebar_filter_mode.clone();

    context.insert("app_name".into(), Value::from(app_name));
    context.insert("app_version".into(), Value::from(env!("CARGO_PKG_VERSION")));
    context.insert(
        "cache_buster".into(),
        Value::from(state.inner.static_rev.to_string()),
    );
    context.insert("request_path".into(), Value::from(uri.path().to_owned()));
    context.insert("csp_nonce".into(), Value::from(csp_nonce));
    context.insert(
        "query_string".into(),
        Value::from(uri.query().unwrap_or("").to_owned()),
    );
    context.insert(
        "current_theme".into(),
        json_value(json!({ "css_path": theme_path })),
    );
    context.insert(
        "sidebar_filter_mode".into(),
        Value::from(sidebar_filter_mode),
    );
    context.insert("sidebar_custom_buttons".into(), json_value(json!([])));
    context.insert("default_sort".into(), Value::from(settings.default_sort));
    context.insert("default_order".into(), Value::from(settings.default_order));
    context.insert(
        "popular_tags_mode".into(),
        Value::from(settings.popular_tags_mode),
    );
    context.insert(
        "popular_tags_limit".into(),
        Value::from(settings.popular_tags_limit),
    );
    context.insert(
        "settings".into(),
        json_value(json!({
            "APP_NAME": settings.app_name,
            "DB_HOST": std::env::var("POSTGRES_HOST").unwrap_or_else(|_| "db".into()),
            "DB_PORT": std::env::var("POSTGRES_PORT").unwrap_or_else(|_| "5432".into()),
            "DB_NAME": std::env::var("POSTGRES_DB").unwrap_or_else(|_| "blombooru".into()),
            "DB_USER": std::env::var("POSTGRES_USER").unwrap_or_else(|_| "postgres".into()),
            "DB_PASSWORD": "",
            "REDIS_ENABLED": false,
            "REDIS_HOST": "redis",
            "REDIS_PORT": 6379,
            "REDIS_DB": 0,
            "REDIS_PASSWORD": ""
        })),
    );

    context.insert(
        "t".into(),
        Value::from_function(move |key: String| -> String {
            translations.get(&key).cloned().unwrap_or(key)
        }),
    );
    context.insert(
        "current_language".into(),
        Value::from_function(move || language.clone()),
    );
    context.insert(
        "available_languages".into(),
        Value::from_function(|| {
            vec![
                json_value(json!({ "id": "en", "name": "English", "native_name": "English" })),
                json_value(json!({ "id": "ru", "name": "Russian", "native_name": "Русский" })),
                json_value(json!({ "id": "sv", "name": "Swedish", "native_name": "Svenska" })),
                json_value(json!({ "id": "zh-cn", "name": "Chinese", "native_name": "简体中文" })),
            ]
        }),
    );
    context.insert(
        "require_auth".into(),
        Value::from_function(move || require_auth),
    );
    context.insert(
        "blur_explicit_thumbnails".into(),
        Value::from_function(move || blur),
    );
    context.insert(
        "get_current_year".into(),
        Value::from_function(|| chrono::Utc::now().year()),
    );
    context.insert(
        "get_translations_json".into(),
        Value::from_function(move || translations_json.clone()),
    );
    context.insert(
        "get_keybindings_json".into(),
        Value::from_function(move || json_for_script(&keybindings)),
    );
    context.insert(
        "get_supported_formats_json".into(),
        Value::from_function(|| {
            r#"{
  ".jpg":{"category":"image","mime_type":"image/jpeg","aliases":[".jpeg"]},
  ".png":{"category":"image","mime_type":"image/png","aliases":[]},
  ".webp":{"category":"image","mime_type":"image/webp","aliases":[]},
  ".gif":{"category":"image","mime_type":"image/gif","aliases":[]},
  ".bmp":{"category":"image","mime_type":"image/bmp","aliases":[]},
  ".tiff":{"category":"image","mime_type":"image/tiff","aliases":[".tif"]},
  ".jxl":{"category":"image","mime_type":"image/jxl","aliases":[]},
  ".heic":{"category":"image","mime_type":"image/heic","aliases":[".heif"]},
  ".avif":{"category":"image","mime_type":"image/avif","aliases":[]},
  ".mp4":{"category":"video","mime_type":"video/mp4","aliases":[]},
  ".webm":{"category":"video","mime_type":"video/webm","aliases":[]},
  ".mov":{"category":"video","mime_type":"video/quicktime","aliases":[]},
  ".m4v":{"category":"video","mime_type":"video/x-m4v","aliases":[]},
  ".mkv":{"category":"video","mime_type":"video/x-matroska","aliases":[]},
  ".avi":{"category":"video","mime_type":"video/x-msvideo","aliases":[]}
}"#
        }),
    );
    context.insert(
        "custom_background".into(),
        Value::from_function(move || json_value(custom_background.clone())),
    );
    context.insert(
        "custom_background_url".into(),
        Value::from_function(move || -> Value {
            match &custom_background_url {
                Some(url) => Value::from(url.clone()),
                None => Value::from(()),
            }
        }),
    );
    context.insert(
        "is_admin".into(),
        Value::from_function(move |_request: Value| is_admin),
    );
    context.insert(
        "canonicalize_query".into(),
        Value::from_function(|query: String| query.trim().to_owned()),
    );

    let template = state.inner.templates.get_template(template_name)?;
    let html = template.render(Value::from_object(context))?;
    Ok(Html(html))
}

pub fn page_context() -> TemplateContext {
    let mut context = TemplateContext::new();
    context.insert("is_login_page".into(), Value::from(false));
    context.insert("is_shared_page".into(), Value::from(false));
    context.insert("show_header".into(), Value::from(true));
    context.insert("show_footer".into(), Value::from(true));
    context
}
