use crate::auth::require_admin_or_demo;
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/fetch", post(fetch_media_url))
        .route("/proxy", get(proxy_media_url))
}

#[derive(Debug, Deserialize)]
struct FetchRequest {
    url: String,
}

#[derive(Debug, Deserialize)]
struct ProxyQuery {
    url: String,
}

/// `/posts/12448837` and `/posts/12448837.json` both resolve to post 12448837.
pub(crate) fn booru_post_id(url: &Url) -> Option<i64> {
    let segments = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    for (index, segment) in segments.iter().enumerate() {
        if *segment == "posts" {
            if let Some(id) = segments.get(index + 1) {
                if let Ok(id) = id.trim_end_matches(".json").parse::<i64>() {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn absolute_url(base: &Url, value: &str) -> String {
    base.join(value)
        .map(|url| url.to_string())
        .unwrap_or_else(|_| value.to_owned())
}

fn rating_of(value: Option<&str>) -> &'static str {
    match value.unwrap_or("").to_lowercase().as_str() {
        "q" => "questionable",
        "e" => "explicit",
        _ => "safe",
    }
}

fn content_type_for(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
}

fn filename_from(data: &Value, file_url: &str, id: i64) -> String {
    if let (Some(md5), Some(ext)) = (data["md5"].as_str(), data["file_ext"].as_str()) {
        if !md5.is_empty() && !ext.is_empty() {
            return format!("{md5}.{ext}");
        }
    }
    Url::parse(file_url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut parts| parts.next_back().map(str::to_owned))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("booru_{id}"))
}

fn map_booru_post(data: &Value, original: &Url, id: i64) -> Value {
    let file_url = data["file_url"]
        .as_str()
        .or_else(|| data["large_file_url"].as_str())
        .map(|value| absolute_url(original, value))
        .unwrap_or_default();
    let preview_url = data["preview_file_url"]
        .as_str()
        .or_else(|| data["large_file_url"].as_str())
        .map(|value| absolute_url(original, value))
        .unwrap_or_else(|| file_url.clone());
    let ext = data["file_ext"].as_str().unwrap_or("").to_lowercase();
    let mut tags = Vec::new();
    for (field, category) in [
        ("tag_string_general", "general"),
        ("tag_string_artist", "artist"),
        ("tag_string_copyright", "copyright"),
        ("tag_string_character", "character"),
        ("tag_string_meta", "meta"),
    ] {
        if let Some(names) = data[field].as_str() {
            for name in names.split_whitespace() {
                tags.push(json!({
                    "name": name,
                    "category": category,
                    "rating": "none",
                    "is_new": false
                }));
            }
        }
    }
    if tags.is_empty() {
        if let Some(names) = data["tag_string"].as_str() {
            for name in names.split_whitespace() {
                tags.push(json!({
                    "name": name,
                    "category": "general",
                    "rating": "none",
                    "is_new": false
                }));
            }
        }
    }

    json!({
        "is_booru_post": true,
        "id": data["id"].as_i64().unwrap_or(id),
        "tags": tags,
        "rating": rating_of(data["rating"].as_str()),
        "source": data["source"].as_str().unwrap_or(""),
        "description": data["description"].as_str().unwrap_or(""),
        "file_url": file_url,
        "preview_url": preview_url,
        "filename": filename_from(data, &file_url, id),
        "content_type": content_type_for(&ext),
        "width": data["image_width"].as_i64().unwrap_or(0),
        "height": data["image_height"].as_i64().unwrap_or(0),
        "file_size": data["file_size"].as_i64().unwrap_or(0),
        "score": data["score"].as_i64().unwrap_or(0),
        "md5": data["md5"].as_str().unwrap_or(""),
        "is_video": matches!(ext.as_str(), "mp4" | "webm" | "mov" | "m4v" | "mkv" | "avi"),
        "uploaded_at": data["created_at"].as_str(),
        "booru_url": format!("{}://{}/posts/{}", original.scheme(), original.host_str().unwrap_or(""), id)
    })
}

async fn probe_direct(url: &Url) -> AppResult<Value> {
    let fetched =
        crate::safe_fetch::fetch(url.as_str(), crate::safe_fetch::MAX_REMOTE_BYTES).await?;
    if !fetched.status.is_success() {
        return Err(AppError::BadRequest(format!(
            "Remote server returned HTTP {}",
            fetched.status.as_u16()
        )));
    }
    let content_type = fetched.content_type;
    let bytes = fetched.bytes;
    let detected = infer::get(&bytes).map(|kind| kind.mime_type());
    let is_image = detected.is_some_and(|mime| mime.starts_with("image/"));
    let (width, height) = if is_image {
        // Read dimensions from the header without allocating the full decoded
        // image, and reject decompression bombs before any pixel buffer exists.
        let dimensions = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()
            .and_then(|reader| reader.into_dimensions().ok());
        match dimensions {
            Some((width, height)) if u64::from(width) * u64::from(height) <= 100_000_000 => {
                (Some(width as i64), Some(height as i64))
            }
            Some(_) => return Err(AppError::BadRequest("Remote image is too large".into())),
            None => (None, None),
        }
    } else {
        (None, None)
    };
    let filename = url
        .path_segments()
        .and_then(|mut parts| parts.next_back().map(str::to_owned))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "downloaded_media".into());
    Ok(json!({
        "is_booru_post": false,
        "file_url": url.to_string(),
        "filename": filename,
        "content_type": content_type,
        "file_size": bytes.len() as i64,
        "width": width,
        "height": height,
        "is_video": content_type.starts_with("video/")
    }))
}

async fn fetch_media_url(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<FetchRequest>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let url = crate::safe_fetch::validate_url(&payload.url).await?;

    if let Some(id) = booru_post_id(&url) {
        let mut api_url = url.clone();
        api_url.set_path(&format!("/posts/{id}.json"));
        api_url.set_query(None);
        api_url.set_fragment(None);
        let fetched = crate::safe_fetch::fetch(api_url.as_str(), 16 * 1024 * 1024).await?;
        if fetched.status == reqwest::StatusCode::NOT_FOUND {
            return Err(AppError::NotFound);
        }
        if fetched.status == reqwest::StatusCode::FORBIDDEN
            || fetched.status == reqwest::StatusCode::UNAUTHORIZED
        {
            return Err(AppError::BadRequest(
                "The booru rejected this request. It may require login for this post.".into(),
            ));
        }
        if !fetched.status.is_success() {
            return Err(AppError::BadRequest(format!(
                "Booru returned HTTP {}",
                fetched.status.as_u16()
            )));
        }
        let data: Value = serde_json::from_slice(&fetched.bytes)
            .map_err(|error| AppError::BadRequest(format!("Invalid booru response: {error}")))?;
        // Some deployments omit the category-specific tag strings but still
        // provide `tag_string`; the fallback in map_booru_post handles that.
        return Ok(Json(map_booru_post(&data, &url, id)));
    }

    Ok(Json(probe_direct(&url).await?))
}

async fn proxy_media_url(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(query): Query<ProxyQuery>,
) -> AppResult<Response> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let url = crate::safe_fetch::validate_url(&query.url).await?;
    let fetched =
        crate::safe_fetch::fetch(url.as_str(), crate::safe_fetch::MAX_REMOTE_BYTES).await?;
    if !fetched.status.is_success() {
        return Err(AppError::BadRequest(format!(
            "Remote server returned HTTP {}",
            fetched.status.as_u16()
        )));
    }
    // Never reflect an arbitrary remote Content-Type: only verified media bytes
    // may be served from this same-origin endpoint.
    let detected = infer::get(&fetched.bytes)
        .map(|kind| kind.mime_type())
        .unwrap_or("application/octet-stream");
    let Some((_, mime_type)) = crate::media::canonical_mime(detected) else {
        return Err(AppError::BadRequest(
            "Remote URL did not return a supported image or video".into(),
        ));
    };
    Response::builder()
        .header(CONTENT_TYPE, mime_type)
        .header(CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(fetched.bytes.to_vec()))
        .map_err(|error| AppError::Internal(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_danbooru_post_id_with_query_string() {
        let url = Url::parse(
            "https://danbooru.donmai.us/posts/12448837?q=jane_doe_%28zenless_zone_zero%29+nipples+",
        )
        .unwrap();
        assert_eq!(booru_post_id(&url), Some(12448837));
    }

    #[test]
    fn maps_booru_post_to_frontend_contract() {
        let url = Url::parse("https://danbooru.donmai.us/posts/12448837").unwrap();
        let data = json!({
            "id": 12448837,
            "rating": "q",
            "source": "https://example.com/art",
            "file_url": "https://cdn.donmai.us/original/12/34/1234.jpg",
            "preview_file_url": "https://cdn.donmai.us/preview/12/34/1234.jpg",
            "md5": "abcdef",
            "file_ext": "jpg",
            "image_width": 1500,
            "image_height": 2000,
            "file_size": 1234567,
            "created_at": "2025-01-02T03:04:05+00:00",
            "tag_string_artist": "jane_doe",
            "tag_string_character": "zenless_zone_zero",
            "tag_string_general": "nipples 1girl"
        });
        let mapped = map_booru_post(&data, &url, 12448837);
        assert_eq!(mapped["is_booru_post"], true);
        assert_eq!(mapped["rating"], "questionable");
        assert_eq!(mapped["filename"], "abcdef.jpg");
        assert_eq!(mapped["width"], 1500);
        assert_eq!(mapped["tags"][0]["name"], "nipples");
        assert_eq!(mapped["tags"][0]["category"], "general");
        assert_eq!(mapped["tags"][2]["name"], "jane_doe");
        assert_eq!(mapped["tags"][2]["category"], "artist");
        assert_eq!(mapped["tags"][3]["category"], "character");
        assert_eq!(mapped["uploaded_at"], "2025-01-02T03:04:05+00:00");
    }

    #[tokio::test]
    async fn rejects_non_http_and_private_urls() {
        assert!(
            crate::safe_fetch::validate_url("ftp://example.com/file.png")
                .await
                .is_err()
        );
        assert!(crate::safe_fetch::validate_url("http://127.0.0.1/file.png")
            .await
            .is_err());
        assert!(crate::safe_fetch::validate_url("http://10.0.0.1/file.png")
            .await
            .is_err());
        assert!(
            crate::safe_fetch::validate_url("http://[::ffff:127.0.0.1]/")
                .await
                .is_err()
        );
    }
}
