//! External AI tagger support (upstream v2.1.0).
//!
//! Blombooru can offload tag inference over HTTP to a remote machine. This
//! module ports the upstream Python `external_client.py` / `external_parser.py`
//! / `aggregate_external_frame_tags` behaviour: provider config validation and
//! merging, secret masking, HTTP clients for the Blombooru Tagger API, Danbooru
//! Autotagger and generic HTTP endpoints, tolerant response parsing, local
//! category resolution and multi-frame consistency aggregation.

use super::{normalize_category, PredictedTag, TagBlacklist};
use crate::error::AppError;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

pub const PROVIDER_BLOMBOORU_TAGGER: &str = "blombooru_tagger";
pub const PROVIDER_DANBOORU_AUTOTAGGER: &str = "danbooru_autotagger";
pub const PROVIDER_GENERIC: &str = "generic";
pub const VALID_EXTERNAL_PROVIDERS: [&str; 3] = [
    PROVIDER_BLOMBOORU_TAGGER,
    PROVIDER_DANBOORU_AUTOTAGGER,
    PROVIDER_GENERIC,
];
pub const VALID_REQUEST_FORMATS: [&str; 2] = ["multipart", "json_base64"];
pub const DEFAULT_EXTERNAL_TIMEOUT: u32 = 60;
pub const DEFAULT_FRAME_MAX_SIDE: u32 = 768;
const BLOCKED_HOSTNAMES: [&str; 3] = ["metadata.google.internal", "metadata.goog", "instance-data"];

pub const MSG_UNREACHABLE: &str = "admin.ai_tagger.error_external_unreachable";
pub const MSG_TIMEOUT: &str = "admin.ai_tagger.error_external_timeout";
pub const MSG_AUTH: &str = "admin.ai_tagger.error_external_auth";
pub const MSG_INVALID_URL: &str = "admin.ai_tagger.error_external_invalid_url";
pub const MSG_INVALID_PROVIDER: &str = "admin.ai_tagger.error_external_invalid_provider";
pub const MSG_INVALID_RESPONSE: &str = "admin.ai_tagger.error_external_invalid_response";
pub const MSG_MODEL_REQUIRED: &str = "admin.ai_tagger.error_external_model_required";
pub const MSG_UNSUPPORTED_ACTION: &str = "admin.ai_tagger.error_external_unsupported_action";

#[derive(Debug, Clone)]
pub struct ExternalError {
    pub message_key: &'static str,
    pub http_status: StatusCode,
    pub detail: String,
}

impl ExternalError {
    pub fn config(message_key: &'static str, detail: impl Into<String>) -> Self {
        Self {
            message_key,
            http_status: StatusCode::BAD_REQUEST,
            detail: detail.into(),
        }
    }
    pub fn unreachable(detail: impl Into<String>) -> Self {
        Self {
            message_key: MSG_UNREACHABLE,
            http_status: StatusCode::BAD_GATEWAY,
            detail: detail.into(),
        }
    }
    pub fn timeout(detail: impl Into<String>) -> Self {
        Self {
            message_key: MSG_TIMEOUT,
            http_status: StatusCode::GATEWAY_TIMEOUT,
            detail: detail.into(),
        }
    }
    pub fn auth(detail: impl Into<String>) -> Self {
        Self {
            message_key: MSG_AUTH,
            http_status: StatusCode::BAD_GATEWAY,
            detail: detail.into(),
        }
    }
    pub fn response(detail: impl Into<String>) -> Self {
        Self {
            message_key: MSG_INVALID_RESPONSE,
            http_status: StatusCode::BAD_GATEWAY,
            detail: detail.into(),
        }
    }
    pub fn remote(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            message_key: MSG_INVALID_RESPONSE,
            http_status: status,
            detail: detail.into(),
        }
    }
    pub fn into_app_error(self) -> AppError {
        // Upstream surfaces the i18n message key as the HTTP error detail.
        let detail =
            if self.message_key == MSG_INVALID_RESPONSE && self.detail.starts_with("admin.") {
                self.detail
            } else {
                self.message_key.to_string()
            };
        AppError::External(self.http_status, detail)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalSettings {
    pub enabled: bool,
    pub provider: String,
    pub url: String,
    pub api_key: String,
    pub auth_header: String,
    pub auth_prefix: String,
    pub request_format: String,
    pub image_field: String,
    pub base64_data_uri: bool,
    pub model_name: String,
    pub timeout_seconds: u32,
    pub fallback_to_local: bool,
    pub model_settings: BTreeMap<String, Value>,
}

impl Default for ExternalSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: PROVIDER_BLOMBOORU_TAGGER.into(),
            url: String::new(),
            api_key: String::new(),
            auth_header: "Authorization".into(),
            auth_prefix: "Bearer".into(),
            request_format: "multipart".into(),
            image_field: "file".into(),
            base64_data_uri: false,
            model_name: String::new(),
            timeout_seconds: DEFAULT_EXTERNAL_TIMEOUT,
            fallback_to_local: false,
            model_settings: BTreeMap::new(),
        }
    }
}

impl ExternalSettings {
    pub fn provider_or_default(&self) -> &str {
        if self.provider.trim().is_empty() {
            PROVIDER_BLOMBOORU_TAGGER
        } else {
            self.provider.as_str()
        }
    }

    pub fn masked_json(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        let has_key = !self.api_key.trim().is_empty();
        value["api_key"] = json!(if has_key { "***" } else { "" });
        value["has_api_key"] = json!(has_key);
        value
    }
}

pub fn clamp_external_timeout(value: Option<f64>, default: u32) -> u32 {
    let number = value.unwrap_or(default as f64).round();
    if !number.is_finite() {
        return default.clamp(5, 600);
    }
    (number as i64).clamp(5, 600) as u32
}

fn value_to_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Validate an external tagger URL, permitting LAN, loopback, and Tailscale
/// while blocking unsafe schemes/targets.
pub fn validate_external_url(raw_url: &str) -> Result<String, ExternalError> {
    let url_text = raw_url.trim();
    if url_text.is_empty() {
        return Err(ExternalError::config(
            MSG_INVALID_URL,
            "External URL is required",
        ));
    }
    let parsed = url::Url::parse(url_text)
        .map_err(|_| ExternalError::config(MSG_INVALID_URL, "External URL is invalid"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ExternalError::config(
            MSG_INVALID_URL,
            "External URL must use http or https",
        ));
    }
    let hostname = parsed
        .host_str()
        .unwrap_or("")
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    if hostname.is_empty() {
        return Err(ExternalError::config(
            MSG_INVALID_URL,
            "External URL must include a hostname",
        ));
    }
    if BLOCKED_HOSTNAMES.contains(&hostname.as_str()) {
        return Err(ExternalError::config(
            MSG_INVALID_URL,
            "Blocked metadata host",
        ));
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => {
            if ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() {
                return Err(ExternalError::config(MSG_INVALID_URL, "Blocked IP address"));
            }
        }
        Some(url::Host::Ipv6(ip)) => {
            let segments = ip.segments();
            // IPv6 link-local is fe80::/10 (std's helper is not available on all toolchains).
            let link_local = (segments[0] & 0xffc0) == 0xfe80;
            if link_local || ip.is_unspecified() || ip.is_multicast() {
                return Err(ExternalError::config(MSG_INVALID_URL, "Blocked IP address"));
            }
        }
        _ => {}
    }
    Ok(url_text.trim_end_matches('/').to_string())
}

/// Merge a partial external settings payload into existing settings.
pub fn merge_external_settings(
    existing: &ExternalSettings,
    incoming: &Value,
) -> Result<ExternalSettings, ExternalError> {
    let mut merged = existing.clone();
    let Some(map) = incoming.as_object() else {
        return Ok(merged);
    };
    let get = |key: &str| map.get(key).filter(|value| !value.is_null());
    if let Some(value) = get("enabled") {
        merged.enabled = truthy(value);
    }
    if let Some(value) = get("provider") {
        let provider = value.as_str().unwrap_or("").trim().to_string();
        if !VALID_EXTERNAL_PROVIDERS.contains(&provider.as_str()) {
            return Err(ExternalError::config(
                MSG_INVALID_PROVIDER,
                format!("Unsupported provider: {provider}"),
            ));
        }
        merged.provider = provider;
    }
    if let Some(value) = get("url") {
        let url_value = value.as_str().unwrap_or("").trim().to_string();
        merged.url = if url_value.is_empty() {
            String::new()
        } else {
            validate_external_url(&url_value)?
        };
    }
    if let Some(value) = get("api_key") {
        let raw_key = value.as_str().unwrap_or("").to_string();
        if raw_key != "***" {
            merged.api_key = raw_key.trim().to_string();
        }
    }
    if let Some(value) = get("auth_header") {
        let header = value.as_str().unwrap_or("").trim().to_string();
        merged.auth_header = if header.is_empty() {
            "Authorization".into()
        } else {
            header
        };
    }
    if let Some(value) = get("auth_prefix") {
        merged.auth_prefix = value.as_str().unwrap_or("").trim().to_string();
    }
    if let Some(value) = get("request_format") {
        let fmt = value.as_str().unwrap_or("").trim();
        if VALID_REQUEST_FORMATS.contains(&fmt) {
            merged.request_format = fmt.to_string();
        }
    }
    if let Some(value) = get("image_field") {
        let field = value.as_str().unwrap_or("").trim();
        merged.image_field = if field.is_empty() {
            "file".into()
        } else {
            field.to_string()
        };
    }
    if let Some(value) = get("base64_data_uri") {
        merged.base64_data_uri = truthy(value);
    }
    if let Some(value) = get("model_name") {
        merged.model_name = value.as_str().unwrap_or("").trim().to_string();
    }
    if let Some(value) = get("timeout_seconds") {
        merged.timeout_seconds =
            clamp_external_timeout(value_to_f64(value), merged.timeout_seconds.max(5));
    }
    if let Some(value) = get("fallback_to_local") {
        merged.fallback_to_local = truthy(value);
    }
    // `model_settings` is managed by the advanced model UI and preserved when
    // not explicitly sent as an object.
    if let Some(Value::Object(object)) = map.get("model_settings") {
        merged.model_settings = object
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
    }
    merged.timeout_seconds = merged.timeout_seconds.clamp(5, 600);
    Ok(merged)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(text) => matches!(text.trim(), "true" | "1" | "on"),
        _ => false,
    }
}

pub struct AuthHeaders(pub Vec<(String, String)>);

pub fn build_auth_headers(
    api_key: &str,
    auth_header: &str,
    auth_prefix: &str,
) -> Result<AuthHeaders, ExternalError> {
    let token = api_key.trim();
    if token.is_empty() {
        return Ok(AuthHeaders(Vec::new()));
    }
    let header_name = if auth_header.trim().is_empty() {
        "Authorization"
    } else {
        auth_header.trim()
    };
    let prefix = auth_prefix.trim();
    if [token, header_name, prefix]
        .iter()
        .any(|part| part.contains('\r') || part.contains('\n'))
    {
        return Err(ExternalError::config(
            MSG_INVALID_URL,
            "Invalid authentication header value",
        ));
    }
    let value = if prefix.is_empty() {
        token.to_string()
    } else {
        format!("{prefix} {token}")
    };
    Ok(AuthHeaders(vec![(header_name.to_string(), value)]))
}

fn percent_encode_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn make_client(timeout_seconds: u32, connect_cap: u64) -> Result<reqwest::Client, ExternalError> {
    let total = clamp_external_timeout(Some(timeout_seconds as f64), DEFAULT_EXTERNAL_TIMEOUT);
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(total as u64))
        .connect_timeout(Duration::from_secs((total as u64).min(connect_cap).max(1)))
        .build()
        .map_err(|error| ExternalError::unreachable(error.to_string()))
}

async fn send_request(
    request: reqwest::RequestBuilder,
    timeout: Duration,
) -> Result<reqwest::Response, ExternalError> {
    match request.timeout(timeout).send().await {
        Ok(response) => Ok(response),
        Err(error) if error.is_timeout() => Err(ExternalError::timeout(error.to_string())),
        Err(error) => Err(ExternalError::unreachable(error.to_string())),
    }
}

async fn check_http_response(
    response: reqwest::Response,
) -> Result<reqwest::Response, ExternalError> {
    let status = response.status();
    if status.is_redirection() {
        return Err(ExternalError::response(
            "External server attempted a redirect",
        ));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(ExternalError::auth(format!("HTTP {}", status.as_u16())));
    }
    if status.is_client_error() || status.is_server_error() {
        let text = response.text().await.unwrap_or_default();
        let mut detail = String::new();
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
            for key in ["detail", "error", "message"] {
                if let Some(value) = map.get(key) {
                    if let Some(text) = value.as_str() {
                        detail = text.to_string();
                        break;
                    }
                }
            }
        }
        if detail.is_empty() {
            detail = text.trim().chars().take(200).collect();
        }
        if detail.is_empty() {
            detail = format!("HTTP {}", status.as_u16());
        }
        if matches!(status.as_u16(), 400 | 404 | 409) {
            return Err(ExternalError::remote(
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                detail,
            ));
        }
        return Err(ExternalError::response(detail));
    }
    Ok(response)
}

async fn parse_response_body(response: reqwest::Response) -> Result<Value, ExternalError> {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let text = response
        .text()
        .await
        .map_err(|error| ExternalError::unreachable(error.to_string()))?;
    if content_type.contains("application/json") || content_type.contains("+json") {
        return serde_json::from_str::<Value>(&text)
            .map_err(|error| ExternalError::response(format!("Invalid JSON: {error}")));
    }
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        return Ok(value);
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ExternalError::response(
            "Empty response from external tagger",
        ));
    }
    Ok(Value::String(trimmed.to_string()))
}

fn json_bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec())
}

fn apply_auth(
    mut builder: reqwest::RequestBuilder,
    headers: &AuthHeaders,
) -> Result<reqwest::RequestBuilder, ExternalError> {
    for (name, value) in &headers.0 {
        let header_name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ExternalError::config(MSG_INVALID_URL, "Invalid authentication header"))?;
        let header_value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| ExternalError::config(MSG_INVALID_URL, "Invalid authentication header"))?;
        builder = builder.header(header_name, header_value);
    }
    Ok(builder)
}

enum MultipartPart<'a> {
    Field {
        name: &'a str,
        value: &'a str,
    },
    File {
        name: &'a str,
        filename: &'a str,
        content_type: &'a str,
        data: &'a [u8],
    },
}

fn build_multipart(parts: &[MultipartPart<'_>]) -> (String, Vec<u8>) {
    let boundary = format!("----blombooru{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match part {
            MultipartPart::Field { name, value } => {
                body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                );
                body.extend_from_slice(value.as_bytes());
                body.extend_from_slice(b"\r\n");
            }
            MultipartPart::File {
                name,
                filename,
                content_type,
                data,
            } => {
                body.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
                    )
                    .as_bytes(),
                );
                body.extend_from_slice(data);
                body.extend_from_slice(b"\r\n");
            }
        }
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn blombooru_base_url(raw_url: &str) -> Result<String, ExternalError> {
    let base = validate_external_url(raw_url)?;
    Ok(base.strip_suffix("/v1").unwrap_or(&base).to_string())
}

// ---------------------------------------------------------------------------
// HTTP clients
// ---------------------------------------------------------------------------

async fn blombooru_health(ext: &ExternalSettings) -> Result<Value, ExternalError> {
    let base = blombooru_base_url(&ext.url)?;
    let headers = build_auth_headers(&ext.api_key, "Authorization", "Bearer")?;
    let client = make_client(ext.timeout_seconds, 10)?;
    let total = u64::from(ext.timeout_seconds).clamp(1, 15);
    let request = apply_auth(client.get(format!("{base}/v1/health")), &headers)?;
    let response = send_request(request, Duration::from_secs(total)).await?;
    let response = check_http_response(response).await?;
    let data = parse_response_body(response).await?;
    if !data.is_object() {
        return Err(ExternalError::response(
            "Expected JSON object from /v1/health",
        ));
    }
    Ok(data)
}

async fn blombooru_list_models(ext: &ExternalSettings) -> Result<Vec<Value>, ExternalError> {
    let base = blombooru_base_url(&ext.url)?;
    let headers = build_auth_headers(&ext.api_key, "Authorization", "Bearer")?;
    let client = make_client(ext.timeout_seconds, 10)?;
    let total = u64::from(ext.timeout_seconds).clamp(1, 20);
    let request = apply_auth(client.get(format!("{base}/v1/models")), &headers)?;
    let response = send_request(request, Duration::from_secs(total)).await?;
    let response = check_http_response(response).await?;
    let data = parse_response_body(response).await?;
    if let Some(models) = data.get("models").and_then(Value::as_array) {
        return Ok(models.clone());
    }
    if let Some(models) = data.as_array() {
        return Ok(models.clone());
    }
    Err(ExternalError::response(
        "Expected model list from /v1/models",
    ))
}

async fn blombooru_model_status(
    ext: &ExternalSettings,
    model_name: &str,
) -> Result<Value, ExternalError> {
    let base = blombooru_base_url(&ext.url)?;
    let headers = build_auth_headers(&ext.api_key, "Authorization", "Bearer")?;
    let client = make_client(ext.timeout_seconds, 10)?;
    let total = (ext.timeout_seconds as u64).max(1);
    let request = apply_auth(
        client.get(format!(
            "{base}/v1/model-status/{}",
            percent_encode_segment(model_name)
        )),
        &headers,
    )?;
    let response = send_request(request, Duration::from_secs(total)).await?;
    let response = check_http_response(response).await?;
    let data = parse_response_body(response).await?;
    if !data.is_object() {
        return Err(ExternalError::response(
            "Expected JSON object from /v1/model-status",
        ));
    }
    Ok(data)
}

#[allow(clippy::too_many_arguments)]
async fn blombooru_predict_frames(
    ext: &ExternalSettings,
    png_frames: &[Vec<u8>],
    model_name: &str,
    general_threshold: f64,
    character_threshold: f64,
    character_tags_first: bool,
    inference_config: Option<&Value>,
) -> Result<Vec<Vec<RawExternalTag>>, ExternalError> {
    let base = blombooru_base_url(&ext.url)?;
    let headers = build_auth_headers(&ext.api_key, "Authorization", "Bearer")?;
    let mut payload = json!({
        "model_name": model_name,
        "general_threshold": general_threshold,
        "character_threshold": character_threshold,
        "hide_rating_tags": false,
        "character_tags_first": character_tags_first
    });
    if let Some(config) = inference_config.filter(|value| value.is_object()) {
        payload["inference_config"] = config.clone();
    }
    let payload_text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    let mut parts: Vec<MultipartPart<'_>> = vec![MultipartPart::Field {
        name: "payload",
        value: &payload_text,
    }];
    let filenames: Vec<String> = (0..png_frames.len())
        .map(|index| format!("frame_{index}.png"))
        .collect();
    for (index, frame) in png_frames.iter().enumerate() {
        parts.push(MultipartPart::File {
            name: "frames",
            filename: &filenames[index],
            content_type: "image/png",
            data: frame,
        });
    }
    let (content_type, body) = build_multipart(&parts);
    let client = make_client(ext.timeout_seconds, 10)?;
    let request = apply_auth(
        client
            .post(format!("{base}/v1/predict-frames"))
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body),
        &headers,
    )?;
    let response = send_request(
        request,
        Duration::from_secs(ext.timeout_seconds.max(5) as u64),
    )
    .await?;
    let response = check_http_response(response).await?;
    let data = parse_response_body(response).await?;
    let frames = data
        .get("frames")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ExternalError::response("Expected {'frames': [...]} from /v1/predict-frames")
        })?;
    let mut out = Vec::with_capacity(frames.len());
    for entry in frames {
        let tags_value = if let Some(tags) = entry.get("tags").and_then(Value::as_array) {
            tags.clone()
        } else if let Some(list) = entry.as_array() {
            list.clone()
        } else {
            return Err(ExternalError::response(
                "Invalid frame entry in /v1/predict-frames response",
            ));
        };
        out.push(parse_object_list(&tags_value).0);
    }
    if out.len() != png_frames.len() {
        return Err(ExternalError::response(format!(
            "Expected {} frame results from /v1/predict-frames, got {}",
            png_frames.len(),
            out.len()
        )));
    }
    Ok(out)
}

async fn danbooru_predict_frame(
    ext: &ExternalSettings,
    png_bytes: &[u8],
) -> Result<Value, ExternalError> {
    let base = validate_external_url(&ext.url)?;
    let parsed =
        url::Url::parse(&base).map_err(|_| ExternalError::config(MSG_INVALID_URL, "bad url"))?;
    let endpoint = if parsed.path().is_empty() || parsed.path() == "/" {
        format!("{base}/evaluate")
    } else {
        base
    };
    let headers = build_auth_headers(&ext.api_key, "Authorization", "Bearer")?;
    let (content_type, body) = build_multipart(&[
        MultipartPart::Field {
            name: "format",
            value: "json",
        },
        MultipartPart::File {
            name: "file",
            filename: "frame.png",
            content_type: "image/png",
            data: png_bytes,
        },
    ]);
    let client = make_client(ext.timeout_seconds, 10)?;
    let request = apply_auth(
        client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body),
        &headers,
    )?;
    let response = send_request(
        request,
        Duration::from_secs(ext.timeout_seconds.max(5) as u64),
    )
    .await?;
    let response = check_http_response(response).await?;
    parse_response_body(response).await
}

async fn generic_predict_frame(
    ext: &ExternalSettings,
    png_bytes: &[u8],
) -> Result<Value, ExternalError> {
    let endpoint = validate_external_url(&ext.url)?;
    let headers = build_auth_headers(&ext.api_key, &ext.auth_header, &ext.auth_prefix)?;
    let image_field = if ext.image_field.trim().is_empty() {
        "file"
    } else {
        ext.image_field.trim()
    };
    let client = make_client(ext.timeout_seconds, 10)?;
    let request = if ext.request_format == "json_base64" {
        use base64::Engine;
        let mut encoded = base64::engine::general_purpose::STANDARD.encode(png_bytes);
        if ext.base64_data_uri {
            encoded = format!("data:image/png;base64,{encoded}");
        }
        let mut object = Map::new();
        object.insert(image_field.to_string(), Value::String(encoded));
        apply_auth(
            client
                .post(endpoint)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(json_bytes(&Value::Object(object))),
            &headers,
        )?
    } else {
        let (content_type, body) = build_multipart(&[MultipartPart::File {
            name: image_field,
            filename: "frame.png",
            content_type: "image/png",
            data: png_bytes,
        }]);
        apply_auth(
            client
                .post(endpoint)
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(body),
            &headers,
        )?
    };
    let response = send_request(
        request,
        Duration::from_secs(ext.timeout_seconds.max(5) as u64),
    )
    .await?;
    let response = check_http_response(response).await?;
    parse_response_body(response).await
}

/// Send a single PNG frame to a third-party provider (Danbooru / generic).
pub async fn predict_frame_for_provider(
    ext: &ExternalSettings,
    png_bytes: &[u8],
) -> Result<Value, ExternalError> {
    match ext.provider_or_default() {
        PROVIDER_DANBOORU_AUTOTAGGER => danbooru_predict_frame(ext, png_bytes).await,
        PROVIDER_GENERIC => generic_predict_frame(ext, png_bytes).await,
        other => Err(ExternalError::config(
            MSG_INVALID_PROVIDER,
            format!("Unsupported provider: {other}"),
        )),
    }
}

/// Probe connectivity for the test-connection endpoint.
pub async fn test_connection(ext: &ExternalSettings) -> Result<Value, ExternalError> {
    let started = Instant::now();
    let provider = ext.provider_or_default().to_string();
    if provider == PROVIDER_BLOMBOORU_TAGGER {
        let health = blombooru_health(ext).await?;
        let latency_ms = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
        let remote_models = blombooru_list_models(ext).await.unwrap_or_default();
        let remote_models: Vec<Value> = remote_models
            .into_iter()
            .filter(|model| model.is_object())
            .map(|model| merge_remote_model_descriptor(&model, &ext.model_settings))
            .collect();
        return Ok(json!({
            "success": true,
            "provider": provider,
            "latency_ms": latency_ms,
            "worker_info": health,
            "remote_models": remote_models,
            "detected_format": "blombooru_v1",
            "message_key": "common.connection_successful"
        }));
    }
    let png = super::frames::white_test_png(64);
    let raw = predict_frame_for_provider(ext, &png).await?;
    let latency_ms = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
    let (items, _, detected_format) =
        parse_external_response(&raw).map_err(ExternalError::response)?;
    Ok(json!({
        "success": true,
        "provider": provider,
        "latency_ms": latency_ms,
        "worker_info": Value::Null,
        "remote_models": [],
        "detected_format": detected_format,
        "tag_count": items.len(),
        "message_key": "common.connection_successful"
    }))
}

/// Merge per-model overrides into a remote model descriptor.
pub fn merge_remote_model_descriptor(
    descriptor: &Value,
    ext_model_settings: &BTreeMap<String, Value>,
) -> Value {
    let mut out = descriptor.clone();
    let model_id = out
        .get("id")
        .or_else(|| out.get("name"))
        .or_else(|| out.get("model_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(Value::Object(override_map)) = ext_model_settings.get(&model_id) {
        if !override_map.is_empty() {
            let base = out
                .get("default_config")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut merged = base.as_object().cloned().unwrap_or_default();
            for (key, value) in override_map {
                merged.insert(key.clone(), value.clone());
            }
            out["effective_config"] = Value::Object(merged);
        }
    }
    out
}

/// Fetch remote model descriptors for the settings/models endpoints.
pub async fn fetch_external_models(ext: &ExternalSettings) -> (Vec<Value>, bool, Option<String>) {
    if !ext.enabled
        || ext.provider_or_default() != PROVIDER_BLOMBOORU_TAGGER
        || ext.url.trim().is_empty()
    {
        return (Vec::new(), false, None);
    }
    match blombooru_list_models(ext).await {
        Ok(models) => {
            let merged = models
                .into_iter()
                .filter(|model| model.is_object())
                .map(|model| merge_remote_model_descriptor(&model, &ext.model_settings))
                .collect();
            (merged, false, None)
        }
        Err(error) => (Vec::new(), true, Some(error.message_key.to_string())),
    }
}

pub async fn fetch_external_model_list(
    ext: &ExternalSettings,
) -> Result<Vec<Value>, ExternalError> {
    let models = blombooru_list_models(ext).await?;
    Ok(models
        .into_iter()
        .filter(|model| model.is_object())
        .map(|model| merge_remote_model_descriptor(&model, &ext.model_settings))
        .collect())
}

pub async fn fetch_external_model_status(
    ext: &ExternalSettings,
    model_name: &str,
) -> Result<Value, ExternalError> {
    let status = blombooru_model_status(ext, model_name).await?;
    Ok(merge_remote_model_descriptor(&status, &ext.model_settings))
}

pub fn resolve_external_inference_config<'a>(
    ext: &'a ExternalSettings,
    model_name: &str,
) -> Option<&'a Value> {
    ext.model_settings
        .get(model_name)
        .filter(|value| value.is_object())
}

pub fn resolve_external_batch_size(provider: &str, config: Option<&Value>) -> usize {
    if provider != PROVIDER_BLOMBOORU_TAGGER {
        return 1;
    }
    config
        .and_then(|cfg| cfg.get("batch_size"))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(8)
        .clamp(1, 32) as usize
}

/// Run external inference for one prepared list of flattened PNG frames.
pub async fn infer_external_frames(
    ext: &ExternalSettings,
    model_name: &str,
    png_frames: &[Vec<u8>],
    general_threshold: f64,
    character_threshold: f64,
    character_tags_first: bool,
    pool: Option<&sqlx::PgPool>,
) -> Result<Vec<Vec<RawExternalTag>>, ExternalError> {
    if png_frames.is_empty() {
        return Ok(Vec::new());
    }
    let provider = ext.provider_or_default();
    if provider == PROVIDER_BLOMBOORU_TAGGER {
        let inf_cfg = resolve_external_inference_config(ext, model_name);
        let batch_size = resolve_external_batch_size(provider, inf_cfg);
        let mut out = Vec::with_capacity(png_frames.len());
        for chunk in png_frames.chunks(batch_size) {
            let mut frame_tags = blombooru_predict_frames(
                ext,
                chunk,
                model_name,
                general_threshold,
                character_threshold,
                character_tags_first,
                inf_cfg,
            )
            .await?;
            out.append(&mut frame_tags);
        }
        return Ok(out);
    }
    let mut out = Vec::with_capacity(png_frames.len());
    for frame in png_frames {
        let raw = predict_frame_for_provider(ext, frame).await?;
        let (mut items, has_scores, _) =
            parse_external_response(&raw).map_err(ExternalError::response)?;
        resolve_missing_categories(pool, &mut items).await;
        out.push(filter_frame_tags(
            &items,
            has_scores,
            general_threshold,
            character_threshold,
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tolerant response parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RawExternalTag {
    pub name: String,
    pub category: Option<String>,
    pub confidence: Option<f64>,
}

fn normalize_tag_name(raw: &str) -> String {
    let cleaned = raw.trim();
    if cleaned.is_empty() {
        return String::new();
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join("_")
}

fn normalize_category_value(raw: &Value) -> Option<String> {
    match raw {
        Value::Null | Value::Bool(_) => None,
        Value::Number(number) => number.as_i64().and_then(|value| match value {
            0 => Some("general".to_string()),
            1 => Some("artist".to_string()),
            3 => Some("copyright".to_string()),
            4 => Some("character".to_string()),
            5 => Some("meta".to_string()),
            9 => Some("rating".to_string()),
            _ => None,
        }),
        Value::String(text) => normalize_category_key(text),
        _ => None,
    }
}

fn normalize_category_key(raw: &str) -> Option<String> {
    let key = raw.trim().to_lowercase();
    let mapped = match key.as_str() {
        "0" | "general" => "general",
        "1" | "artist" | "artists" => "artist",
        "3" | "copyright" | "copyrights" | "series" => "copyright",
        "4" | "character" | "characters" => "character",
        "5" | "meta" => "meta",
        "9" | "rating" | "ratings" => "rating",
        _ => return None,
    };
    Some(mapped.to_string())
}

fn parse_float_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn is_numeric_map(map: &Map<String, Value>) -> bool {
    !map.is_empty() && map.values().all(|value| parse_float_value(value).is_some())
}

fn split_delimited_string(text: &str) -> Vec<String> {
    let stripped = text.trim();
    if stripped.is_empty() {
        return Vec::new();
    }
    let parts: Vec<&str> = if [",", ";", "\n", "\r"]
        .iter()
        .any(|sep| stripped.contains(sep))
    {
        stripped.split([',', ';', '\r', '\n']).collect()
    } else {
        stripped.split_whitespace().collect()
    };
    parts
        .into_iter()
        .map(normalize_tag_name)
        .filter(|name| !name.is_empty())
        .collect()
}

fn category_from_name(name: &str) -> Option<String> {
    name.to_lowercase()
        .starts_with("rating:")
        .then(|| "rating".to_string())
}

fn unwrap_envelope(payload: &Value) -> Value {
    let mut current = payload.clone();
    for _ in 0..4 {
        match &current {
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(parsed) => {
                            current = parsed;
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                break;
            }
            Value::Array(items) => {
                if items.len() == 1 {
                    if let Some(item) = items[0].as_object() {
                        let mut next = None;
                        for key in ["tags", "predictions", "results"] {
                            if let Some(value) = item.get(key) {
                                if value.is_object() || value.is_array() || value.is_string() {
                                    next = Some(value.clone());
                                    break;
                                }
                            }
                        }
                        if let Some(value) = next {
                            current = value;
                            continue;
                        }
                    }
                }
                break;
            }
            Value::Object(map) => {
                if is_numeric_map(map) {
                    break;
                }
                if !map.is_empty() && map.keys().all(|key| normalize_category_key(key).is_some()) {
                    break;
                }
                let mut next = None;
                for key in ["tags", "results", "predictions", "data", "output"] {
                    if let Some(value) = map.get(key) {
                        if value.is_object() || value.is_array() || value.is_string() {
                            next = Some(value.clone());
                            break;
                        }
                    }
                }
                if let Some(value) = next {
                    current = value;
                    continue;
                }
                break;
            }
            _ => break,
        }
    }
    current
}

fn parse_object_list(items: &[Value]) -> (Vec<RawExternalTag>, bool) {
    let mut out = Vec::new();
    let mut has_scores = false;
    for obj in items {
        let Some(obj) = obj.as_object() else {
            continue;
        };
        let raw_name = ["name", "tag", "label", "text"]
            .iter()
            .find_map(|key| obj.get(*key).filter(|value| !value.is_null()));
        let name = raw_name
            .and_then(Value::as_str)
            .map(normalize_tag_name)
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let mut category = None;
        for key in ["category", "cat", "type"] {
            if let Some(value) = obj.get(key).filter(|value| !value.is_null()) {
                category = normalize_category_value(value);
                break;
            }
        }
        if category.is_none() {
            category = category_from_name(&name);
        }
        let mut score = None;
        for key in ["confidence", "score", "prob", "probability", "weight"] {
            if let Some(value) = obj.get(key).filter(|value| !value.is_null()) {
                if let Some(number) = parse_float_value(value) {
                    score = Some(number);
                    has_scores = true;
                    break;
                }
            }
        }
        out.push(RawExternalTag {
            name,
            category,
            confidence: score,
        });
    }
    (out, has_scores)
}

pub fn parse_external_response(
    payload: &Value,
) -> Result<(Vec<RawExternalTag>, bool, &'static str), String> {
    let unwrapped = unwrap_envelope(payload);
    match &unwrapped {
        Value::String(text) => {
            let items = split_delimited_string(text)
                .into_iter()
                .map(|name| RawExternalTag {
                    category: category_from_name(&name),
                    name,
                    confidence: None,
                })
                .collect();
            Ok((items, false, "delimited_string"))
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Ok((Vec::new(), false, "tag_list"));
            }
            if items.iter().all(Value::is_string) {
                let tags = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(normalize_tag_name)
                    .filter(|name| !name.is_empty())
                    .map(|name| RawExternalTag {
                        category: category_from_name(&name),
                        name,
                        confidence: None,
                    })
                    .collect();
                return Ok((tags, false, "tag_list"));
            }
            if items.iter().any(Value::is_object) {
                let (tags, has_scores) = parse_object_list(items);
                return Ok((tags, has_scores, "object_list"));
            }
            Err("Unsupported list items in external tagger response".into())
        }
        Value::Object(map) => {
            if map.is_empty() {
                return Ok((Vec::new(), true, "score_map"));
            }
            if is_numeric_map(map) {
                let mut tags = Vec::new();
                for (raw_key, raw_value) in map {
                    let name = normalize_tag_name(raw_key);
                    let Some(score) = parse_float_value(raw_value) else {
                        continue;
                    };
                    if name.is_empty() {
                        continue;
                    }
                    tags.push(RawExternalTag {
                        category: category_from_name(&name),
                        name,
                        confidence: Some(score),
                    });
                }
                return Ok((tags, true, "score_map"));
            }
            let mut cat_entries: Vec<(String, &Value)> = Vec::new();
            for (key, value) in map {
                if let Some(cat) = normalize_category_key(key) {
                    if value.is_array() || value.is_object() {
                        cat_entries.push((cat, value));
                    }
                }
            }
            if !cat_entries.is_empty() {
                let mut tags = Vec::new();
                let mut has_scores = false;
                let mut saw_score_dict = false;
                for (norm_cat, value) in cat_entries {
                    match value {
                        Value::Object(entries) => {
                            saw_score_dict = true;
                            for (raw_key, raw_value) in entries {
                                let name = normalize_tag_name(raw_key);
                                let Some(score) = parse_float_value(raw_value) else {
                                    continue;
                                };
                                if name.is_empty() {
                                    continue;
                                }
                                has_scores = true;
                                tags.push(RawExternalTag {
                                    name,
                                    category: Some(norm_cat.clone()),
                                    confidence: Some(score),
                                });
                            }
                        }
                        Value::Array(elements) => {
                            for element in elements {
                                if let Some(text) = element.as_str() {
                                    let name = normalize_tag_name(text);
                                    if !name.is_empty() {
                                        tags.push(RawExternalTag {
                                            name,
                                            category: Some(norm_cat.clone()),
                                            confidence: None,
                                        });
                                    }
                                } else if element.is_object() {
                                    let (parsed_objs, obj_scores) =
                                        parse_object_list(std::slice::from_ref(element));
                                    if obj_scores {
                                        has_scores = true;
                                    }
                                    for mut item in parsed_objs {
                                        if item.category.is_none() {
                                            item.category = Some(norm_cat.clone());
                                        }
                                        tags.push(item);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let format_name = if saw_score_dict || has_scores {
                    "categorized_scores"
                } else {
                    "categorized_lists"
                };
                return Ok((tags, has_scores, format_name));
            }
            Err("Unsupported external tagger response format".into())
        }
        _ => Err("Unsupported external tagger response format".into()),
    }
}

// ---------------------------------------------------------------------------
// Category resolution, thresholding and aggregation
// ---------------------------------------------------------------------------

/// Populate missing tag categories from local `tags` / `tag_aliases` tables.
pub async fn resolve_missing_categories(pool: Option<&sqlx::PgPool>, items: &mut [RawExternalTag]) {
    let missing_names: Vec<String> = items
        .iter()
        .filter(|item| item.category.is_none() && !item.name.is_empty())
        .map(|item| item.name.to_lowercase())
        .collect();
    let Some(pool) = pool else {
        for item in items.iter_mut() {
            if item.category.is_none() {
                item.category = Some("general".into());
            }
        }
        return;
    };
    if missing_names.is_empty() {
        return;
    }
    let unique_missing: Vec<String> = {
        let mut seen = HashSet::new();
        missing_names
            .iter()
            .filter(|name| seen.insert((*name).clone()))
            .cloned()
            .collect()
    };
    let mut alias_map: HashMap<String, (String, Option<String>)> = HashMap::new();
    if let Ok(rows) = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT lower(a.alias_name), t.name, t.category::text \
         FROM tag_aliases a JOIN tags t ON t.id = a.target_tag_id \
         WHERE lower(a.alias_name) = ANY($1)",
    )
    .bind(&unique_missing)
    .fetch_all(pool)
    .await
    {
        for (alias, target_name, target_cat) in rows {
            alias_map.insert(alias, (target_name, target_cat));
        }
    }
    let mut cat_by_lower: HashMap<String, String> = HashMap::new();
    let mut canonical_to_query: Vec<String> = Vec::new();
    for raw_lower in &unique_missing {
        if let Some((target_name, target_cat)) = alias_map.get(raw_lower) {
            if let Some(cat) = target_cat {
                cat_by_lower.insert(raw_lower.clone(), cat.clone());
            } else {
                canonical_to_query.push(target_name.to_lowercase());
            }
        } else {
            canonical_to_query.push(raw_lower.clone());
        }
    }
    let canonical_unique: Vec<String> = {
        let mut seen = HashSet::new();
        canonical_to_query
            .into_iter()
            .filter(|name| seen.insert(name.clone()))
            .collect()
    };
    if !canonical_unique.is_empty() {
        if let Ok(rows) = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT lower(name), category::text FROM tags WHERE lower(name) = ANY($1)",
        )
        .bind(&canonical_unique)
        .fetch_all(pool)
        .await
        {
            for (name, category) in rows {
                if let Some(category) = category {
                    cat_by_lower.insert(name, category);
                }
            }
        }
    }
    for item in items.iter_mut() {
        if item.category.is_none() {
            let raw_lower = item.name.to_lowercase();
            let category = if let Some(cat) = cat_by_lower.get(&raw_lower) {
                cat.clone()
            } else if let Some((target_name, target_cat)) = alias_map.get(&raw_lower) {
                cat_by_lower
                    .get(&target_name.to_lowercase())
                    .cloned()
                    .or_else(|| target_cat.clone())
                    .unwrap_or_else(|| "general".to_string())
            } else {
                "general".to_string()
            };
            item.category = Some(normalize_category(&category));
        }
    }
}

/// Apply per-category thresholds to a single frame's parsed tags (retaining
/// rating tags for aggregation).
pub fn filter_frame_tags(
    items: &[RawExternalTag],
    has_scores: bool,
    general_threshold: f64,
    character_threshold: f64,
) -> Vec<RawExternalTag> {
    let mut best: HashMap<(String, String), RawExternalTag> = HashMap::new();
    for item in items {
        if item.name.is_empty() {
            continue;
        }
        let category = item
            .category
            .clone()
            .unwrap_or_else(|| "general".to_string());
        let confidence = if has_scores {
            let Some(conf) = item.confidence else {
                continue;
            };
            if category == "character" {
                if conf < character_threshold {
                    continue;
                }
            } else if category == "rating" {
                if conf <= 0.5 {
                    continue;
                }
            } else if conf < general_threshold {
                continue;
            }
            conf
        } else {
            item.confidence.unwrap_or(1.0)
        };
        let key = (item.name.to_lowercase(), category.clone());
        let replace = best
            .get(&key)
            .map(|existing| confidence > existing.confidence.unwrap_or(1.0))
            .unwrap_or(true);
        if replace {
            best.insert(
                key,
                RawExternalTag {
                    name: item.name.clone(),
                    category: Some(category),
                    confidence: Some(confidence),
                },
            );
        }
    }
    best.into_values().collect()
}

fn required_frame_hits(num_frames: usize, consistency: f64) -> usize {
    ((consistency * num_frames as f64) - 1e-9).ceil().max(1.0) as usize
}

fn rating_severity(name: &str) -> Option<i32> {
    let key = name.trim().to_lowercase();
    let key = key.rsplit(':').next().unwrap_or("");
    match key {
        "general" | "safe" => Some(0),
        "sensitive" => Some(1),
        "questionable" => Some(2),
        "explicit" => Some(3),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AggregateOptions {
    pub general_threshold: f64,
    pub character_threshold: f64,
    pub consistency: f64,
    pub hide_rating_tags: bool,
    pub character_tags_first: bool,
}

/// Combine per-frame external tag lists using the same consistency and rating
/// rules as local inference.
pub fn aggregate_external_frame_tags(
    frame_tag_lists: &[Vec<RawExternalTag>],
    options: AggregateOptions,
    blacklist: &TagBlacklist,
) -> Vec<PredictedTag> {
    const RATING_THRESHOLD: f64 = 0.5;
    let num_frames = frame_tag_lists.len();
    if num_frames == 0 {
        return Vec::new();
    }
    let min_hits = if num_frames == 1 {
        1
    } else {
        required_frame_hits(num_frames, options.consistency)
    };
    let category_order = [
        "character",
        "copyright",
        "artist",
        "general",
        "meta",
        "rating",
    ];
    struct Bucket {
        name: String,
        scores: Vec<f64>,
    }
    let mut buckets: HashMap<(String, String), Bucket> = HashMap::new();
    let mut rating_buckets: HashMap<String, Bucket> = HashMap::new();
    for frame_tags in frame_tag_lists {
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for tag in frame_tags {
            let name = tag.name.trim();
            if name.is_empty() {
                continue;
            }
            let category = normalize_category(
                tag.category
                    .as_deref()
                    .unwrap_or("general")
                    .trim()
                    .to_lowercase()
                    .as_str(),
            );
            let conf = tag.confidence.unwrap_or(1.0);
            if category == "rating" {
                if options.hide_rating_tags || conf <= RATING_THRESHOLD {
                    continue;
                }
                let lower = name.to_lowercase();
                if !seen.insert(("rating".into(), lower.clone())) {
                    continue;
                }
                rating_buckets
                    .entry(lower)
                    .or_insert_with(|| Bucket {
                        name: name.to_string(),
                        scores: Vec::new(),
                    })
                    .scores
                    .push(conf);
                continue;
            }
            let threshold = if category == "character" {
                options.character_threshold
            } else {
                options.general_threshold
            };
            if conf < threshold {
                continue;
            }
            let lower = name.to_lowercase();
            if !seen.insert((category.clone(), lower.clone())) {
                continue;
            }
            buckets
                .entry((category, lower))
                .or_insert_with(|| Bucket {
                    name: name.to_string(),
                    scores: Vec::new(),
                })
                .scores
                .push(conf);
        }
    }
    let mut grouped: HashMap<String, Vec<PredictedTag>> = HashMap::new();
    for ((category, _), bucket) in buckets {
        let hits_needed = if category == "character" { 1 } else { min_hits };
        if bucket.scores.len() < hits_needed {
            continue;
        }
        let mean = bucket.scores.iter().sum::<f64>() / bucket.scores.len() as f64;
        if blacklist.matches(&category, &bucket.name) {
            continue;
        }
        grouped
            .entry(category.clone())
            .or_default()
            .push(PredictedTag {
                name: bucket.name,
                category,
                confidence: mean as f32,
                rating: "none".into(),
            });
    }
    if !options.hide_rating_tags && !rating_buckets.is_empty() {
        let mut candidates: Vec<(i32, f64, String, f64)> = rating_buckets
            .into_values()
            .map(|bucket| {
                let severity = rating_severity(&bucket.name).unwrap_or(-1);
                let peak = bucket.scores.iter().cloned().fold(f64::MIN, f64::max);
                let mean = bucket.scores.iter().sum::<f64>() / bucket.scores.len() as f64;
                (severity, peak, bucket.name, mean)
            })
            .collect();
        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        if let Some((_, _, name, mean)) = candidates.pop() {
            let category = "rating".to_string();
            if !blacklist.matches(&category, &name) {
                grouped
                    .entry(category.clone())
                    .or_default()
                    .push(PredictedTag {
                        name,
                        category,
                        confidence: mean as f32,
                        rating: "none".into(),
                    });
            }
        }
    }
    if options.character_tags_first {
        let mut results = Vec::new();
        for category in category_order {
            if let Some(mut tags) = grouped.remove(category) {
                tags.sort_by(|a, b| {
                    b.confidence
                        .total_cmp(&a.confidence)
                        .then_with(|| a.name.cmp(&b.name))
                });
                results.extend(tags);
            }
        }
        let mut rest: Vec<PredictedTag> = grouped.into_values().flatten().collect();
        rest.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
        results.extend(rest);
        return results;
    }
    let mut results: Vec<PredictedTag> = grouped.into_values().flatten().collect();
    results.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.name.cmp(&b.name))
    });
    results
}

/// Resolve which remote/local model name an external request targets.
pub fn resolve_external_target_model(
    ext: &ExternalSettings,
    requested_model: &str,
) -> Result<String, ExternalError> {
    let provider = ext.provider_or_default();
    if provider != PROVIDER_BLOMBOORU_TAGGER {
        return Ok(provider.to_string());
    }
    let configured = ext.model_name.trim();
    let requested = requested_model.trim();
    if !configured.is_empty() {
        return Ok(configured.to_string());
    }
    if !requested.is_empty() && requested != super::MODEL_NAME {
        return Ok(requested.to_string());
    }
    Err(ExternalError::config(
        MSG_MODEL_REQUIRED,
        "Select an external model before running tag predictions",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_tagger::TaggerSettings;

    #[test]
    fn validates_external_urls() {
        assert_eq!(
            validate_external_url("http://192.168.1.50:8080/").unwrap(),
            "http://192.168.1.50:8080"
        );
        assert!(validate_external_url("http://127.0.0.1:9000").is_ok());
        assert!(validate_external_url("http://[::1]:9000").is_ok());
        assert!(validate_external_url("http://100.64.1.2:8080").is_ok());
        assert!(validate_external_url("ftp://192.168.1.50").is_err());
        assert!(validate_external_url("http://169.254.169.254/latest").is_err());
        assert!(validate_external_url("http://metadata.google.internal").is_err());
        assert!(validate_external_url("http://0.0.0.0:8080").is_err());
    }

    #[test]
    fn merges_and_masks_external_settings() {
        let existing = ExternalSettings::default();
        let merged = merge_external_settings(
            &existing,
            &json!({
                "enabled": true,
                "provider": "generic",
                "url": "http://192.168.1.50:9000/tag",
                "api_key": "secret",
                "timeout_seconds": 999,
                "request_format": "json_base64"
            }),
        )
        .unwrap();
        assert!(merged.enabled);
        assert_eq!(merged.provider, "generic");
        assert_eq!(merged.timeout_seconds, 600);
        let masked = merged.masked_json();
        assert_eq!(masked["api_key"], json!("***"));
        assert_eq!(masked["has_api_key"], json!(true));
        // "***" preserves the stored key.
        let kept = merge_external_settings(&merged, &json!({ "api_key": "***" })).unwrap();
        assert_eq!(kept.api_key, "secret");
        assert!(merge_external_settings(&existing, &json!({ "provider": "nope" })).is_err());
    }

    #[test]
    fn parses_supported_external_response_shapes() {
        let (tags, scores, fmt) =
            parse_external_response(&json!({ "1girl": 0.96, "rating:general": 0.88 })).unwrap();
        assert!(scores);
        assert_eq!(fmt, "score_map");
        assert_eq!(tags.len(), 2);

        let (tags, scores, fmt) = parse_external_response(&json!({
            "general": { "1girl": 0.96, "blue_eyes": 0.82 },
            "character": { "hatsune_miku": 0.91 }
        }))
        .unwrap();
        assert!(scores);
        assert_eq!(fmt, "categorized_scores");
        assert_eq!(tags.len(), 3);

        let (tags, scores, fmt) = parse_external_response(&json!([
            { "name": "1girl", "category": "general", "confidence": 0.96 },
            { "tag": "hatsune_miku", "cat": "character", "score": 0.91 }
        ]))
        .unwrap();
        assert!(scores);
        assert_eq!(fmt, "object_list");
        assert_eq!(tags[1].category.as_deref(), Some("character"));

        let (tags, scores, fmt) = parse_external_response(&json!({
            "general": ["1girl", "blue eyes"],
            "character": ["hatsune_miku"]
        }))
        .unwrap();
        assert!(!scores);
        assert_eq!(fmt, "categorized_lists");
        assert_eq!(tags.len(), 3);

        let (tags, scores, fmt) =
            parse_external_response(&json!(["1girl", "blue_eyes", "hatsune_miku"])).unwrap();
        assert!(!scores);
        assert_eq!(fmt, "tag_list");
        assert_eq!(tags.len(), 3);

        let (tags, scores, fmt) =
            parse_external_response(&json!("1girl, blue_eyes\nhatsune_miku")).unwrap();
        assert!(!scores);
        assert_eq!(fmt, "delimited_string");
        assert_eq!(tags.len(), 3);

        let (tags, _, fmt) = parse_external_response(&json!({
            "predictions": [{ "filename": "a.png", "tags": { "1girl": 0.98, "solo": 0.9 } }]
        }))
        .unwrap();
        assert_eq!(fmt, "score_map");
        assert_eq!(tags.len(), 2);
        assert!(parse_external_response(&json!(42)).is_err());
    }

    #[test]
    fn aggregates_multi_frame_external_tags_with_consistency() {
        let frame = |items: &[(&str, &str, f64)]| -> Vec<RawExternalTag> {
            items
                .iter()
                .map(|(name, category, confidence)| RawExternalTag {
                    name: (*name).into(),
                    category: Some((*category).into()),
                    confidence: Some(*confidence),
                })
                .collect()
        };
        let frames = vec![
            frame(&[
                ("1girl", "general", 0.9),
                ("solo", "general", 0.8),
                ("hatsune_miku", "character", 0.91),
                ("rating:general", "rating", 0.9),
            ]),
            frame(&[
                ("1girl", "general", 0.7),
                ("hatsune_miku", "character", 0.0),
                ("rating:general", "rating", 0.8),
            ]),
            frame(&[
                ("1girl", "general", 0.8),
                ("solo", "general", 0.3),
                ("rating:general", "rating", 0.85),
            ]),
        ];
        let settings = TaggerSettings::default();
        let blacklist = TagBlacklist::new(&settings);
        let tags = aggregate_external_frame_tags(
            &frames,
            AggregateOptions {
                general_threshold: 0.5,
                character_threshold: 0.5,
                consistency: 0.6, // 2 of 3 frames
                hide_rating_tags: false,
                character_tags_first: true,
            },
            &blacklist,
        );
        let names: Vec<&str> = tags.iter().map(|tag| tag.name.as_str()).collect();
        assert_eq!(names, vec!["hatsune_miku", "1girl", "rating:general"]);
        let girl = tags.iter().find(|tag| tag.name == "1girl").unwrap();
        assert!((girl.confidence - 0.8).abs() < 1e-5);
    }
}
