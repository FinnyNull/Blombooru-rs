use crate::auth::{
    admin_mode_cookie, clear_session_cookies, create_token, generate_api_key, hash_password,
    require_admin, session_cookie, verify_password,
};
use crate::db;
use crate::error::{AppError, AppResult};
use crate::models::{LoginRequest, OnboardingRequest, TokenResponse};
use crate::settings::SettingsUpdate;
use crate::state::AppState;
use axum::extract::{ConnectInfo, Multipart, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/admin/first-run", axum::routing::get(first_run))
        .route("/admin/onboarding", axum::routing::post(onboarding))
        .route(
            "/admin/onboarding/import",
            axum::routing::post(onboarding_import),
        )
        .route("/admin/login", axum::routing::post(login))
        .route("/admin/logout", axum::routing::post(logout))
        .route(
            "/admin/logout-everywhere",
            axum::routing::post(logout_everywhere),
        )
        .route(
            "/admin/toggle-admin-mode",
            axum::routing::post(toggle_admin_mode),
        )
        .route(
            "/admin/settings",
            axum::routing::get(get_settings).patch(update_settings),
        )
        .route(
            "/admin/api-keys",
            axum::routing::get(list_api_keys).post(create_api_key),
        )
        .route(
            "/admin/api-keys/{id}",
            axum::routing::delete(delete_api_key),
        )
}

pub(crate) fn secure_cookies(state: &AppState, headers: &HeaderMap) -> bool {
    state.inner.config.cookie_secure
        || headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("https"))
}

pub(crate) fn attach_session_cookies(
    response: &mut Response,
    state: &AppState,
    headers: &HeaderMap,
    token: &str,
) {
    let secure = secure_cookies(state, headers);
    add_set_cookie(response, session_cookie(token, secure));
    add_set_cookie(response, admin_mode_cookie(true, secure));
}

async fn first_run(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "first_run": state.inner.onboarding_required.load(Ordering::Relaxed) }))
}

async fn perform_onboarding(
    state: &AppState,
    payload: &OnboardingRequest,
) -> AppResult<crate::models::User> {
    if !state.inner.onboarding_required.load(Ordering::Relaxed) {
        return Err(AppError::Conflict(
            "Setup has already been completed".into(),
        ));
    }
    if let Some(expected) = state.inner.setup_token.as_deref() {
        if payload.setup_token.as_deref() != Some(expected) {
            return Err(AppError::Unauthorized);
        }
    }
    let username = payload.admin_username.trim();
    if username.is_empty() || username.len() > 50 {
        return Err(AppError::BadRequest(
            "Username must be between 1 and 50 characters".into(),
        ));
    }
    if payload.admin_password.len() < 8 || payload.admin_password.len() > 128 {
        return Err(AppError::BadRequest(
            "Password must be between 8 and 128 characters".into(),
        ));
    }
    let app_name = payload.app_name.trim();
    if app_name.is_empty() || app_name.len() > 100 {
        return Err(AppError::BadRequest("Application name is required".into()));
    }
    let pool = state.pool()?;
    let password_hash = tokio::task::spawn_blocking({
        let password = payload.admin_password.clone();
        move || hash_password(&password)
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))??;
    let mut settings = state.inner.settings.read().await.clone();
    settings.app_name = app_name.to_owned();
    // Personal galleries hold sensitive media: require login once setup has
    // completed. An operator can opt back into public reads in Settings.
    settings.require_auth = true;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(79421001)")
        .execute(&mut *tx)
        .await?;
    let already_onboarded = sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM users)")
        .fetch_one(&mut *tx)
        .await?;
    if already_onboarded {
        return Err(AppError::Conflict(
            "Setup has already been completed".into(),
        ));
    }
    let user = sqlx::query_as::<_, crate::models::User>(
        "INSERT INTO users (username, password_hash) VALUES ($1, $2) RETURNING id, username, password_hash, token_version",
    )
    .bind(username)
    .bind(&password_hash)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO app_settings (id, data, updated_at) VALUES (1, $1, now()) \
         ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data, updated_at = now()",
    )
    .bind(serde_json::to_value(&settings)?)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    *state.inner.settings.write().await = settings;
    let _ = state.inner.onboarding_required.compare_exchange(
        true,
        false,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    Ok(user)
}

fn onboarding_response(
    state: &AppState,
    headers: &HeaderMap,
    user: &crate::models::User,
    body: serde_json::Value,
) -> AppResult<Response> {
    let token = create_token(state, &user.username, user.token_version)?;
    let mut response = (StatusCode::OK, Json(body)).into_response();
    add_set_cookie(
        &mut response,
        session_cookie(&token, secure_cookies(state, headers)),
    );
    add_set_cookie(
        &mut response,
        admin_mode_cookie(true, secure_cookies(state, headers)),
    );
    Ok(response)
}

async fn onboarding(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<OnboardingRequest>,
) -> AppResult<Response> {
    let user = perform_onboarding(&state, &payload).await?;
    onboarding_response(
        &state,
        &headers,
        &user,
        json!({ "message_key": "notifications.admin.onboarding_completed" }),
    )
}

async fn onboarding_import(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> AppResult<Response> {
    let mut data = None;
    let mut file = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::BadRequest(format!("Invalid onboarding upload: {error}")))?
    {
        match field.name() {
            Some("data") => {
                data = Some(field.text().await.map_err(|error| {
                    AppError::BadRequest(format!("Invalid onboarding data: {error}"))
                })?);
            }
            Some("file") => {
                file = Some(field.bytes().await.map_err(|error| {
                    AppError::BadRequest(format!("Could not read backup file: {error}"))
                })?);
            }
            _ => {}
        }
    }
    let data = data.ok_or_else(|| AppError::BadRequest("Missing onboarding data field".into()))?;
    let file = file.ok_or_else(|| AppError::BadRequest("Missing backup file field".into()))?;
    let payload: OnboardingRequest = serde_json::from_str(&data)
        .map_err(|error| AppError::BadRequest(format!("Invalid onboarding data: {error}")))?;
    let user = perform_onboarding(&state, &payload).await?;
    let imported = crate::routes::compat::import_full_backup(&state, &file).await?;
    let stats = imported.get("stats").cloned().unwrap_or(Value::Null);
    onboarding_response(
        &state,
        &headers,
        &user,
        json!({
            "message_key": "notifications.admin.onboarding_completed",
            "stats": stats
        }),
    )
}

fn dummy_password_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        hash_password("not-a-real-login-password")
            .unwrap_or_else(|_| "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$c29tZWhhc2g".into())
    })
}

async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<LoginRequest>,
) -> AppResult<Response> {
    let ip = crate::login_limiter::client_ip(Some(&peer), &headers);
    crate::login_limiter::try_attempt(&ip)?;
    let pool = state.pool()?;
    let user = db::find_user_by_username(pool, payload.username.trim()).await?;
    // Always run an Argon2 verification so unknown usernames are not
    // distinguishable by timing.
    let encoded: String = match &user {
        Some(user) => user.password_hash.clone(),
        None => dummy_password_hash().to_owned(),
    };
    let password = payload.password.clone();
    let valid = {
        let password = password.clone();
        match tokio::task::spawn_blocking(move || verify_password(&password, &encoded)).await {
            Ok(valid) => valid,
            Err(error) => {
                crate::login_limiter::attempt_failed(&ip);
                return Err(AppError::Internal(error.to_string()));
            }
        }
    };
    let Some(user) = user.filter(|_| valid) else {
        crate::login_limiter::attempt_failed(&ip);
        return Err(AppError::Unauthorized);
    };
    crate::login_limiter::clear(&ip);
    if crate::auth::is_legacy_password_hash(&user.password_hash) {
        let upgrade = tokio::task::spawn_blocking(move || hash_password(&password)).await;
        if let Ok(Ok(new_hash)) = upgrade {
            let _ = sqlx::query("UPDATE users SET password_hash = $1 WHERE id = $2")
                .bind(new_hash)
                .bind(user.id)
                .execute(pool)
                .await;
        }
    }
    let token = create_token(&state, &user.username, user.token_version)?;
    let mut response = (
        StatusCode::OK,
        Json(TokenResponse {
            access_token: token.clone(),
            token_type: "bearer".into(),
        }),
    )
        .into_response();
    add_set_cookie(
        &mut response,
        session_cookie(&token, secure_cookies(&state, &headers)),
    );
    add_set_cookie(
        &mut response,
        admin_mode_cookie(true, secure_cookies(&state, &headers)),
    );
    Ok(response)
}

async fn logout(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    // Bump token_version so a copied JWT cannot outlive logout. This signs out
    // all JWT browser sessions for the account; API keys remain independent.
    if let Ok(Some(user)) = crate::auth::authenticate(&state, &headers, &uri)
        .await
        .map(|auth| auth.user)
    {
        if let Some(pool) = state.inner.pool.as_ref() {
            let _ = sqlx::query("UPDATE users SET token_version = token_version + 1 WHERE id = $1")
                .bind(user.id)
                .execute(pool)
                .await;
        }
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    for cookie in clear_session_cookies(secure_cookies(&state, &headers)) {
        add_set_cookie(&mut response, cookie);
    }
    response
}

async fn logout_everywhere(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<serde_json::Value>> {
    let user = require_admin(&state, &headers, &uri).await?;
    sqlx::query("UPDATE users SET token_version = token_version + 1 WHERE id = $1")
        .bind(user.id)
        .execute(state.pool()?)
        .await?;
    Ok(Json(json!({ "success": true })))
}

#[derive(Debug, Deserialize)]
struct ToggleQuery {
    enabled: bool,
}

async fn toggle_admin_mode(
    State(state): State<AppState>,
    Query(query): Query<ToggleQuery>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    let auth = crate::auth::authenticate(&state, &headers, &uri).await?;
    if auth.user.is_none() {
        return Err(AppError::Unauthorized);
    }
    let cookie = admin_mode_cookie(query.enabled, secure_cookies(&state, &headers));
    Ok((
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "admin_mode": query.enabled })),
    )
        .into_response())
}

async fn get_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<serde_json::Value>> {
    let auth = crate::auth::authenticate(&state, &headers, &uri).await?;
    if auth.user.is_none() {
        return Err(AppError::Unauthorized);
    }
    if auth.permission != "admin" {
        return Err(AppError::Forbidden);
    }
    Ok(Json(serde_json::to_value(
        state.inner.settings.read().await.clone(),
    )?))
}

async fn update_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(update): Json<SettingsUpdate>,
) -> AppResult<Json<serde_json::Value>> {
    require_admin(&state, &headers, &uri).await?;
    let background_updated = update.extra.contains_key("custom_background");
    let mut settings = state.inner.settings.write().await.clone();
    update.apply(&mut settings);
    crate::custom_background::finalize_settings_update(
        &state.inner.config.data_dir,
        &mut settings,
        background_updated,
    )?;
    if !matches!(settings.default_order.as_str(), "asc" | "desc") {
        return Err(AppError::BadRequest(
            "default_order must be asc or desc".into(),
        ));
    }
    if !matches!(
        settings.sidebar_filter_mode.as_str(),
        "rating" | "custom" | "both" | "off"
    ) {
        return Err(AppError::BadRequest("Invalid sidebar filter mode".into()));
    }
    if !matches!(settings.language.as_str(), "en" | "ru" | "sv" | "zh-cn") {
        return Err(AppError::BadRequest("Invalid language".into()));
    }
    if settings.theme.is_empty()
        || settings.theme.len() > 64
        || !settings
            .theme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(AppError::BadRequest("Invalid theme".into()));
    }
    db::save_settings(state.pool()?, &settings).await?;
    *state.inner.settings.write().await = settings.clone();
    Ok(Json(serde_json::to_value(settings)?))
}

async fn list_api_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<serde_json::Value>> {
    let user = require_admin(&state, &headers, &uri).await?;
    let rows = sqlx::query_as::<_, (i64, String, Option<String>, String, chrono::DateTime<chrono::Utc>, Option<chrono::DateTime<chrono::Utc>>, bool)>(
        "SELECT id, key_prefix, name, permission, created_at, last_used_at, is_active FROM api_keys WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(user.id)
    .fetch_all(state.pool()?)
    .await?;
    let items = rows
        .into_iter()
        .map(
            |(id, key_prefix, name, permission, created_at, last_used_at, is_active)| {
                json!({
                    "id": id, "key_prefix": key_prefix, "name": name, "permission": permission,
                    "created_at": created_at, "last_used_at": last_used_at, "is_active": is_active
                })
            },
        )
        .collect::<Vec<_>>();
    Ok(Json(json!(items)))
}

#[derive(Debug, Deserialize)]
struct ApiKeyCreate {
    name: Option<String>,
    permission: Option<String>,
}

async fn create_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<ApiKeyCreate>,
) -> AppResult<Json<serde_json::Value>> {
    let user = require_admin(&state, &headers, &uri).await?;
    let permission = payload.permission.unwrap_or_else(|| "read".into());
    if !matches!(permission.as_str(), "read" | "write" | "admin") {
        return Err(AppError::BadRequest("Invalid API key permission".into()));
    }
    let (key, hash, prefix) = generate_api_key();
    let row = sqlx::query_as::<_, (i64, chrono::DateTime<chrono::Utc>)>(
        "INSERT INTO api_keys (key_hash, key_prefix, name, user_id, permission) VALUES ($1, $2, $3, $4, $5) RETURNING id, created_at",
    )
    .bind(hash)
    .bind(&prefix)
    .bind(payload.name)
    .bind(user.id)
    .bind(&permission)
    .fetch_one(state.pool()?)
    .await?;
    Ok(Json(json!({
        "id": row.0, "key": key, "key_prefix": prefix, "permission": permission, "created_at": row.1
    })))
}

async fn delete_api_key(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<StatusCode> {
    let user = require_admin(&state, &headers, &uri).await?;
    sqlx::query("DELETE FROM api_keys WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user.id)
        .execute(state.pool()?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn add_set_cookie(response: &mut Response, cookie: String) {
    response
        .headers_mut()
        .append("set-cookie", cookie.parse().unwrap());
}
