use crate::auth::{hash_password, verify_password};
use crate::media::{extension, image_dimensions, load_image, media_type, sanitize_filename};
use crate::search::parse;

/// Serializes tests that truncate and seed the shared PostgreSQL test database.
static DB_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// jsonwebtoken 12 requires a process-level crypto provider. Without the
/// `rust_crypto` feature this panics at the first encode/decode, which breaks
/// login and session cookies even though every other test passes.
#[test]
fn jwt_sign_and_verify_round_trip() {
    use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Claims {
        sub: String,
        exp: i64,
    }

    let key = b"01234567890123456789012345678901";
    let claims = Claims {
        sub: "admin".to_owned(),
        exp: 4_102_444_800, // 2100-01-01
    };
    let token = encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(key).expect("encoding key"),
    )
    .expect("encode token");
    let data = decode::<Claims>(
        &token,
        &DecodingKey::from_secret(key).expect("decoding key"),
        &Validation::new(Algorithm::HS256),
    )
    .expect("decode token");
    assert_eq!(data.claims.sub, "admin");
}

#[test]
fn parses_tags_and_qualifiers() {
    let query = parse(
        r#"cat -dog rating:safe,explicit type:image sort:filename order:asc "blue sky" id:42"#,
    );
    assert_eq!(query.include_tags, vec!["cat", "blue_sky"]);
    assert_eq!(query.exclude_tags, vec!["dog"]);
    assert_eq!(query.ratings, vec!["safe", "explicit"]);
    assert_eq!(query.file_types, vec!["image"]);
    assert_eq!(query.sort.as_deref(), Some("filename"));
    assert_eq!(query.order.as_deref(), Some("asc"));
    assert_eq!(query.id, Some(42));
    assert_eq!(query.canonical, "cat -dog \"blue sky\"");
}

#[test]
fn parses_parent_and_wildcard_tags() {
    let query = parse("parent:none artist:*");
    assert!(matches!(
        query.parent,
        Some(crate::search::ParentFilter::None)
    ));
    assert_eq!(query.include_tags, vec!["artist:*"]);
}

#[test]
fn password_hashes_round_trip() {
    let hash = hash_password("correct horse battery staple").unwrap();
    assert!(verify_password("correct horse battery staple", &hash));
    assert!(!verify_password("wrong password", &hash));
}

#[test]
fn sanitizes_upload_filenames() {
    assert_eq!(sanitize_filename("../../cats/photo:1.jpg"), "photo_1.jpg");
    assert_eq!(sanitize_filename(".."), "upload");
    assert_eq!(extension("photo.JPEG"), "jpeg");
}

#[test]
fn keeps_uploaded_folder_structure() {
    use crate::media::relative_upload_dir;
    // Folder uploads keep the folder the user picked.
    assert_eq!(
        relative_upload_dir("rat_huang/20260322_Juufuutei Raden_01.jxl"),
        "rat_huang"
    );
    assert_eq!(relative_upload_dir("a/b/c.png"), "a/b");
    // A bare file name has no folder part.
    assert_eq!(relative_upload_dir("photo.png"), "");
    // Paths relative to the media root do not nest inside Images/ again.
    assert_eq!(
        relative_upload_dir("original/Images/rat_huang/photo.png"),
        "rat_huang"
    );
    // Traversal and separators are neutralized.
    assert_eq!(relative_upload_dir("../../etc/passwd"), "etc");
    assert_eq!(relative_upload_dir("rat\\sub\\photo.png"), "rat/sub");
}

#[test]
fn detects_media_types() {
    assert_eq!(media_type("cat.png", ""), Some(("image", "image/png")));
    assert_eq!(media_type("cat.jxl", ""), Some(("image", "image/jxl")));
    assert_eq!(media_type("cat.heic", ""), Some(("image", "image/heic")));
    assert_eq!(media_type("cat.HEIF", ""), Some(("image", "image/heic")));
    assert_eq!(media_type("cat.avif", ""), Some(("image", "image/avif")));
    assert_eq!(media_type("clip.mp4", ""), Some(("video", "video/mp4")));
    // Sniffed content wins over a misleading filename.
    assert_eq!(
        media_type("cat.png", "image/jxl"),
        Some(("image", "image/jxl"))
    );
    assert_eq!(media_type("notes.txt", "text/plain"), None);
}

#[test]
fn decodes_jxl_and_generates_thumbnail() {
    let path = std::env::temp_dir().join(format!("blombooru-jxl-{}.jxl", uuid::Uuid::new_v4()));
    std::fs::write(
        &path,
        include_bytes!("../tests/fixtures/spline_on_first_frame.jxl"),
    )
    .unwrap();

    let (width, height) = image_dimensions(&path).unwrap();
    assert!(width > 0);
    assert!(height > 0);
    let image = load_image(&path).unwrap();
    assert_eq!(image.width(), width);
    assert_eq!(image.height(), height);

    let thumbnail = image.thumbnail(64, 64);
    let thumbnail_path = path.with_extension("jpg");
    thumbnail
        .save_with_format(&thumbnail_path, image::ImageFormat::Jpeg)
        .unwrap();
    assert!(thumbnail_path.is_file());

    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(thumbnail_path).unwrap();
}

#[tokio::test]
async fn public_pages_render_without_database() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("blombooru-rs-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: true,
    };
    let sample = image::RgbImage::from_pixel(8, 8, image::Rgb([80, 120, 200]));
    sample.save(root.join("media/original/sample.png")).unwrap();
    let state = AppState::new(config).await.unwrap();
    let app = crate::build_router(state);
    for (path, expected) in [
        ("/", StatusCode::OK),
        ("/login", StatusCode::SEE_OTHER),
        ("/tags", StatusCode::OK),
        ("/albums", StatusCode::OK),
        ("/api/instance-info", StatusCode::OK),
        ("/api/ai-tagger/status", StatusCode::OK),
        ("/api/ai-tagger/settings", StatusCode::OK),
    ] {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        if status != expected {
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            panic!(
                "{path}: expected {expected}, got {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
    }
    let request = Request::builder()
        .uri("/admin")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/ai-tagger/download/not-a-model")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let request = Request::builder()
        .uri("/api/media")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["items"].as_array().unwrap().len(), 1);
    assert_eq!(value["items"][0]["filename"], "sample.png");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn thumbnail_maintenance_jobs_work_in_demo_mode() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("blombooru-thumbs-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: true,
    };
    let sample = image::RgbImage::from_pixel(8, 8, image::Rgb([80, 120, 200]));
    sample.save(root.join("media/original/sample.png")).unwrap();
    let state = AppState::new(config).await.unwrap();
    let app = crate::build_router(state);

    let thumbnail = std::fs::read_dir(root.join("media/thumbnails"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::remove_file(thumbnail).unwrap();

    for (endpoint, job) in [
        (
            "/api/admin/generate-missing-thumbnails?background=true",
            "generate_missing_thumbnails",
        ),
        (
            "/api/admin/regenerate-all-thumbnails?background=true",
            "regenerate_all_thumbnails",
        ),
    ] {
        let request = Request::builder()
            .method(Method::POST)
            .uri(endpoint)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let request = Request::builder()
            .uri(format!("/api/admin/maintenance/status/{job}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["running"], false);
        assert_eq!(status["result"]["generated"], 1);
    }

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn url_import_fetch_route_is_registered() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("blombooru-url-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: true,
    };
    let state = AppState::new(config).await.unwrap();
    let app = crate::build_router(state);

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/media/url-import/fetch")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"url":"not-a-url"}"#))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn production_router_builds_and_ai_routes_require_admin() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("blombooru-router-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: false,
    };
    let state = AppState::new(config.clone()).await.unwrap();
    let app = crate::build_router(state);

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/ai-tagger/predict/1")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/scan-media")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let request = Request::builder()
        .uri("/api/tag-implications/")
        .body(Body::empty())
        .unwrap();
    let app2 = crate::build_router(crate::state::AppState::new(config).await.unwrap());
    let response = app2.oneshot(request).await.unwrap();
    // Endpoint is registered; without a database it reports 404 instead of
    // falling through to the generic compat handler.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn custom_themes_and_job_registry_work() {
    use crate::config::Config;
    use crate::state::AppState;
    use serde_json::json;

    let root = std::env::temp_dir().join(format!("blombooru-themes-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: true,
    };
    let state = AppState::new(config).await.unwrap();

    crate::custom_themes::upsert(
        &state,
        None,
        &json!({ "name": "My Theme", "is_dark": true }),
        Some("body { color: red; }"),
    )
    .await
    .unwrap();
    let themes = crate::custom_themes::list(&state).await;
    assert_eq!(themes.len(), 1);
    let id = themes[0]["id"].as_str().unwrap().to_owned();
    assert!(crate::custom_themes::export(&state, &id)
        .unwrap()
        .contains("color: red"));
    crate::custom_themes::delete(&state, &id).await.unwrap();
    assert!(crate::custom_themes::list(&state).await.is_empty());

    crate::job_registry::set("smoke", json!({ "ok": true }));
    assert_eq!(
        crate::job_registry::get("smoke").unwrap()["result"]["ok"],
        true
    );
    assert!(crate::job_registry::all()["smoke"].is_object());

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn media_update_distinguishes_omitted_fields_from_explicit_nulls() {
    use crate::models::MediaUpdate;
    use serde_json::json;

    let omitted: MediaUpdate = serde_json::from_value(json!({ "rating": "safe" })).unwrap();
    assert!(omitted.parent_id.is_none());
    assert!(omitted.source.is_none());
    assert!(omitted.description.is_none());
    assert!(omitted.custom_date.is_none());

    let cleared: MediaUpdate = serde_json::from_value(json!({
        "parent_id": null,
        "source": null,
        "description": null,
        "custom_date": null
    }))
    .unwrap();
    assert!(matches!(cleared.parent_id, Some(None)));
    assert!(matches!(cleared.source, Some(None)));
    assert!(matches!(cleared.description, Some(None)));
    assert!(matches!(cleared.custom_date, Some(None)));

    let set: MediaUpdate = serde_json::from_value(json!({ "parent_id": 42 })).unwrap();
    assert!(matches!(set.parent_id, Some(Some(42))));
}

#[test]
fn upload_bulk_update_accepts_nullable_arrays() {
    use crate::routes::uploads::BulkUpdate;
    use serde_json::json;

    let update: BulkUpdate = serde_json::from_value(json!({
        "item_ids": [],
        "rating": null,
        "source": null,
        "description": null,
        "album_ids": null,
        "add_album_ids": null,
        "remove_album_ids": null,
        "add_tags": null,
        "remove_tag_names": null
    }))
    .unwrap();
    assert!(update.add_tags.is_none());
    assert!(update.remove_tag_names.is_none());
    assert!(update.album_ids.is_none());
    assert!(update.add_album_ids.is_none());
    assert!(update.remove_album_ids.is_none());
}

#[tokio::test]
async fn shared_file_is_stripped_when_metadata_sharing_is_disabled() {
    use crate::config::Config;
    use crate::models::Media;
    use crate::state::AppState;
    use chrono::Utc;
    use uuid::Uuid;

    let root = std::env::temp_dir().join(format!("blombooru-strip-{}", Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let original = root.join("media/original/sample.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([80, 120, 200]))
        .save(&original)
        .unwrap();

    let media = Media {
        id: 1,
        filename: "sample.png".into(),
        path: "original/sample.png".into(),
        transcoded_path: None,
        thumbnail_path: None,
        hash: "teststrip".into(),
        file_type: "image".into(),
        mime_type: "image/png".into(),
        file_size: std::fs::metadata(&original).unwrap().len() as i64,
        width: Some(8),
        height: Some(8),
        duration: None,
        rating: "safe".into(),
        star_rating: 0.0,
        uploaded_at: Utc::now(),
        custom_date: Utc::now(),
        is_shared: true,
        share_uuid: Some(Uuid::new_v4()),
        share_ai_metadata: false,
        share_language: None,
        source: None,
        description: None,
        parent_id: None,
        parent_sort_position: None,
    };
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: true,
    };
    let state = AppState::new(config).await.unwrap();

    let stripped = crate::media::shared_file_path(&state, &media)
        .await
        .unwrap();
    assert_ne!(stripped, original);
    assert!(stripped.is_file());
    let bytes = std::fs::read(&stripped).unwrap();
    let windows = bytes
        .windows(4)
        .map(|chunk| chunk.to_vec())
        .collect::<Vec<_>>();
    assert!(!windows.iter().any(|chunk| chunk == b"tEXt"));
    assert!(!windows.iter().any(|chunk| chunk == b"iTXt"));
    assert!(!windows.iter().any(|chunk| chunk == b"eXIf"));

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn security_hardening_gates_writes_and_escapes_paths() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("blombooru-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = |demo: bool| Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: demo,
    };

    let production = crate::build_router(AppState::new(config(false)).await.unwrap());
    for (method, uri) in [
        (Method::POST, "/api/tag-implications/"),
        (Method::POST, "/api/media/upload-chunk"),
        (Method::POST, "/api/media/extract-archive"),
        (Method::POST, "/api/albums/prune"),
    ] {
        let request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let response = production.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{uri} must require admin credentials"
        );
    }
    let themes = Request::builder()
        .uri("/api/admin/themes")
        .body(Body::empty())
        .unwrap();
    let response = production.clone().oneshot(themes).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let page = Request::builder().uri("/").body(Body::empty()).unwrap();
    let response = production.clone().oneshot(page).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("content-security-policy"));
    assert!(response.headers().contains_key("referrer-policy"));

    let demo = crate::build_router(AppState::new(config(true)).await.unwrap());
    for lang in ["../../data/settings", "/app/data/settings", "../nope"] {
        let request = Request::builder()
            .uri(format!("/api/admin/translations?lang={lang}"))
            .body(Body::empty())
            .unwrap();
        let response = demo.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "lang={lang}");
    }

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn public_api_routes_stay_public_when_auth_is_required() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use std::sync::atomic::Ordering;
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("blombooru-auth-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: false,
    };
    let state = AppState::new(config).await.unwrap();
    state.inner.settings.write().await.require_auth = true;
    state
        .inner
        .onboarding_required
        .store(false, Ordering::SeqCst);
    let app = crate::build_router(state);

    for uri in ["/api/ai-tagger/status", "/api/admin/first-run"] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri} must stay public");
    }

    // Health needs a database in this fixture, so 503 is fine as long as the
    // auth gate lets it through instead of redirecting to /login.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(
        response.status(),
        StatusCode::SEE_OTHER,
        "public API route must not redirect to login"
    );

    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/admin/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "protected API routes must return 401, not a login redirect"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn protected_compat_routes_return_401_not_redirect_when_auth_is_required() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use std::sync::atomic::Ordering;
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("blombooru-auth-compat-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: false,
    };
    let state = AppState::new(config).await.unwrap();
    state.inner.settings.write().await.require_auth = true;
    state
        .inner
        .onboarding_required
        .store(false, Ordering::SeqCst);
    let app = crate::build_router(state);

    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/tags/batch-resolve-combined")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "compat POST must return 401, not a login redirect"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn batch_resolve_combined_route_accepts_post() {
    use crate::config::Config;
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    let root =
        std::env::temp_dir().join(format!("blombooru-resolve-route-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("media/original")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: None,
        secret_key: vec![b'x'; 32],
        data_dir: root.join("data"),
        media_dir: root.join("media"),
        frontend_dir: "frontend".into(),
        max_upload_mb: 10,
        cookie_secure: false,
        app_name: "Blombooru Test".into(),
        demo_mode: true,
    };
    let state = AppState::new(config).await.unwrap();
    let app = crate::build_router(state);
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/tags/batch-resolve-combined")
                .header("content-type", "application/json")
                .body(Body::from("{\"items\":[]}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "POST must not be 405");
    std::fs::remove_dir_all(root).unwrap();
}

fn meta<'a>(query: &'a crate::search::ParsedQuery, key: &str, negated: bool) -> Vec<&'a str> {
    query
        .meta
        .iter()
        .filter(|item| item.key == key && item.negated == negated)
        .flat_map(|item| item.values.iter().map(String::as_str))
        .collect()
}

#[test]
fn parses_negated_qualifiers_and_quoted_values() {
    let query = parse(r#"-rating:e -source:twitter "blue sky" -filename:"cat*.png""#);
    assert!(query.ratings.is_empty());
    assert_eq!(query.include_tags, vec!["blue_sky"]);
    assert_eq!(query.canonical, "\"blue sky\"");
    assert_eq!(meta(&query, "rating", true), vec!["e"]);
    assert_eq!(meta(&query, "source", true), vec!["twitter"]);
    assert_eq!(meta(&query, "filename", true), vec!["cat*.png"]);
}

#[test]
fn parses_unknown_qualifier_as_literal_tag() {
    let query = parse("foo:bar -weird:thing");
    assert_eq!(query.include_tags, vec!["foo:bar"]);
    assert_eq!(query.exclude_tags, vec!["weird:thing"]);
    // Canonical keeps the raw value tokens, exactly as before this rewrite.
    assert_eq!(query.canonical, "bar -thing");
}

#[test]
fn parses_wildcard_and_fuzzy_tags() {
    let query = parse("*girl? *_eyes -dog*");
    assert_eq!(query.include_tags, vec!["*girl?", "*_eyes"]);
    assert_eq!(query.exclude_tags, vec!["dog*"]);
    assert_eq!(query.canonical, "*girl? *_eyes -dog*");
}

#[test]
fn parses_id_ranges_lists_and_dimensions() {
    let query = parse("id:1,2,3 -id:>=100 width:>=1920 height:<1080 duration:10..60");
    assert_eq!(query.id, Some(1));
    assert_eq!(meta(&query, "id", false), vec!["1", "2", "3"]);
    assert_eq!(meta(&query, "id", true), vec![">=100"]);
    assert_eq!(meta(&query, "width", false), vec![">=1920"]);
    assert_eq!(meta(&query, "height", false), vec!["<1080"]);
    assert_eq!(meta(&query, "duration", false), vec!["10..60"]);
}

#[test]
fn parses_filesize_units_and_fuzzy_values() {
    let query = parse("filesize:52mb -filesize:>5mb filesize:1.5g,b");
    assert_eq!(meta(&query, "filesize", false), vec!["52mb", "1.5g", "b"]);
    assert_eq!(meta(&query, "filesize", true), vec![">5mb"]);
}

#[test]
fn parses_age_comparison_inversion() {
    let query = parse("age:<24h age:1w..1mo custom_age:>=30d -age:2d");
    assert_eq!(meta(&query, "age", false), vec!["<24h", "1w..1mo"]);
    assert_eq!(meta(&query, "custom_age", false), vec![">=30d"]);
    assert_eq!(meta(&query, "age", true), vec!["2d"]);
}

#[test]
fn parses_parent_and_child_values() {
    let query = parse("parent:none child:any -child:200 -parent:any");
    assert!(matches!(
        query.parent,
        Some(crate::search::ParentFilter::None)
    ));
    assert_eq!(meta(&query, "parent", false), vec!["none"]);
    assert_eq!(meta(&query, "parent", true), vec!["any"]);
    assert_eq!(meta(&query, "child", false), vec!["any"]);
    assert_eq!(meta(&query, "child", true), vec!["200"]);
}

#[test]
fn parses_album_pool_and_tree_values() {
    let query = parse("album:favorites pool:1 album_tree:art_book -pool_tree:sub_album");
    assert_eq!(meta(&query, "album", false), vec!["favorites"]);
    assert_eq!(meta(&query, "pool", false), vec!["1"]);
    assert_eq!(meta(&query, "album_tree", false), vec!["art_book"]);
    assert_eq!(meta(&query, "pool_tree", true), vec!["sub_album"]);
}

#[test]
fn parses_tag_count_qualifiers() {
    let query = parse("tagcount:>20 arttags:0 -gentags:<=5");
    assert_eq!(meta(&query, "tagcount", false), vec![">20"]);
    assert_eq!(meta(&query, "arttags", false), vec!["0"]);
    assert_eq!(meta(&query, "gentags", true), vec!["<=5"]);
}

#[test]
fn parses_source_and_filename_patterns() {
    let query = parse("source:twitter,none filename:scan_* *.jpg name:photo");
    assert_eq!(meta(&query, "source", false), vec!["twitter", "none"]);
    assert_eq!(meta(&query, "filename", false), vec!["scan_*"]);
    assert_eq!(meta(&query, "name", false), vec!["photo"]);
    assert_eq!(query.include_tags, vec!["*.jpg"]);
}

#[test]
fn parses_sort_suffixes_and_validation() {
    let query = parse("sort:filename_asc order:id_desc");
    assert_eq!(query.sort.as_deref(), Some("filename_asc"));
    assert_eq!(query.order.as_deref(), Some("id_desc"));
    for sort in [
        "id",
        "date_asc",
        "custom_date_desc",
        "filesize",
        "width_desc",
        "height_asc",
        "mpixels_desc",
        "landscape",
        "portrait",
        "rating_asc",
        "filename_asc",
        "filetype_desc",
        "md5_asc",
        "tagcount_desc",
        "gentags_desc",
        "arttags_asc",
        "chartags_desc",
        "copytags_desc",
        "metatags_desc",
        "duration_asc",
        "similarity_desc",
        "custom",
    ] {
        assert!(crate::search::validate_sort(sort).is_ok(), "{sort}");
    }
    assert!(crate::search::validate_sort("bogus").is_err());
}

#[test]
fn parses_seeded_random_and_custom_order() {
    let query = parse("order:random:42 id:5,2,8");
    assert_eq!(query.order.as_deref(), Some("random:42"));
    assert_eq!(meta(&query, "id", false), vec!["5", "2", "8"]);
    assert!(crate::search::validate_sort("random:42").is_ok());
    assert!(crate::search::validate_sort("shuffle:seed").is_ok());
    let custom = parse("id:5,2,8 sort:custom");
    assert_eq!(custom.sort.as_deref(), Some("custom"));
}

#[test]
fn parses_repeated_qualifiers_by_folding_values() {
    let query = parse("rating:s rating:q id:1 id:2,3 -tagcount:0 -tagcount:>5");
    assert_eq!(query.ratings, vec!["safe", "questionable"]);
    assert_eq!(meta(&query, "id", false), vec!["1", "2", "3"]);
    assert_eq!(meta(&query, "tagcount", true), vec!["0", ">5"]);
}

#[test]
fn parses_similarity_terms() {
    let query = parse("similar_to:100,200 -similar_to_strict:abc order:similarity_desc");
    assert_eq!(meta(&query, "similar_to", false), vec!["100", "200"]);
    assert_eq!(meta(&query, "similar_to_strict", true), vec!["abc"]);
    assert_eq!(query.order.as_deref(), Some("similarity_desc"));
}

#[test]
fn parses_dates_and_hashes() {
    let query = parse("date:>=2024-01-01 custom_date:2024-01-01..2024-12-31 md5:d34e hash:ABCDEF");
    assert_eq!(meta(&query, "date", false), vec![">=2024-01-01"]);
    assert_eq!(
        meta(&query, "custom_date", false),
        vec!["2024-01-01..2024-12-31"]
    );
    assert_eq!(meta(&query, "md5", false), vec!["d34e"]);
    assert_eq!(meta(&query, "hash", false), vec!["abcdef"]);
}

#[test]
#[ignore]
fn avif_encode_speed_bench() {
    use image::{ImageEncoder, RgbaImage};
    use std::time::Instant;
    let (width, height) = (400u32, 400u32);
    let mut buffer = RgbaImage::new(width, height);
    for (x, y, pixel) in buffer.enumerate_pixels_mut() {
        *pixel = image::Rgba([
            (x * 255 / width) as u8,
            (y * 255 / height) as u8,
            ((x + y) % 256) as u8,
            255,
        ]);
    }
    let image = image::DynamicImage::ImageRgba8(buffer);
    for speed in [6u8, 8, 10] {
        let started = Instant::now();
        let mut out = Vec::new();
        image::codecs::avif::AvifEncoder::new_with_speed_quality(&mut out, speed, 60)
            .write_image(
                image.as_bytes(),
                width,
                height,
                image::ColorType::Rgba8.into(),
            )
            .unwrap();
        println!(
            "speed={speed} bytes={} elapsed={:?}",
            out.len(),
            started.elapsed()
        );
    }
}

/// Exercises the real PostgreSQL schema: migrations, inserts, tag filtering
/// and lookups. Skipped unless `TEST_DATABASE_URL` is set; CI provides a
/// disposable `postgres:17` service.
#[tokio::test]
async fn postgres_schema_and_media_round_trip() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL is not set; skipping PostgreSQL integration test");
        return;
    };
    let _guard = DB_TEST_LOCK.lock().await;
    let pool = crate::db::connect(&url).await.expect("connect and migrate");

    sqlx::query("TRUNCATE media_tags, tags, media RESTART IDENTITY CASCADE")
        .execute(&pool)
        .await
        .expect("truncate fixture tables");

    let media_id: i64 = sqlx::query_scalar(
        "INSERT INTO media \
         (filename, path, hash, file_type, mime_type, file_size, width, height, rating) \
         VALUES ('test.jpg', 'original/test.jpg', repeat('a', 64), 'image', 'image/jpeg', 1234, 1920, 1080, 'safe') \
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert media");

    let tag_id: i64 = sqlx::query_scalar(
        "INSERT INTO tags (name, category, post_count) \
         VALUES ('test_tag', 'general', 1) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert tag");

    sqlx::query("INSERT INTO media_tags (media_id, tag_id) VALUES ($1, $2)")
        .bind(media_id)
        .bind(tag_id)
        .execute(&pool)
        .await
        .expect("link tag");

    let (items, total) =
        crate::db::list_media(&pool, &[], &[], &[], "uploaded_at", "desc", 1, 10, None)
            .await
            .expect("list media");
    assert_eq!(total, 1);
    assert_eq!(items[0].id, media_id);
    assert_eq!(items[0].filename, "test.jpg");

    let (filtered, filtered_total) = crate::db::list_media(
        &pool,
        &["test_tag".to_owned()],
        &[],
        &[],
        "uploaded_at",
        "desc",
        1,
        10,
        None,
    )
    .await
    .expect("filter by tag");
    assert_eq!(filtered_total, 1);
    assert_eq!(filtered[0].id, media_id);

    let (_, missing_total) = crate::db::list_media(
        &pool,
        &["missing_tag".to_owned()],
        &[],
        &[],
        "uploaded_at",
        "desc",
        1,
        10,
        None,
    )
    .await
    .expect("filter by unknown tag");
    assert_eq!(missing_total, 0);

    let tags = crate::db::media_tags(&pool, media_id)
        .await
        .expect("load media tags");
    assert!(tags.iter().any(|tag| tag.name == "test_tag"));

    let found = crate::db::find_media(&pool, media_id)
        .await
        .expect("find media")
        .expect("media row exists");
    assert_eq!(found.filename, "test.jpg");
}

async fn insert_adjacency_media(
    pool: &sqlx::PgPool,
    name: &str,
    rating: &str,
    uploaded_at: &str,
) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO media \
         (filename, path, hash, file_type, mime_type, file_size, width, height, rating, uploaded_at) \
         VALUES ($1, $2, $3, 'image', 'image/jpeg', 1000, 100, 100, \
                 $4::rating_enum, $5::timestamptz) \
         RETURNING id",
    )
    .bind(name)
    .bind(format!("original/{name}"))
    .bind(format!("{name:0>64}"))
    .bind(rating)
    .bind(uploaded_at)
    .fetch_one(pool)
    .await
    .expect("insert media")
}

/// Adjacent navigation must follow the filtering and ordering of the gallery
/// the user came from, not raw insertion order.
#[tokio::test]
async fn postgres_adjacency_follows_gallery_context() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL is not set; skipping adjacency test");
        return;
    };
    let _guard = DB_TEST_LOCK.lock().await;
    let pool = crate::db::connect(&url).await.expect("connect and migrate");

    sqlx::query("TRUNCATE media_tags, tags, media, album_media, albums RESTART IDENTITY CASCADE")
        .execute(&pool)
        .await
        .expect("truncate fixture tables");

    let a = insert_adjacency_media(&pool, "a.jpg", "safe", "2024-01-01T00:00:00Z").await;
    let b = insert_adjacency_media(&pool, "b.jpg", "explicit", "2024-01-02T00:00:00Z").await;
    let c = insert_adjacency_media(&pool, "c.jpg", "safe", "2024-01-03T00:00:00Z").await;

    let settings = crate::settings::Settings::default();

    // Default order is uploaded_at DESC: c (newest), then a (oldest).
    let newest = crate::search::adjacent_for_query(&pool, c, "", Some("safe"), &settings)
        .await
        .expect("adjacent newest")
        .expect("newest is in the safe set");
    assert_eq!(newest.prev_id, None);
    assert_eq!(newest.next_id, Some(a));

    let oldest = crate::search::adjacent_for_query(&pool, a, "", Some("safe"), &settings)
        .await
        .expect("adjacent oldest")
        .expect("oldest is in the safe set");
    assert_eq!(oldest.prev_id, Some(c));
    assert_eq!(oldest.next_id, None);

    // Media outside the current filter have no neighbours in that context.
    assert!(
        crate::search::adjacent_for_query(&pool, b, "", Some("safe"), &settings)
            .await
            .expect("adjacent excluded")
            .is_none()
    );

    // The same media under filename ASC is ordered differently.
    let by_name = crate::search::adjacent_for_query(
        &pool,
        a,
        " sort:filename order:asc",
        Some("safe"),
        &settings,
    )
    .await
    .expect("adjacent by name")
    .expect("a is in the safe set");
    assert_eq!(by_name.prev_id, None);
    assert_eq!(by_name.next_id, Some(c));

    // Sort expressions with subqueries and bound seeds must also work inside
    // the window definition.
    for sort in ["tag_count", "random", "file_size"] {
        let query = format!(" sort:{sort} order:desc");
        assert!(
            crate::search::adjacent_for_query(&pool, a, &query, Some("safe"), &settings)
                .await
                .expect("adjacent sort expression")
                .is_some(),
            "{sort} adjacency should still find the current item"
        );
    }

    // Album order is independent of the gallery ordering.
    let album_id: i64 =
        sqlx::query_scalar("INSERT INTO albums (name) VALUES ('adjacency') RETURNING id")
            .fetch_one(&pool)
            .await
            .expect("insert album");
    for (media_id, position) in [(a, 10i32), (b, 20), (c, 30)] {
        sqlx::query(
            "INSERT INTO album_media (album_id, media_id, sort_position) VALUES ($1, $2, $3)",
        )
        .bind(album_id)
        .bind(media_id)
        .bind(position)
        .execute(&pool)
        .await
        .expect("link album media");
    }
    let in_album = crate::db::adjacent_in_album(&pool, album_id, b, false)
        .await
        .expect("adjacent in album")
        .expect("b is in the album");
    assert_eq!(in_album.prev_id, Some(a));
    assert_eq!(in_album.next_id, Some(c));

    // Children are excluded from the gallery when "Only parents" is active.
    let child = insert_adjacency_media(&pool, "child.jpg", "safe", "2024-01-04T00:00:00Z").await;
    sqlx::query("UPDATE media SET parent_id = $1 WHERE id = $2")
        .bind(a)
        .bind(child)
        .execute(&pool)
        .await
        .expect("set parent");
    let with_child = crate::search::adjacent_for_query(&pool, c, "", Some("safe"), &settings)
        .await
        .expect("adjacent with child")
        .expect("c is in the safe set");
    assert_eq!(with_child.prev_id, Some(child));
    let roots_only =
        crate::search::adjacent_for_query(&pool, c, " parent:none", Some("safe"), &settings)
            .await
            .expect("adjacent roots only")
            .expect("c is in the safe set");
    assert_eq!(roots_only.prev_id, None);
    assert_eq!(roots_only.next_id, Some(a));

    // The album variant applies the same filter.
    sqlx::query("INSERT INTO album_media (album_id, media_id, sort_position) VALUES ($1, $2, 40)")
        .bind(album_id)
        .bind(child)
        .execute(&pool)
        .await
        .expect("link child album media");
    let album_roots = crate::db::adjacent_in_album(&pool, album_id, c, true)
        .await
        .expect("adjacent album roots")
        .expect("c is in the album");
    assert_eq!(album_roots.prev_id, Some(b));
    assert_eq!(album_roots.next_id, None);
    let album_all = crate::db::adjacent_in_album(&pool, album_id, c, false)
        .await
        .expect("adjacent album all")
        .expect("c is in the album");
    assert_eq!(album_all.next_id, Some(child));
}
