mod ai_tagger;
mod auth;
mod backup;
mod cache;
mod classic_import;
mod config;
mod custom_background;
mod custom_themes;
mod db;
mod demo;
mod demo_tags;
mod error;
mod hash_index;
mod job_registry;
mod keybindings;
mod login_limiter;
mod maintenance;
mod media;
mod metadata;
mod models;
mod routes;
mod safe_fetch;
mod search;
mod settings;
mod state;
mod tag_implications;
mod template;
#[cfg(test)]
mod tests;

use crate::config::Config;
use crate::error::AppResult;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, Method, Request};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::serve::ListenerExt;
use axum::Router;
use tower::Layer;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> AppResult<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("migrate-classic") {
        match crate::classic_import::run_cli(&args[2..]).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        }
    }

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = Config::from_env()?;
    if config.demo_mode {
        tracing::warn!(
            "local gallery mode is running without authentication on {}:{}; set DATABASE_URL for the authenticated PostgreSQL mode",
            config.host,
            config.port
        );
    }
    let state = AppState::new(config.clone()).await?;
    tokio::spawn(crate::ai_tagger::jobs::worker_loop(state.clone()));
    if let Some(tagger) = state.inner.ai_tagger.clone() {
        if tagger.is_downloaded() {
            tokio::spawn(async move {
                match tagger.ensure_loaded().await {
                    Ok(()) => tracing::info!("AI tagger model preloaded"),
                    Err(error) => tracing::warn!("AI tagger preload failed: {error}"),
                }
            });
        }
    }
    let app = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port))
        .await?
        .tap_io(|stream| {
            // Without TCP_NODELAY, streamed file/static bodies can stall ~40 ms
            // on keep-alive connections due to Nagle + delayed ACK.
            if let Err(error) = stream.set_nodelay(true) {
                tracing::warn!("failed to set TCP_NODELAY: {error}");
            }
        });
    tracing::info!(
        "Blombooru Rust listening on {}:{}",
        config.host,
        config.port
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminator =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminator.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn redact_uri(uri: &axum::http::Uri) -> String {
    match uri.query() {
        Some(query) if query.contains("api_key=") => {
            let redacted = query
                .split('&')
                .map(|part| {
                    if part.starts_with("api_key=") {
                        "api_key=[REDACTED]"
                    } else {
                        part
                    }
                })
                .collect::<Vec<_>>()
                .join("&");
            format!("{}?{}", uri.path(), redacted)
        }
        _ => uri.to_string(),
    }
}

async fn security_headers(mut request: Request<Body>, next: Next) -> Response {
    let started = std::time::Instant::now();
    let nonce = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    // Overwrite any client-supplied value so templates only ever receive a
    // server-generated nonce for their inline bootstrap/data script blocks.
    if let Ok(value) = HeaderValue::from_str(&nonce) {
        request.headers_mut().insert("x-csp-nonce", value);
    }
    let secure = request
        .headers()
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("https"));
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let csp = format!(
        "default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; \
         style-src 'self' 'unsafe-inline'; script-src 'self' 'nonce-{nonce}'; \
         object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
    );
    let csp_header = HeaderValue::from_str(&csp).unwrap_or_else(|_| {
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        )
    });
    headers.insert(header::CONTENT_SECURITY_POLICY, csp_header);
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if secure {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    let elapsed = started.elapsed();
    if let Ok(value) =
        HeaderValue::from_str(&format!("total;dur={:.1}", elapsed.as_secs_f64() * 1000.0))
    {
        headers.insert(axum::http::HeaderName::from_static("server-timing"), value);
    }
    response
}

fn build_router(state: AppState) -> Router {
    let (api, pages) = if state.inner.demo_mode {
        let api = routes::demo::api_router().nest("/ai-tagger", routes::ai_tagger::router());
        (api, routes::demo::router())
    } else {
        let api = Router::new()
            .route(
                "/media/",
                axum::routing::get(routes::media::list_media).post(routes::media::upload_media),
            )
            .route(
                "/tags/",
                axum::routing::get(routes::tags::list_tags_simple).post(routes::tags::create_tag),
            )
            .route(
                "/media/upload-chunk",
                axum::routing::post(routes::compat::chunk_upload_route),
            )
            .route(
                "/media/archive-chunk",
                axum::routing::post(routes::compat::chunk_upload_route),
            )
            .route(
                "/media/extract-archive",
                axum::routing::post(routes::compat::extract_archive_route),
            )
            .route(
                "/albums/prune",
                axum::routing::post(routes::compat::prune_albums_route),
            )
            .route(
                "/albums/recalculate",
                axum::routing::post(routes::compat::recalculate_albums_route),
            )
            .nest("/media", routes::media::router())
            .route(
                "/tags/batch-resolve-combined",
                axum::routing::post(routes::compat::batch_resolve_combined_route),
            )
            .nest("/tags", routes::tags::router())
            .nest("/albums", routes::albums::router())
            .nest("/uploads", routes::uploads::router())
            .merge(routes::auth::router())
            .merge(routes::system::router())
            .nest("/ai-tagger", routes::ai_tagger::router())
            .fallback(routes::compat::fallback)
            .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
            .layer(middleware::from_fn_with_state(state.clone(), auth_gate));
        let pages =
            routes::pages::router().layer(middleware::from_fn_with_state(state.clone(), auth_gate));
        (api, pages)
    };

    // Cross-origin access is opt-in via CORS_ORIGINS (comma-separated). Same
    // origin needs no CORS layer at all.
    let origins = std::env::var("CORS_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|value| HeaderValue::from_str(value.trim()).ok())
        .collect::<Vec<_>>();
    let cors = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);
    let api = api.layer(cors);

    Router::new()
        .nest("/api", api)
        .merge(pages)
        .nest_service(
            "/static",
            SetResponseHeaderLayer::overriding(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            )
            .layer(ServeDir::new(
                state.inner.config.frontend_dir.join("static"),
            )),
        )
        .nest_service(
            "/data/themes",
            ServeDir::new(state.inner.config.data_dir.join("custom_themes")),
        )
        .route("/sw.js", axum::routing::get(service_worker))
        .route("/manifest.json", axum::routing::get(manifest))
        .layer(CompressionLayer::new())
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ))
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request<Body>| {
                tracing::debug_span!(
                    "http.request",
                    method = %request.method(),
                    uri = %redact_uri(request.uri())
                )
            }),
        )
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn auth_gate(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> axum::response::Response {
    let settings = state.inner.settings.read().await.clone();
    // Nested routers see the path with their prefix stripped, so use the
    // original URI when deciding whether a request is a public API route.
    let original_uri = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|original| original.0.clone())
        .unwrap_or_else(|| request.uri().clone());
    let path = original_uri.path();
    let is_api = path.starts_with("/api");
    let public = if is_api {
        matches!(
            path,
            "/api/instance-info"
                | "/api/admin/login"
                | "/api/admin/onboarding"
                | "/api/admin/first-run"
                | "/api/search/syntax-guide"
                | "/api/changelog"
                | "/api/acknowledgements"
                | "/api/health"
                | "/api/ai-tagger/status"
        ) || path.starts_with("/api/shared/")
    } else {
        matches!(path, "/login" | "/manifest.json" | "/sw.js") || path.starts_with("/shared/")
    };
    let onboarding = state
        .inner
        .onboarding_required
        .load(std::sync::atomic::Ordering::Relaxed);
    if !settings.require_auth || public || (onboarding && path == "/") {
        return next.run(request).await;
    }
    let headers = request.headers().clone();
    let uri = original_uri;
    match crate::auth::authenticate(&state, &headers, &uri).await {
        Ok(auth) if auth.user.is_some() => next.run(request).await,
        _ if is_api => crate::error::AppError::Unauthorized.into_response(),
        _ => Redirect::to(&format!(
            "/login?return={}",
            crate::routes::pages::urlencoding_encode(&uri.to_string())
        ))
        .into_response(),
    }
}

async fn service_worker(State(state): State<AppState>) -> axum::response::Response {
    match &state.inner.service_worker_js {
        Some(content) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/javascript"),
            )],
            content.as_ref().to_owned(),
        )
            .into_response(),
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

async fn manifest(State(state): State<AppState>) -> axum::Json<serde_json::Value> {
    let settings = state.inner.settings.read().await.clone();
    axum::Json(serde_json::json!({
        "name": settings.app_name,
        "short_name": settings.app_name,
        "description": "A personal self-hosted media booru",
        "id": "/",
        "scope": "/",
        "start_url": "/",
        "display": "standalone",
        "background_color": "#0f172a",
        "theme_color": "#3b82f6",
        "orientation": "any",
        "icons": [
            { "src": "/static/images/pwa-icon.png", "sizes": "512x512", "type": "image/png" },
            { "src": "/static/images/pwa-icon-192.png", "sizes": "192x192", "type": "image/png" }
        ]
    }))
}
