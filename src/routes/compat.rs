//! Compatibility responses for upstream endpoints the Rust port does not fully
//! implement yet. Returning correctly shaped, side-effect-free responses keeps
//! admin buttons from failing with 404 while the real features are ported.

use crate::auth::{hash_password, require_admin_or_demo};
use crate::error::{AppError, AppResult};
use crate::job_registry::JobHandle;
use crate::state::AppState;
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{FromRequest, Multipart, State};
use axum::http::{HeaderMap, Request, Uri};
use axum::response::{IntoResponse, Json, Response};
use serde_json::{json, Map, Value};
use sqlx::{Postgres, QueryBuilder};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::io::Read;

const MAX_ZIP_ENTRY_BYTES: usize = 64 * 1024 * 1024;

/// Explicit POST route for bulk metadata reads. Without this, `/media/{id}`
/// matches first and returns 405 for POST.
pub async fn batch_metadata_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<Value>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(batch_metadata(&state, &payload).await?))
}

async fn batch_metadata(state: &AppState, payload: &Value) -> AppResult<Value> {
    let values = payload["ids"]
        .as_array()
        .or_else(|| payload["items"].as_array())
        .cloned()
        .unwrap_or_default();
    let mut items = Map::new();
    if let Some(pool) = state.inner.pool.as_ref() {
        for value in values {
            let id = value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
                .unwrap_or(0);
            if id <= 0 {
                continue;
            }
            let row = sqlx::query_as::<_, (String, String, Option<String>, Option<String>, String)>(
                "SELECT m.filename, m.rating::text, m.source, m.description, \
                 COALESCE((SELECT json_agg(t.name) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id \
                           WHERE mt.media_id = m.id), '[]')::text \
                 FROM media m WHERE m.id = $1",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?;
            if let Some((filename, rating, source, description, tags_json)) = row {
                let tags = serde_json::from_str::<Value>(&tags_json).unwrap_or_else(|_| json!([]));
                items.insert(
                    id.to_string(),
                    json!({
                        "id": id,
                        "filename": filename,
                        "rating": rating,
                        "source": source,
                        "description": description,
                        "tags": tags,
                    }),
                );
            }
        }
    }
    Ok(json!({ "items": items }))
}

pub async fn fallback(State(state): State<AppState>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let mut path = uri.path().to_string();
    if let Some(stripped) = path.strip_prefix("/api") {
        path = stripped.to_string();
    }
    let headers = request.headers().clone();

    let mutating = !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    let privileged = path.starts_with("/admin/")
        || path.starts_with("/booru-config")
        || (mutating
            && (path.starts_with("/tag-implications")
                || path.starts_with("/system/update")
                || matches!(
                    path.as_str(),
                    "/albums/prune"
                        | "/albums/recalculate"
                        | "/media/upload-chunk"
                        | "/media/archive-chunk"
                        | "/media/extract-archive"
                )));
    if privileged {
        if let Err(error) = require_admin_or_demo(&state, &headers, &uri).await {
            return error.into_response();
        }
    }

    if method.as_str() == "POST"
        && matches!(
            path.as_str(),
            "/admin/import-tags-csv" | "/admin/custom-themes/import" | "/admin/import/full"
        )
    {
        return upload_endpoint(State(state), request, &path).await;
    }
    if method.as_str() == "POST"
        && matches!(
            path.as_str(),
            "/media/archive-chunk" | "/media/upload-chunk"
        )
    {
        return chunk_endpoint(State(state), request).await;
    }

    let (_, body) = request.into_parts();
    let payload = to_bytes(body, 64 * 1024 * 1024)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or(Value::Null);

    match handle(&state, method.as_str(), &path, &payload, &headers, &uri).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// Explicit POST route for the bulk AI-tag resolver. Without this, the
/// `/tags/{id}` route matches first and returns 405 for POST.
pub async fn batch_resolve_combined_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<Value>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    Ok(Json(batch_resolve_combined(&state, &payload).await?))
}

/// Resolve aliases, existing tag names and implication expansions for the
/// bulk AI-tag modal's current + predicted tag sets.
async fn batch_resolve_combined(state: &AppState, payload: &Value) -> AppResult<Value> {
    let items = payload["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return Ok(json!({ "results": {}, "alias_resolutions": {} }));
    }

    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut existing: HashMap<String, String> = HashMap::new();
    if let Some(pool) = state.inner.pool.as_ref() {
        for (alias, target) in sqlx::query_as::<_, (String, String)>(
            "SELECT a.alias_name, t.name FROM tag_aliases a JOIN tags t ON t.id = a.target_tag_id",
        )
        .fetch_all(pool)
        .await?
        {
            let key = alias.trim().to_lowercase();
            aliases.insert(key.clone(), target.clone());
            aliases.insert(key.replace(' ', "_"), target);
        }
        for name in sqlx::query_scalar::<_, String>("SELECT name FROM tags")
            .fetch_all(pool)
            .await?
        {
            let key = name.to_lowercase();
            existing.insert(key.clone(), name.clone());
            existing.insert(key.replace(' ', "_"), name);
        }
    }

    let canonical = |raw: &str| -> Option<String> {
        let clean = raw.trim().replace(' ', "_");
        let key = clean.to_lowercase();
        let raw_key = raw.trim().to_lowercase();
        let target = aliases.get(&key).or_else(|| aliases.get(&raw_key));
        if let Some(target) = target {
            return Some(
                existing
                    .get(&target.to_lowercase().replace(' ', "_"))
                    .cloned()
                    .unwrap_or_else(|| target.clone()),
            );
        }
        if let Some(name) = existing.get(&key).or_else(|| existing.get(&raw_key)) {
            return Some(name.clone());
        }
        // AI predictions can contain tags not yet in the database; pass them
        // through so they can be created when the bulk edit is saved.
        if !clean.is_empty() {
            return Some(clean);
        }
        None
    };

    let mut results = Map::new();
    for item in items {
        let id = item["id"]
            .as_i64()
            .or_else(|| item["id"].as_str().and_then(|value| value.parse().ok()))
            .unwrap_or(0);
        let current = item["current_tags"]
            .as_array()
            .map(|values| values.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        let new = item["new_tags"]
            .as_array()
            .map(|values| values.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();

        let mut seen_current = HashSet::new();
        let mut resolved_current = Vec::new();
        for raw in &current {
            if let Some(name) = canonical(raw) {
                if seen_current.insert(name.to_lowercase()) {
                    resolved_current.push(name);
                }
            }
        }
        let mut seen_new = HashSet::new();
        let mut resolved_new = Vec::new();
        for raw in &new {
            if let Some(name) = canonical(raw) {
                let lower = name.to_lowercase();
                if !seen_current.contains(&lower) && seen_new.insert(lower) {
                    resolved_new.push(name);
                }
            }
        }

        let combined = [resolved_current.clone(), resolved_new.clone()].concat();
        let (implied, raw_implied_by): (Vec<String>, Map<String, Value>) =
            if state.inner.pool.is_some() {
                let known = |name: &str| {
                    let key = name.to_lowercase();
                    existing.contains_key(&key) || existing.contains_key(&key.replace(' ', "_"))
                };
                let expand_all = combined
                    .iter()
                    .filter(|name| known(name))
                    .cloned()
                    .collect::<Vec<_>>();
                let expand_new = resolved_new
                    .iter()
                    .filter(|name| known(name))
                    .cloned()
                    .collect::<Vec<_>>();
                let expanded =
                    crate::tag_implications::expand(state, &expand_all, &expand_new).await?;
                let implied = expanded["implied_tags"]
                    .as_array()
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let by = expanded["implied_by"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                (implied, by)
            } else {
                (Vec::new(), Map::new())
            };
        let mut seen_all = seen_current.clone();
        seen_all.extend(seen_new);
        let mut resolved_implied = Vec::new();
        let mut implied_by = Map::new();
        for name in implied {
            if let Some(canonical_name) = canonical(&name) {
                let lower = canonical_name.to_lowercase();
                if seen_all.insert(lower) {
                    if let Some(groups) = raw_implied_by
                        .get(&name)
                        .or_else(|| raw_implied_by.get(&canonical_name))
                    {
                        implied_by.insert(canonical_name.clone(), groups.clone());
                    }
                    resolved_implied.push(canonical_name);
                }
            }
        }

        let final_tags = [resolved_current.clone(), resolved_new, resolved_implied].concat();
        let initial_lower = current
            .iter()
            .flat_map(|raw| {
                [
                    raw.trim().to_lowercase(),
                    raw.trim().to_lowercase().replace(' ', "_"),
                ]
            })
            .chain(seen_current.iter().cloned())
            .collect::<HashSet<_>>();
        let added_tags = final_tags
            .iter()
            .filter(|name| !initial_lower.contains(&name.to_lowercase()))
            .cloned()
            .collect::<Vec<_>>();

        results.insert(
            id.to_string(),
            json!({
                "current_tags": resolved_current,
                "new_tags": final_tags,
                "added_tags": added_tags,
                "implied_by": implied_by
            }),
        );
    }

    let alias_resolutions = aliases
        .into_iter()
        .map(|(alias, target)| (alias, json!(target)))
        .collect::<Map<String, Value>>();
    Ok(json!({
        "results": results,
        "alias_resolutions": alias_resolutions
    }))
}

/// Connection-test endpoints may only target hosts explicitly configured by
/// the operator (`BLOMBOORU_TEST_HOSTS`), never arbitrary internal addresses.
fn test_host_allowed(host: &str) -> bool {
    std::env::var("BLOMBOORU_TEST_HOSTS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| entry.eq_ignore_ascii_case(host))
}

/// Start a maintenance job in the background and return immediately. The UI
/// polls the job's status endpoint while the spawned task publishes progress.
fn spawn_job<F, Fut>(
    state: &AppState,
    job: &str,
    exclusive_with: &[&str],
    factory: F,
) -> AppResult<Response>
where
    F: FnOnce(JobHandle, AppState) -> Fut + Send + 'static,
    Fut: Future<Output = AppResult<Value>> + Send + 'static,
{
    let handle = crate::job_registry::try_start(job, exclusive_with)
        .ok_or_else(|| AppError::Conflict(format!("Job {job} is already running")))?;
    let job_name = handle.job().to_owned();
    let task_state = state.clone();
    tokio::spawn(async move {
        match factory(handle, task_state).await {
            Ok(result) => crate::job_registry::finish(&job_name, result),
            Err(error) => crate::job_registry::fail(&job_name, &error.detail()),
        }
    });
    Ok(Json(json!({
        "status": "started",
        "job": crate::job_registry::get(job).unwrap_or(json!({}))
    }))
    .into_response())
}

async fn handle(
    state: &AppState,
    method: &str,
    path: &str,
    payload: &Value,
    headers: &HeaderMap,
    uri: &Uri,
) -> AppResult<Response> {
    // ---------- full backup exports ----------
    if method == "GET" {
        match path {
            "/admin/backup/full" => return crate::backup::full_backup_response(state).await,
            "/admin/backup/tags" => return crate::backup::tags_backup_response(state).await,
            "/admin/backup/media" => return crate::backup::media_backup_response(state).await,
            _ => {}
        }
    }

    // ---------- account ----------
    if path == "/admin/update-admin-username" && method == "POST" {
        crate::auth::require_admin_or_demo(state, headers, uri).await?;
        let username = payload["new_username"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_owned();
        if username.is_empty() || username.len() > 50 {
            return Err(AppError::BadRequest(
                "Username must be between 1 and 50 characters".into(),
            ));
        }
        if let Some(pool) = state.inner.pool.as_ref() {
            let auth = crate::auth::authenticate(state, headers, uri).await?;
            if let Some(user) = auth.user {
                let updated = sqlx::query("UPDATE users SET username = $1 WHERE id = $2")
                    .bind(&username)
                    .bind(user.id)
                    .execute(pool)
                    .await;
                if let Err(error) = updated {
                    if matches!(&error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
                    {
                        return Err(AppError::Conflict("That username is already in use".into()));
                    }
                    return Err(error.into());
                }
                let mut response = Json(json!({ "new_username": username })).into_response();
                if crate::auth::cookie_value(headers, "admin_token").is_some() {
                    let token = crate::auth::create_token(state, &username, user.token_version)?;
                    super::auth::attach_session_cookies(&mut response, state, headers, &token);
                }
                return Ok(response);
            }
        }
        return Ok(Json(json!({ "new_username": username })).into_response());
    }
    if path == "/admin/update-admin-password" && method == "POST" {
        crate::auth::require_admin_or_demo(state, headers, uri).await?;
        let password = payload["new_password"].as_str().unwrap_or("");
        if password.len() < 8 || password.len() > 128 {
            return Err(AppError::BadRequest(
                "Password must be between 8 and 128 characters".into(),
            ));
        }
        if let Some(pool) = state.inner.pool.as_ref() {
            let auth = crate::auth::authenticate(state, headers, uri).await?;
            if let Some(user) = auth.user {
                let hash = tokio::task::spawn_blocking({
                    let password = password.to_owned();
                    move || hash_password(&password)
                })
                .await
                .map_err(|error| AppError::Internal(error.to_string()))??;
                sqlx::query(
                    "UPDATE users SET password_hash = $1, token_version = token_version + 1 WHERE id = $2",
                )
                .bind(hash)
                .bind(user.id)
                .execute(pool)
                .await?;
                let mut response = Json(json!({ "success": true })).into_response();
                // The version bump invalidates every JWT, so re-issue this
                // browser's cookie instead of logging the admin out.
                if crate::auth::cookie_value(headers, "admin_token").is_some() {
                    let token =
                        crate::auth::create_token(state, &user.username, user.token_version + 1)?;
                    super::auth::attach_session_cookies(&mut response, state, headers, &token);
                }
                return Ok(response);
            }
        }
        return Ok(Json(json!({ "success": true })).into_response());
    }

    // ---------- simple stats ----------
    if path == "/admin/media-stats" && method == "GET" {
        let (total, images, gifs, videos) = if let Some(pool) = state.inner.pool.as_ref() {
            (
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media")
                    .fetch_one(pool)
                    .await
                    .unwrap_or(0),
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM media WHERE file_type = 'image'",
                )
                .fetch_one(pool)
                .await
                .unwrap_or(0),
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media WHERE file_type = 'gif'")
                    .fetch_one(pool)
                    .await
                    .unwrap_or(0),
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM media WHERE file_type = 'video'",
                )
                .fetch_one(pool)
                .await
                .unwrap_or(0),
            )
        } else {
            (0, 0, 0, 0)
        };
        return Ok(Json(json!({
            "total_media": total, "total_images": images, "total_gifs": gifs, "total_videos": videos
        }))
        .into_response());
    }
    if path == "/admin/tag-stats" && method == "GET" {
        let (tags, aliases, implications) = if let Some(pool) = state.inner.pool.as_ref() {
            (
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tags")
                    .fetch_one(pool)
                    .await
                    .unwrap_or(0),
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tag_aliases")
                    .fetch_one(pool)
                    .await
                    .unwrap_or(0),
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tag_implications")
                    .fetch_one(pool)
                    .await
                    .unwrap_or(0),
            )
        } else {
            (0, 0, 0)
        };
        return Ok(Json(json!({
            "total_tags": tags, "total_aliases": aliases, "total_implications": implications
        }))
        .into_response());
    }

    // ---------- keybindings ----------
    if path == "/admin/keybindings" && method == "GET" {
        return Ok(Json(json!({
            "actions": crate::keybindings::actions(),
            "bindings": crate::keybindings::merged(state).await
        }))
        .into_response());
    }
    if path == "/admin/keybindings" && method == "PUT" {
        let bindings = crate::keybindings::validate_update(payload)?;
        set_extra(state, "keybindings", json!({ "bindings": bindings })).await?;
        return Ok(Json(json!({ "bindings": bindings })).into_response());
    }
    if path == "/admin/keybindings/reset" && method == "POST" {
        let mut bindings = crate::keybindings::merged(state).await;
        if let Some(action_id) = payload["action_id"].as_str() {
            bindings.remove(action_id);
        } else {
            bindings = serde_json::Map::new();
        }
        set_extra(state, "keybindings", json!({ "bindings": bindings })).await?;
        return Ok(
            Json(json!({ "bindings": crate::keybindings::merged(state).await })).into_response(),
        );
    }

    // ---------- booru config ----------
    if path == "/booru-config/" && method == "GET" {
        require_admin_or_demo(state, headers, uri).await?;
        let mut configs = state
            .inner
            .settings
            .read()
            .await
            .extra
            .get("booru_configs")
            .cloned()
            .unwrap_or(json!([]));
        if let Some(array) = configs.as_array_mut() {
            for item in array {
                if let Some(object) = item.as_object_mut() {
                    let stored_key = object
                        .remove("api_key")
                        .and_then(|value| value.as_str().map(str::to_owned));
                    let has_key = stored_key.is_some_and(|key| !key.is_empty())
                        || object
                            .get("has_api_key")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                    object.insert("has_api_key".into(), json!(has_key));
                }
            }
        }
        return Ok(Json(configs).into_response());
    }
    if path == "/booru-config/" && method == "POST" {
        require_admin_or_demo(state, headers, uri).await?;
        let mut configs = state
            .inner
            .settings
            .read()
            .await
            .extra
            .get("booru_configs")
            .cloned()
            .unwrap_or(json!([]));
        let domain = payload["domain"].as_str().unwrap_or("").trim();
        if domain.is_empty() {
            return Err(AppError::BadRequest("Domain is required".into()));
        }
        let username = payload["username"].as_str().unwrap_or("").trim();
        let api_key = payload["api_key"].as_str().unwrap_or("").trim();
        let entry = json!({
            "domain": domain,
            "username": username,
            "api_key": if api_key.is_empty() { Value::Null } else { json!(api_key) },
            "has_api_key": !api_key.is_empty()
        });
        if let Some(array) = configs.as_array_mut() {
            array.retain(|item| item["domain"].as_str() != Some(domain));
            array.push(entry);
        }
        set_extra(state, "booru_configs", configs).await?;
        return Ok(Json(json!({ "success": true })).into_response());
    }
    if let Some(domain) = path.strip_prefix("/booru-config/") {
        if method == "DELETE" {
            require_admin_or_demo(state, headers, uri).await?;
            let mut configs = state
                .inner
                .settings
                .read()
                .await
                .extra
                .get("booru_configs")
                .cloned()
                .unwrap_or(json!([]));
            if let Some(array) = configs.as_array_mut() {
                array.retain(|item| item["domain"].as_str() != Some(domain));
            }
            set_extra(state, "booru_configs", configs).await?;
            return Ok(Json(json!({ "success": true })).into_response());
        }
    }
    if path == "/booru-config/test-proxy" && method == "POST" {
        require_admin_or_demo(state, headers, uri).await?;
        let url = payload["proxy_url"].as_str().unwrap_or("").trim();
        if url.is_empty() {
            return Ok(Json(json!({
                "success": false, "origin_ip": "", "error": "Proxy URL is required"
            }))
            .into_response());
        }
        let outcome = match crate::safe_fetch::fetch(url, 1024 * 1024).await {
            Ok(fetched) if fetched.status.is_success() => {
                json!({ "success": true, "origin_ip": "", "error": Value::Null })
            }
            Ok(fetched) => json!({
                "success": false, "origin_ip": "",
                "error": format!("Proxy returned HTTP {}", fetched.status.as_u16())
            }),
            Err(error) => {
                json!({ "success": false, "origin_ip": "", "error": error.detail() })
            }
        };
        return Ok(Json(outcome).into_response());
    }

    // ---------- near duplicates ----------
    if path == "/admin/near-duplicates" && method == "GET" {
        let settings = state.inner.settings.read().await.clone();
        let enabled = settings
            .extra
            .get("near_duplicates")
            .and_then(|value| value.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_distance = settings
            .extra
            .get("near_duplicates")
            .and_then(|value| value.get("max_distance"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let backfill = crate::job_registry::get("near_duplicate_backfill").unwrap_or_else(|| {
            json!({ "running": false, "total": 0, "current": 0,
                "processed": 0, "hashed": 0, "failed": 0, "error": Value::Null })
        });
        return Ok(Json(json!({
            "enabled": enabled,
            "max_distance": max_distance,
            "backfill": backfill
        }))
        .into_response());
    }
    if path == "/admin/near-duplicates" && method == "PUT" {
        let max_distance = payload["max_distance"].as_i64().unwrap_or(0);
        let extra = json!({ "enabled": payload["enabled"].as_bool().unwrap_or(false), "max_distance": max_distance });
        set_extra(state, "near_duplicates", extra).await?;
        return Ok(Json(json!({ "max_distance": max_distance })).into_response());
    }

    // ---------- maintenance start endpoints ----------
    if method == "POST" {
        let started = match path {
            "/admin/simulate-apply-aliases" => Some(spawn_job(
                state,
                "apply_aliases",
                &[],
                |handle, state| async move {
                    crate::tag_implications::simulate_apply_aliases(&state, Some(&handle)).await
                },
            )),
            "/admin/simulate-apply-tag-ratings" => Some(spawn_job(
                state,
                "apply_tag_ratings",
                &[],
                |handle, state| async move {
                    crate::tag_implications::simulate_apply_tag_ratings(&state, Some(&handle)).await
                },
            )),
            "/tag-implications/simulate-apply-all" => Some(spawn_job(
                state,
                "apply_implications",
                &[],
                |handle, state| async move {
                    crate::tag_implications::simulate_apply_all(&state, Some(&handle)).await
                },
            )),
            "/tag-implications/backfill-implied-tags" => Some(spawn_job(
                state,
                "backfill_implied_tags",
                &[],
                |handle, state| async move {
                    crate::tag_implications::backfill(&state, Some(&handle)).await
                },
            )),
            _ => None,
        };
        if let Some(response) = started {
            return response;
        }
        if path == "/admin/cleanup-aliased-tags" {
            return Ok(
                Json(crate::tag_implications::cleanup_aliased_tags(state).await?).into_response(),
            );
        }
        let started = match path {
            "/admin/near-duplicates/backfill" => Some(spawn_job(
                state,
                "near_duplicate_backfill",
                &[],
                |handle, state| async move {
                    crate::maintenance::backfill_phashes(&state, Some(&handle)).await
                },
            )),
            "/admin/remove-missing-media" => Some(spawn_job(
                state,
                "remove_missing_media",
                &[],
                |handle, state| async move {
                    crate::maintenance::remove_missing(&state, Some(&handle)).await
                },
            )),
            "/admin/transcode-media" => Some(spawn_job(
                state,
                "transcode_media",
                &[],
                |handle, state| async move {
                    crate::maintenance::transcode(&state, Some(&handle)).await
                },
            )),
            "/albums/prune" => Some(spawn_job(
                state,
                "prune_albums",
                &[],
                |handle, state| async move {
                    crate::maintenance::prune_albums(&state, Some(&handle)).await
                },
            )),
            "/albums/recalculate" => Some(spawn_job(
                state,
                "recalculate_album_metrics",
                &[],
                |handle, state| async move {
                    crate::maintenance::recalculate_albums(&state, Some(&handle)).await
                },
            )),
            "/admin/generate-missing-thumbnails" => Some(spawn_job(
                state,
                "generate_missing_thumbnails",
                &["regenerate_all_thumbnails", "preview_cache"],
                |handle, state| async move {
                    crate::maintenance::thumbnails(&state, false, Some(&handle)).await
                },
            )),
            "/admin/regenerate-all-thumbnails" => Some(spawn_job(
                state,
                "regenerate_all_thumbnails",
                &["generate_missing_thumbnails", "preview_cache"],
                |handle, state| async move {
                    crate::maintenance::thumbnails(&state, true, Some(&handle)).await
                },
            )),
            "/admin/build-preview-cache" => Some(spawn_job(
                state,
                "preview_cache",
                &["regenerate_all_thumbnails", "generate_missing_thumbnails"],
                |handle, state| async move {
                    crate::maintenance::preview_cache(&state, Some(&handle)).await
                },
            )),
            "/admin/relink-media" => Some(spawn_job(
                state,
                "relink_media",
                &[],
                |handle, state| async move { crate::maintenance::relink(&state, Some(&handle)).await },
            )),
            _ => None,
        };
        if let Some(response) = started {
            return response;
        }
    }

    // ---------- maintenance status ----------
    if path == "/admin/transcode-media/status" && method == "GET" {
        let mut status = crate::job_registry::get("transcode_media").unwrap_or_else(|| {
            json!({
                "running": false, "total": 0, "current": 0, "transcoded": 0,
                "skipped": 0, "already_transcoded": 0, "failed": 0, "error": Value::Null
            })
        });
        let last_result = status
            .get("result")
            .filter(|result| result.is_object())
            .cloned()
            .unwrap_or_else(
                || json!({ "transcoded": 0, "skipped": 0, "already_transcoded": 0, "failed": 0 }),
            );
        if let Some(object) = status.as_object_mut() {
            object.insert("last_result".into(), last_result);
        }
        return Ok(Json(status).into_response());
    }
    if let Some(job) = path.strip_prefix("/admin/maintenance/status/") {
        if method == "GET" {
            let status = crate::job_registry::get(job).unwrap_or_else(|| {
                json!({
                    "running": false,
                    "result": match job {
                        "generate_missing_thumbnails" => json!({ "orphans_deleted": 0, "generated": 0, "skipped": 0, "failed": 0 }),
                        "regenerate_all_thumbnails" => json!({ "deleted": 0, "generated": 0, "failed": 0 }),
                        "preview_cache" => json!({ "generated": 0, "skipped": 0, "failed": 0 }),
                        "relink_media" => json!({ "relinked": 0, "unresolved": 0 }),
                        "remove_missing_media" => json!({ "removed": 0, "kept": 0, "failed": 0, "total": 0 }),
                        "prune_albums" => json!({ "count": 0 }),
                        _ => json!({})
                    }
                })
            });
            return Ok(Json(status).into_response());
        }
    }

    // ---------- tag management ----------
    if path == "/admin/bulk-create-tags" && method == "POST" {
        let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
        let mut created = 0usize;
        let mut skipped = 0usize;
        let mut errors = Vec::new();
        if let Some(tags) = payload["tags"].as_array() {
            for tag in tags {
                let name = tag["name"].as_str().unwrap_or("").trim().to_lowercase();
                if name.is_empty() {
                    skipped += 1;
                    continue;
                }
                let category = match crate::media::normalize_category(
                    tag["category"].as_str().unwrap_or("general"),
                ) {
                    Ok(category) => category,
                    Err(error) => {
                        errors.push(format!("{name}: {error}"));
                        skipped += 1;
                        continue;
                    }
                };
                match sqlx::query(
                    "INSERT INTO tags (name, category) VALUES ($1, $2::tag_category_enum) \
                     ON CONFLICT (name) DO NOTHING",
                )
                .bind(&name)
                .bind(category)
                .execute(pool)
                .await
                {
                    Ok(result) => {
                        if result.rows_affected() == 0 {
                            skipped += 1
                        } else {
                            created += 1
                        }
                    }
                    Err(error) => errors.push(format!("{name}: {error}")),
                }
            }
        }
        return Ok(
            Json(json!({ "created": created, "skipped": skipped, "errors": errors }))
                .into_response(),
        );
    }
    if path == "/admin/clear-tags" && method == "DELETE" {
        let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
        let result = sqlx::query(
            "DELETE FROM tags WHERE NOT EXISTS (SELECT 1 FROM media_tags mt WHERE mt.tag_id = tags.id)",
        )
        .execute(pool)
        .await?;
        return Ok(
            Json(json!({ "success": true, "deleted_count": result.rows_affected() }))
                .into_response(),
        );
    }
    // ---------- admin tag management ----------
    if path == "/admin/tags/bulk-category" && method == "POST" {
        let ids = payload["tag_ids"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_i64).collect::<Vec<_>>())
            .unwrap_or_default();
        let category =
            crate::media::normalize_category(payload["category"].as_str().unwrap_or("general"))?;
        let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
        let mut query = QueryBuilder::<Postgres>::new("UPDATE tags SET category = ");
        query
            .push_bind(category)
            .push("::tag_category_enum WHERE id = ANY(");
        query
            .push_bind(ids)
            .push(") AND category IS DISTINCT FROM ");
        query.push_bind(category).push("::tag_category_enum");
        let result = query.build().execute(pool).await?;
        return Ok(Json(json!({ "updated": result.rows_affected() })).into_response());
    }
    if path == "/admin/tags/bulk-rating" && method == "POST" {
        let ids = payload["tag_ids"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_i64).collect::<Vec<_>>())
            .unwrap_or_default();
        let rating = match payload["rating"].as_str().unwrap_or("none") {
            "none" => None,
            other => Some(crate::media::normalize_rating(other)?),
        };
        let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
        let mut query = QueryBuilder::<Postgres>::new("UPDATE tags SET rating = ");
        query
            .push_bind(rating)
            .push("::rating_enum WHERE id = ANY(");
        query
            .push_bind(ids)
            .push(") AND rating::text IS DISTINCT FROM ");
        query.push_bind(rating);
        let result = query.build().execute(pool).await?;
        return Ok(Json(json!({ "updated": result.rows_affected() })).into_response());
    }

    if let Some(id_text) = path.strip_prefix("/admin/tags/") {
        if let Ok(id) = id_text.parse::<i64>() {
            if method == "GET" {
                let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
                let row = sqlx::query_as::<_, (String, String, Option<String>, i32)>(
                    "SELECT name, category::text, rating::text, post_count FROM tags WHERE id = $1",
                )
                .bind(id)
                .fetch_optional(pool)
                .await?
                .ok_or(AppError::NotFound)?;
                let aliases = sqlx::query_scalar::<_, String>(
                    "SELECT alias_name FROM tag_aliases WHERE target_tag_id = $1 ORDER BY alias_name",
                )
                .bind(id)
                .fetch_all(pool)
                .await?;
                return Ok(Json(json!({
                    "id": id,
                    "name": row.0,
                    "category": row.1,
                    "rating": row.2.unwrap_or_else(|| "none".into()),
                    "post_count": row.3,
                    "aliases": aliases
                }))
                .into_response());
            }
            if method == "PUT" || method == "PATCH" {
                let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
                let name = payload["name"].as_str().unwrap_or("").to_lowercase();
                let category = crate::media::normalize_category(
                    payload["category"].as_str().unwrap_or("general"),
                )?;
                let rating = match payload["rating"].as_str().unwrap_or("none") {
                    "none" => None,
                    other => Some(crate::media::normalize_rating(other)?),
                };
                if name.is_empty() {
                    return Err(AppError::BadRequest("Tag name is required".into()));
                }
                sqlx::query(
                    "UPDATE tags SET name = $1, category = $2::tag_category_enum, \
                     rating = $3::rating_enum WHERE id = $4",
                )
                .bind(&name)
                .bind(category)
                .bind(rating)
                .bind(id)
                .execute(pool)
                .await?;
                sqlx::query("DELETE FROM tag_aliases WHERE target_tag_id = $1")
                    .bind(id)
                    .execute(pool)
                    .await?;
                if let Some(aliases) = payload["aliases"].as_array() {
                    for alias in aliases.iter().filter_map(Value::as_str) {
                        let alias = alias.trim().to_lowercase();
                        if alias.is_empty() || alias == name {
                            continue;
                        }
                        sqlx::query(
                            "INSERT INTO tag_aliases (alias_name, target_tag_id) VALUES ($1, $2) \
                             ON CONFLICT (alias_name) DO NOTHING",
                        )
                        .bind(alias)
                        .bind(id)
                        .execute(pool)
                        .await?;
                    }
                }
                return Ok(Json(json!({ "success": true })).into_response());
            }
            if method == "DELETE" {
                let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
                sqlx::query("DELETE FROM tags WHERE id = $1")
                    .bind(id)
                    .execute(pool)
                    .await?;
                return Ok(Json(json!({ "success": true })).into_response());
            }
        }
        if let Some(target) = id_text.strip_suffix("/merge-into") {
            if method == "POST" && target.parse::<i64>().is_ok() {
                let source = target.parse::<i64>().unwrap();
                let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
                let target_name = payload["target_tag_name"].as_str().unwrap_or("");
                let target_id = sqlx::query_scalar::<_, i64>(
                    "SELECT id FROM tags WHERE lower(name) = lower($1)",
                )
                .bind(target_name)
                .fetch_optional(pool)
                .await?
                .ok_or(AppError::NotFound)?;
                sqlx::query(
                    "INSERT INTO media_tags (media_id, tag_id) \
                     SELECT media_id, $1 FROM media_tags WHERE tag_id = $2 ON CONFLICT DO NOTHING",
                )
                .bind(target_id)
                .bind(source)
                .execute(pool)
                .await?;
                sqlx::query(
                    "UPDATE tag_aliases SET target_tag_id = $1 WHERE target_tag_id = $2 \
                     AND alias_name NOT IN (SELECT alias_name FROM tag_aliases WHERE target_tag_id = $1)",
                )
                .bind(target_id)
                .bind(source)
                .execute(pool)
                .await?;
                sqlx::query("DELETE FROM tag_aliases WHERE target_tag_id = $1")
                    .bind(source)
                    .execute(pool)
                    .await?;
                sqlx::query("DELETE FROM media_tags WHERE tag_id = $1")
                    .bind(source)
                    .execute(pool)
                    .await?;
                sqlx::query("DELETE FROM tags WHERE id = $1")
                    .bind(source)
                    .execute(pool)
                    .await?;
                return Ok(Json(json!({ "success": true })).into_response());
            }
        }
    }

    if path == "/tag-implications/" && method == "GET" {
        let search = query_value(uri, "search");
        let tag = query_value(uri, "tag");
        let limit = query_value(uri, "limit")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(50)
            .clamp(1, 500);
        let offset = query_value(uri, "offset")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        let (items, total) =
            crate::tag_implications::list(state, search.as_deref(), tag.as_deref(), limit, offset)
                .await?;
        let mut response = Json(json!(items)).into_response();
        response.headers_mut().insert(
            "x-total-count",
            total
                .to_string()
                .parse()
                .map_err(|_| AppError::Internal("Invalid count".into()))?,
        );
        return Ok(response);
    }
    if path == "/tag-implications/" && method == "POST" {
        let item = crate::tag_implications::create(state, payload).await?;
        return Ok((axum::http::StatusCode::CREATED, Json(item)).into_response());
    }
    if let Some(id) = path.strip_prefix("/tag-implications/") {
        if let Ok(id) = id.parse::<i64>() {
            if method == "PUT" {
                return Ok(
                    Json(crate::tag_implications::update(state, id, payload).await?)
                        .into_response(),
                );
            }
            if method == "DELETE" {
                crate::tag_implications::delete(state, id).await?;
                return Ok(Json(json!({ "status": "success" })).into_response());
            }
        }
    }
    if path == "/tag-implications/expand" && method == "POST" {
        let tags = payload["tags"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let new_tags = payload["new_tags"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        return Ok(
            Json(crate::tag_implications::expand(state, &tags, &new_tags).await?).into_response(),
        );
    }

    // ---------- shared tag / redis / db tests ----------
    if path == "/admin/shared-tags/status" && method == "GET" {
        let settings = state.inner.settings.read().await.clone();
        let config = settings
            .extra
            .get("shared_tags")
            .cloned()
            .unwrap_or(json!({}));
        let enabled = config["enabled"].as_bool().unwrap_or(false);
        let mut result = json!({
            "enabled": enabled, "connected": false, "shared_tags": 0,
            "shared_aliases": 0, "error": Value::Null
        });
        if enabled {
            match shared_pool(&config).await {
                Ok(pool) => {
                    let tags = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM shared_tags")
                        .fetch_one(&pool)
                        .await
                        .unwrap_or(0);
                    let aliases =
                        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM shared_tag_aliases")
                            .fetch_one(&pool)
                            .await
                            .unwrap_or(0);
                    result["connected"] = json!(true);
                    result["shared_tags"] = json!(tags);
                    result["shared_aliases"] = json!(aliases);
                }
                Err(error) => result["error"] = json!(error),
            }
        }
        return Ok(Json(result).into_response());
    }
    if path == "/admin/shared-tags/sync" && method == "POST" {
        let settings = state.inner.settings.read().await.clone();
        let config = settings
            .extra
            .get("shared_tags")
            .cloned()
            .unwrap_or(json!({}));
        if !config["enabled"].as_bool().unwrap_or(false) {
            return Ok(Json(json!({
                "success": false, "tags_imported": 0, "aliases_imported": 0,
                "tags_exported": 0, "aliases_exported": 0,
                "errors": ["Shared tag database is not enabled"]
            }))
            .into_response());
        }
        match shared_pool(&config).await {
            Ok(shared) => match sync_shared_tags(state, &shared).await {
                Ok(stats) => return Ok(Json(stats).into_response()),
                Err(error) => {
                    return Ok(Json(json!({
                        "success": false, "tags_imported": 0, "aliases_imported": 0,
                        "tags_exported": 0, "aliases_exported": 0, "errors": [error.detail()]
                    }))
                    .into_response())
                }
            },
            Err(error) => {
                return Ok(Json(json!({
                    "success": false, "tags_imported": 0, "aliases_imported": 0,
                    "tags_exported": 0, "aliases_exported": 0, "errors": [error]
                }))
                .into_response())
            }
        }
    }
    if path == "/admin/test-redis" && method == "POST" {
        let host = payload["host"].as_str().unwrap_or("localhost");
        if !test_host_allowed(host) {
            return Ok(Json(json!({ "success": false, "message": "Host is not permitted for connection tests" })).into_response());
        }
        let port = payload["port"]
            .as_u64()
            .unwrap_or(6379)
            .min(u16::MAX as u64) as u16;
        let (success, message) = tcp_check(host, port).await;
        return Ok(Json(json!({ "success": success, "message": message })).into_response());
    }
    if path == "/admin/test-shared-tag-db" && method == "POST" {
        let host = payload["host"].as_str().unwrap_or("localhost");
        if !test_host_allowed(host) {
            return Ok(Json(json!({ "success": false, "message": "Host is not permitted for connection tests" })).into_response());
        }
        let config = json!({
            "host": payload["host"].as_str().unwrap_or("localhost"),
            "port": payload["port"].as_u64().unwrap_or(5432),
            "name": payload["name"].as_str().unwrap_or("shared_tags"),
            "user": payload["user"].as_str().unwrap_or("postgres"),
            "password": payload["password"].as_str().unwrap_or("")
        });
        let (success, message) = match shared_pool(&config).await {
            Ok(pool) => match sqlx::query_scalar::<_, i64>("SELECT 1")
                .fetch_one(&pool)
                .await
            {
                Ok(_) => (true, "Connection successful".to_owned()),
                Err(error) => (false, format!("Connection failed: {error}")),
            },
            Err(error) => (false, error),
        };
        return Ok(Json(json!({ "success": success, "message": message })).into_response());
    }

    // ---------- themes ----------
    if path == "/admin/builtin-themes" && method == "GET" {
        return Ok(Json(json!({ "themes": theme_files(&state.inner.config.frontend_dir.join("static/css/themes")) })).into_response());
    }
    if path == "/admin/custom-themes" && method == "GET" {
        return Ok(
            Json(json!({ "themes": crate::custom_themes::list(state).await })).into_response(),
        );
    }
    if path == "/admin/custom-themes" && method == "POST" {
        let id = crate::custom_themes::upsert(
            state,
            None,
            payload,
            Some(payload["css"].as_str().unwrap_or("")),
        )
        .await?;
        return Ok(Json(
            json!({ "theme": { "id": id, "name": payload["name"].as_str().unwrap_or("") } }),
        )
        .into_response());
    }
    if path.starts_with("/admin/custom-themes/") && path.ends_with("/export") && method == "GET" {
        let id = path
            .trim_start_matches("/admin/custom-themes/")
            .trim_end_matches("/export");
        let content = crate::custom_themes::export(state, id)?;
        let filename = format!("attachment; filename=\"{id}.blombooru-theme\"");
        return Ok((
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "application/zip".to_owned(),
                ),
                (axum::http::header::CONTENT_DISPOSITION, filename),
            ],
            content,
        )
            .into_response());
    }
    if let Some(id) = path.strip_prefix("/admin/custom-themes/") {
        if method == "PUT" || method == "PATCH" {
            let id =
                crate::custom_themes::upsert(state, Some(id), payload, payload["css"].as_str())
                    .await?;
            return Ok(Json(json!({ "theme": { "id": id } })).into_response());
        }
        if method == "DELETE" {
            crate::custom_themes::delete(state, id).await?;
            return Ok(Json(json!({ "message": "Theme deleted" })).into_response());
        }
        if method == "GET" {
            let themes = crate::custom_themes::list(state).await;
            let theme = themes
                .into_iter()
                .find(|theme| theme["id"].as_str() == Some(id))
                .ok_or(AppError::NotFound)?;
            return Ok(Json(theme).into_response());
        }
    }

    // ---------- backup / updater ----------
    if path == "/system/update/check" && method == "GET" {
        let version = env!("CARGO_PKG_VERSION");
        return Ok(Json(json!({
            "current_version": version, "latest_version": version,
            "notices": [], "update_available": false, "deployment_type": "docker_local",
            "config_files_changed": false, "changed_config_files": [],
            "asset_urls": {}, "release_url": Value::Null, "releases": [],
            "commits": [], "compare_url": Value::Null
        }))
        .into_response());
    }
    if path == "/system/update/perform" && method == "POST" {
        require_admin_or_demo(state, headers, uri).await?;
        return Ok(Json(json!({
            "log": "Automatic updates are not supported for locally built images.",
            "message": "Automatic updates are not supported for locally built images.",
            "success": false
        }))
        .into_response());
    }

    // ---------- bulk helpers ----------
    if path == "/media/batch-metadata" && method == "POST" {
        return Ok(Json(batch_metadata(state, payload).await?).into_response());
    }
    if path == "/tags/batch-resolve-combined" && method == "POST" {
        return Ok(Json(batch_resolve_combined(state, payload).await?).into_response());
    }

    // ---------- chunked / archive uploads ----------
    if path == "/media/extract-archive" && method == "POST" {
        let files = extract_archive(state, payload["upload_id"].as_str().unwrap_or("")).await?;
        return Ok(Json(json!({ "files": files })).into_response());
    }

    Err(AppError::NotFound)
}

fn query_value(uri: &Uri, key: &str) -> Option<String> {
    let query = uri.query()?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

async fn set_extra(state: &AppState, key: &str, value: Value) -> AppResult<()> {
    let mut settings = state.inner.settings.read().await.clone();
    settings.extra.insert(key.to_owned(), value);
    if state.inner.demo_mode {
        crate::demo::save_settings(&state.inner.config.data_dir, &settings)?;
    } else if let Some(pool) = state.inner.pool.as_ref() {
        crate::db::save_settings(pool, &settings).await?;
    }
    *state.inner.settings.write().await = settings;
    Ok(())
}

async fn multipart_file(
    state: &AppState,
    request: Request<Body>,
    field_name: &str,
) -> AppResult<Bytes> {
    let multipart = Multipart::from_request(request, state)
        .await
        .map_err(|error| AppError::BadRequest(format!("Invalid multipart upload: {error}")))?;
    let mut multipart = multipart;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::BadRequest(format!("Invalid upload: {error}")))?
    {
        if field.name() == Some(field_name) {
            return field
                .bytes()
                .await
                .map_err(|error| AppError::BadRequest(format!("Could not read upload: {error}")));
        }
    }
    Err(AppError::BadRequest(format!(
        "No {field_name} field was uploaded"
    )))
}

async fn chunk_endpoint(State(state): State<AppState>, request: Request<Body>) -> Response {
    let multipart = match Multipart::from_request(request, &state).await {
        Ok(multipart) => multipart,
        Err(error) => {
            return AppError::BadRequest(format!("Invalid upload: {error}")).into_response()
        }
    };
    let mut multipart = multipart;
    let mut upload_id = None;
    let mut chunk_index = 0usize;
    let mut file_bytes = None;
    while let Some(field) = match multipart.next_field().await {
        Ok(Some(field)) => Some(field),
        Ok(None) => None,
        Err(error) => {
            return AppError::BadRequest(format!("Invalid upload: {error}")).into_response()
        }
    } {
        let name = field.name().map(str::to_owned);
        match name.as_deref() {
            Some("file") => match field.bytes().await {
                Ok(bytes) => file_bytes = Some(bytes),
                Err(error) => {
                    return AppError::BadRequest(format!("Could not read chunk: {error}"))
                        .into_response()
                }
            },
            Some(name) => match field.text().await {
                Ok(value) => match name {
                    "upload_id" => upload_id = Some(value),
                    "chunk_index" => chunk_index = value.parse().unwrap_or(0),
                    _ => {}
                },
                Err(error) => {
                    return AppError::BadRequest(format!("Invalid field: {error}")).into_response()
                }
            },
            None => {}
        }
    }
    let upload_id = upload_id
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        })
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let bytes = match file_bytes {
        Some(bytes) => bytes,
        None => return AppError::BadRequest("No chunk was uploaded".into()).into_response(),
    };
    let max_bytes = state.inner.config.max_upload_mb.saturating_mul(1024 * 1024) as usize;
    if bytes.len() > max_bytes {
        return AppError::PayloadTooLarge.into_response();
    }
    let dir = state
        .inner
        .config
        .data_dir
        .join("uploads")
        .join("chunks")
        .join(&upload_id);
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        return AppError::Internal(error.to_string()).into_response();
    }
    let existing = std::fs::read_dir(&dir)
        .ok()
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.metadata().ok())
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len() as usize)
                .sum::<usize>()
        })
        .unwrap_or(0);
    if existing.saturating_add(bytes.len()) > max_bytes {
        return AppError::PayloadTooLarge.into_response();
    }
    if let Err(error) = tokio::fs::write(dir.join(format!("{chunk_index:08}.part")), &bytes).await {
        return AppError::Internal(error.to_string()).into_response();
    }
    Json(json!({ "upload_id": upload_id })).into_response()
}

pub async fn prune_albums_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    spawn_job(&state, "prune_albums", &[], |handle, state| async move {
        crate::maintenance::prune_albums(&state, Some(&handle)).await
    })
}

pub async fn recalculate_albums_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    spawn_job(
        &state,
        "recalculate_album_metrics",
        &[],
        |handle, state| async move {
            crate::maintenance::recalculate_albums(&state, Some(&handle)).await
        },
    )
}

pub async fn chunk_upload_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    request: Request<Body>,
) -> Response {
    if let Err(error) = require_admin_or_demo(&state, &headers, &uri).await {
        return error.into_response();
    }
    chunk_endpoint(State(state), request).await
}

pub async fn extract_archive_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<Value>,
) -> AppResult<Json<Value>> {
    require_admin_or_demo(&state, &headers, &uri).await?;
    let files = extract_archive(&state, payload["upload_id"].as_str().unwrap_or("")).await?;
    Ok(Json(json!({ "files": files })))
}

fn add_extracted_file(
    original: &std::path::Path,
    entry_name: &str,
    reader: impl std::io::Read,
    files: &mut Vec<Value>,
    remaining: &mut usize,
) -> AppResult<()> {
    let filename = crate::media::sanitize_filename(entry_name);
    let target = original.join(&filename);
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|_| AppError::Conflict(format!("Refusing to overwrite {filename}")))?;
    let mut limited = reader.take(*remaining as u64 + 1);
    let written = std::io::copy(&mut limited, &mut output)? as usize;
    if written > *remaining {
        let _ = std::fs::remove_file(&target);
        return Err(AppError::BadRequest(
            "Archive exceeds the size limit".into(),
        ));
    }
    *remaining -= written;
    drop(output);
    files.push(json!({
        "file_id": uuid::Uuid::new_v4().to_string(),
        "filename": filename,
        "path": target.to_string_lossy(),
        "mime_type": infer::get(&std::fs::read(&target)?)
            .map(|kind| kind.mime_type())
            .unwrap_or("application/octet-stream")
    }));
    Ok(())
}

async fn extract_archive(state: &AppState, upload_id: &str) -> AppResult<Vec<Value>> {
    if upload_id.is_empty()
        || upload_id.len() > 64
        || !upload_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    {
        return Err(AppError::BadRequest("Invalid upload_id".into()));
    }
    let dir = state
        .inner
        .config
        .data_dir
        .join("uploads")
        .join("chunks")
        .join(upload_id);
    let mut entries = std::fs::read_dir(&dir)
        .map_err(|_| AppError::NotFound)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("part"))
        .collect::<Vec<_>>();
    entries.sort();
    if entries.is_empty() {
        return Err(AppError::BadRequest(
            "No chunks found for this upload".into(),
        ));
    }
    let max_bytes = state.inner.config.max_upload_mb.saturating_mul(1024 * 1024) as usize;
    let mut assembled = Vec::new();
    for path in entries {
        let chunk = std::fs::read(path)?;
        if assembled.len().saturating_add(chunk.len()) > max_bytes {
            return Err(AppError::PayloadTooLarge);
        }
        assembled.extend(chunk);
    }
    let bytes = Bytes::from(assembled);
    let original = state.inner.config.media_dir.join("original");
    std::fs::create_dir_all(&original)?;
    let mut files = Vec::new();
    let mut remaining = max_bytes;
    const MAX_ENTRIES: usize = 5000;
    if bytes.starts_with(b"PK") {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_ref()))
            .map_err(|error| AppError::BadRequest(format!("Invalid archive: {error}")))?;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| AppError::BadRequest(format!("Invalid archive entry: {error}")))?;
            if let Some(mode) = entry.unix_mode() {
                let file_type = mode & 0o170000;
                if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                    return Err(AppError::BadRequest(
                        "Archive contains unsupported file type".into(),
                    ));
                }
            }
            if entry.is_dir() {
                continue;
            }
            if files.len() >= MAX_ENTRIES {
                return Err(AppError::BadRequest("Archive has too many files".into()));
            }
            let name = entry
                .name()
                .map_err(|error| {
                    AppError::BadRequest(format!("Invalid archive entry name: {error}"))
                })?
                .to_string();
            add_extracted_file(&original, &name, &mut entry, &mut files, &mut remaining)?;
        }
    } else if bytes.starts_with(&[0x1f, 0x8b])
        || bytes.get(257..262).is_some_and(|magic| magic == b"ustar")
    {
        let reader: Box<dyn std::io::Read + '_> = if bytes.starts_with(&[0x1f, 0x8b]) {
            Box::new(flate2::read::GzDecoder::new(bytes.as_ref()))
        } else {
            Box::new(bytes.as_ref())
        };
        let mut archive = tar::Archive::new(reader);
        for entry in archive
            .entries()
            .map_err(|error| AppError::BadRequest(format!("Invalid archive: {error}")))?
        {
            let mut entry = entry
                .map_err(|error| AppError::BadRequest(format!("Invalid archive entry: {error}")))?;
            let entry_type = entry.header().entry_type();
            if entry_type.is_dir() {
                continue;
            }
            if !entry_type.is_file() {
                return Err(AppError::BadRequest(
                    "Archive contains unsupported file type".into(),
                ));
            }
            if files.len() >= MAX_ENTRIES {
                return Err(AppError::BadRequest("Archive has too many files".into()));
            }
            let name = entry
                .path()
                .map_err(|_| AppError::BadRequest("Invalid archive entry path".into()))?
                .to_string_lossy()
                .into_owned();
            add_extracted_file(&original, &name, &mut entry, &mut files, &mut remaining)?;
        }
    } else {
        let filename = "uploaded_file".to_owned();
        let target = original.join(&filename);
        if target.exists() {
            return Err(AppError::Conflict(
                "Refusing to overwrite uploaded_file".into(),
            ));
        }
        std::fs::write(&target, &bytes)?;
        files.push(json!({
            "file_id": uuid::Uuid::new_v4().to_string(),
            "filename": filename,
            "path": target.to_string_lossy(),
            "mime_type": infer::get(&bytes).map(|kind| kind.mime_type()).unwrap_or("application/octet-stream")
        }));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(files)
}

async fn upload_endpoint(
    State(state): State<AppState>,
    request: Request<Body>,
    path: &str,
) -> Response {
    let bytes = match multipart_file(&state, request, "file").await {
        Ok(bytes) => bytes,
        Err(error) => return error.into_response(),
    };
    let result = match path {
        "/admin/import-tags-csv" => import_tags_csv(&state, &bytes).await,
        "/admin/custom-themes/import" => import_theme_bundle(&state, &bytes).await,
        "/admin/import/full" => import_full_backup(&state, &bytes).await,
        _ => Err(AppError::NotFound),
    };
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn tcp_check(host: &str, port: u16) -> (bool, String) {
    let address = format!("{host}:{port}");
    match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::TcpStream::connect(&address),
    )
    .await
    {
        Ok(Ok(_)) => (true, "Connection successful".into()),
        Ok(Err(error)) => (false, format!("Connection failed: {error}")),
        Err(_) => (false, "Connection timed out".into()),
    }
}

async fn shared_pool(config: &Value) -> Result<sqlx::PgPool, String> {
    let host = config["host"].as_str().unwrap_or("localhost");
    let port = config["port"].as_u64().unwrap_or(5432).min(u16::MAX as u64) as u16;
    let database = config["name"].as_str().unwrap_or("shared_tags");
    let user = config["user"].as_str().unwrap_or("postgres");
    let password = config["password"].as_str().unwrap_or("");
    let options = sqlx::postgres::PgConnectOptions::new()
        .host(host)
        .port(port)
        .database(database)
        .username(user)
        .password(password);
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sqlx::PgPool::connect_with(options),
    )
    .await
    {
        Ok(Ok(pool)) => Ok(pool),
        Ok(Err(error)) => Err(format!("Connection failed: {error}")),
        Err(_) => Err("Connection timed out".into()),
    }
}

async fn sync_shared_tags(state: &AppState, shared: &sqlx::PgPool) -> AppResult<Value> {
    let local = state
        .inner
        .pool
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("Database is not configured".into()))?;

    let shared_tags =
        sqlx::query_as::<_, (String, String)>("SELECT name, category::text FROM shared_tags")
            .fetch_all(shared)
            .await
            .map_err(|error| AppError::BadRequest(format!("Shared DB read failed: {error}")))?;
    let mut tags_imported = 0u64;
    for (name, category) in shared_tags {
        let result = sqlx::query(
            "INSERT INTO tags (name, category) VALUES ($1, $2::tag_category_enum) \
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(&name)
        .bind(&category)
        .execute(local)
        .await?;
        tags_imported += result.rows_affected();
    }

    let shared_aliases = sqlx::query_as::<_, (String, String)>(
        "SELECT a.alias_name, t.name FROM shared_tag_aliases a \
         JOIN shared_tags t ON t.id = a.target_tag_id",
    )
    .fetch_all(shared)
    .await
    .map_err(|error| AppError::BadRequest(format!("Shared DB read failed: {error}")))?;
    let mut aliases_imported = 0u64;
    for (alias, tag) in shared_aliases {
        let result = sqlx::query(
            "INSERT INTO tag_aliases (alias_name, target_tag_id) \
             SELECT $1, id FROM tags WHERE lower(name) = lower($2) \
             ON CONFLICT (alias_name) DO NOTHING",
        )
        .bind(&alias)
        .bind(&tag)
        .execute(local)
        .await?;
        aliases_imported += result.rows_affected();
    }

    let local_tags = sqlx::query_scalar::<_, String>("SELECT name FROM tags")
        .fetch_all(local)
        .await?;
    let mut tags_exported = 0u64;
    for name in local_tags {
        let result =
            sqlx::query("INSERT INTO shared_tags (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
                .bind(&name)
                .execute(shared)
                .await
                .map_err(|error| {
                    AppError::BadRequest(format!("Shared DB write failed: {error}"))
                })?;
        tags_exported += result.rows_affected();
    }
    let local_aliases = sqlx::query_as::<_, (String, String)>(
        "SELECT a.alias_name, t.name FROM tag_aliases a JOIN tags t ON t.id = a.target_tag_id",
    )
    .fetch_all(local)
    .await?;
    let mut aliases_exported = 0u64;
    for (alias, tag) in local_aliases {
        let result = sqlx::query(
            "INSERT INTO shared_tag_aliases (alias_name, target_tag_id) \
             SELECT $1, id FROM shared_tags WHERE lower(name) = lower($2) \
             ON CONFLICT (alias_name) DO NOTHING",
        )
        .bind(&alias)
        .bind(&tag)
        .execute(shared)
        .await
        .map_err(|error| AppError::BadRequest(format!("Shared DB write failed: {error}")))?;
        aliases_exported += result.rows_affected();
    }

    Ok(json!({
        "success": true,
        "tags_imported": tags_imported,
        "aliases_imported": aliases_imported,
        "tags_exported": tags_exported,
        "aliases_exported": aliases_exported,
        "errors": []
    }))
}

fn zip_entry(bytes: &Bytes, name: &str, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_ref())).ok()?;
    let mut file = archive.by_name(name).ok()?;
    let mut output = Vec::new();
    file.by_ref()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut output)
        .ok()?;
    (output.len() <= max_bytes).then_some(output)
}

async fn import_theme_bundle(state: &AppState, bytes: &Bytes) -> AppResult<Value> {
    let (css, metadata) = if bytes.starts_with(b"PK") {
        let css = zip_entry(bytes, "theme.css", 1024 * 1024)
            .ok_or_else(|| AppError::BadRequest("Theme bundle is missing theme.css".into()))?;
        let metadata = zip_entry(bytes, "theme.json", 1024 * 1024)
            .and_then(|value| serde_json::from_slice::<Value>(&value).ok())
            .unwrap_or(json!({}));
        (css, metadata)
    } else {
        (bytes.to_vec(), json!({}))
    };
    let css = String::from_utf8(css)
        .map_err(|_| AppError::BadRequest("Theme CSS is not valid UTF-8".into()))?;
    let name = metadata["name"]
        .as_str()
        .unwrap_or("Imported Theme")
        .to_owned();
    let is_dark = metadata["is_dark"].as_bool().unwrap_or(true);
    let id = crate::custom_themes::upsert(
        state,
        None,
        &json!({ "name": name, "is_dark": is_dark, "backup_theme_id": Value::Null }),
        Some(&css),
    )
    .await?;
    Ok(json!({ "theme": { "id": id, "name": name } }))
}

/// Resolve the `custom_background` settings block from a full backup:
/// validate/import an uploaded wallpaper from the archive, or map a legacy
/// `media_hash` back to a local `media_id`.
async fn restore_custom_background_settings(
    state: &AppState,
    bytes: &Bytes,
    filtered: &mut serde_json::Map<String, Value>,
    legacy_media_ids: &HashMap<String, i64>,
) -> bool {
    use crate::custom_background::{
        is_valid_background_filename, sanitize_custom_background,
        validate_and_import_background_bytes, MAX_WALLPAPER_BYTES,
    };
    let Some(raw) = filtered.get("custom_background").cloned() else {
        return false;
    };
    let mut bg = raw.as_object().cloned().unwrap_or_default();
    let media_hash = bg
        .remove("media_hash")
        .and_then(|value| value.as_str().map(str::to_owned));
    let uploaded_sha256 = bg
        .remove("uploaded_sha256")
        .and_then(|value| value.as_str().map(str::to_owned));
    let uploaded_archive_path = bg
        .remove("uploaded_archive_path")
        .and_then(|value| value.as_str().map(str::to_owned));
    let uploaded_filename = bg
        .get("uploaded_filename")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut file_restored = false;
    if let Some(filename) = uploaded_filename {
        let mut restored_name = None;
        if !is_valid_background_filename(&filename) {
            tracing::warn!(
                "Rejected invalid custom_background uploaded_filename in backup: {filename:?}"
            );
        } else {
            let expected_entry = format!("custom_backgrounds/{filename}");
            if uploaded_archive_path
                .as_deref()
                .is_some_and(|path| path != expected_entry)
            {
                tracing::warn!(
                    "Rejected mismatched custom_background archive path in backup: {uploaded_archive_path:?}"
                );
            } else if let Some(raw_bytes) = zip_entry(bytes, &expected_entry, MAX_WALLPAPER_BYTES) {
                match validate_and_import_background_bytes(
                    &state.inner.config.data_dir,
                    &raw_bytes,
                    &filename,
                    uploaded_sha256.as_deref(),
                ) {
                    Ok(name) => {
                        restored_name = Some(name);
                        file_restored = true;
                    }
                    Err(error) => tracing::warn!(
                        "Rejected invalid custom background in backup ({expected_entry}): {error}"
                    ),
                }
            } else {
                tracing::warn!(
                    "Custom background file missing from backup archive: {expected_entry}"
                );
            }
        }
        if let Some(name) = restored_name {
            bg.insert("uploaded_filename".into(), json!(name));
            bg.insert("media_id".into(), Value::Null);
        } else {
            bg.insert("uploaded_filename".into(), Value::Null);
        }
    }
    if !file_restored {
        bg.insert("uploaded_filename".into(), Value::Null);
        if let Some(hash) = media_hash {
            let key = hash.trim().to_ascii_lowercase();
            let mut media_id = legacy_media_ids.get(&key).copied();
            if media_id.is_none() {
                if let Some(pool) = state.inner.pool.as_ref() {
                    media_id = sqlx::query_scalar::<_, i64>(
                        "SELECT id FROM media WHERE hash = $1 LIMIT 1",
                    )
                    .bind(&hash)
                    .fetch_optional(pool)
                    .await
                    .ok()
                    .flatten();
                }
            }
            bg.insert(
                "media_id".into(),
                media_id.map(|id| json!(id)).unwrap_or(Value::Null),
            );
        }
    }
    let mut sanitized = sanitize_custom_background(&Value::Object(bg));
    if sanitized["enabled"].as_bool().unwrap_or(false)
        && sanitized["media_id"].is_null()
        && sanitized["uploaded_filename"].is_null()
    {
        sanitized["enabled"] = json!(false);
    }
    filtered.insert("custom_background".into(), sanitized);
    file_restored
}

pub(crate) async fn import_full_backup(state: &AppState, bytes: &Bytes) -> AppResult<Value> {
    if !bytes.starts_with(b"PK") {
        return Err(AppError::BadRequest(
            "Full backups must be ZIP archives".into(),
        ));
    }
    let backup = zip_entry(bytes, "backup.json", MAX_ZIP_ENTRY_BYTES)
        .and_then(|value| serde_json::from_slice::<Value>(&value).ok())
        .unwrap_or(json!({}));

    let mut tags_stats = json!({});
    if let Some(csv) = zip_entry(bytes, "tags.csv", MAX_ZIP_ENTRY_BYTES) {
        tags_stats = import_tags_csv(state, &Bytes::from(csv)).await?;
    } else if let Some(tags) = backup.get("tags").and_then(Value::as_array) {
        let mut csv = String::from("name,category,post_count,aliases\n");
        for tag in tags {
            let name = tag["name"].as_str().unwrap_or("").replace(',', "_");
            let category = tag["category"].as_str().unwrap_or("general");
            let category_id = match category {
                "artist" => 1,
                "copyright" => 3,
                "character" => 4,
                "meta" => 5,
                _ => 0,
            };
            let aliases = tag["aliases"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            csv.push_str(&format!("{name},{category_id},0,{aliases}\n"));
        }
        tags_stats = import_tags_csv(state, &Bytes::from(csv.into_bytes())).await?;
    }

    let media_list = backup
        .get("media")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let media_outcome =
        crate::backup_import::import_media_archive(state, bytes.as_ref(), &media_list).await?;
    let media_stats = json!({
        "imported": media_outcome.imported,
        "skipped": media_outcome.skipped,
        "total": media_outcome.total,
    });

    let albums_list = backup
        .get("albums")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let album_stats =
        crate::backup_import::import_albums(state, &albums_list, &media_outcome.legacy_media_ids)
            .await?;

    let implications_list = backup
        .get("tag_implications")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let implications_stats =
        crate::backup_import::import_tag_implications(state, &implications_list).await?;

    let mut themes_imported = 0usize;
    let theme_meta = backup
        .get("custom_themes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_ref()))
            .map_err(|error| AppError::BadRequest(format!("Invalid backup ZIP: {error}")))?;
        for index in 0..archive.len() {
            let mut file = archive
                .by_index(index)
                .map_err(|error| AppError::BadRequest(format!("Invalid ZIP entry: {error}")))?;
            let name = file
                .name()
                .map_err(|error| AppError::BadRequest(format!("Invalid ZIP entry name: {error}")))?
                .to_string();
            if !name.starts_with("custom_themes/") || !name.ends_with(".css") {
                continue;
            }
            let id = std::path::Path::new(&name)
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("theme")
                .to_owned();
            const MAX_IMPORTED_CSS_BYTES: u64 = 1024 * 1024;
            let mut css = String::new();
            (&mut file)
                .take(MAX_IMPORTED_CSS_BYTES + 1)
                .read_to_string(&mut css)?;
            if css.len() as u64 > MAX_IMPORTED_CSS_BYTES {
                return Err(AppError::PayloadTooLarge);
            }
            let meta = theme_meta.iter().find(|theme| {
                theme.get("id").and_then(Value::as_str) == Some(id.as_str())
                    || theme.get("name").and_then(Value::as_str) == Some(id.as_str())
            });
            let theme_name = meta
                .and_then(|theme| theme.get("name").and_then(Value::as_str))
                .unwrap_or(id.as_str());
            let is_dark = meta
                .and_then(|theme| theme.get("is_dark").and_then(Value::as_bool))
                .unwrap_or(true);
            let backup_theme_id = meta
                .and_then(|theme| theme.get("backup_theme_id"))
                .cloned()
                .filter(|value| !value.is_null())
                .unwrap_or(Value::Null);
            crate::custom_themes::upsert(
                state,
                Some(&id),
                &json!({
                    "name": theme_name,
                    "is_dark": is_dark,
                    "backup_theme_id": backup_theme_id,
                }),
                Some(&css),
            )
            .await?;
            themes_imported += 1;
        }
    }

    let settings_keys = backup
        .get("settings")
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let mut custom_bg_file_restored = false;
    let mut settings_imported = false;
    let mut settings_changed = false;
    let mut current = state.inner.settings.read().await.clone();
    if let Some(settings) = backup.get("settings").and_then(Value::as_object) {
        settings_imported = true;
        settings_changed = true;
        let mut filtered = settings.clone();
        for key in [
            "secret_key",
            "database",
            "redis",
            "shared_tags",
            "first_run",
        ] {
            filtered.remove(key);
        }
        custom_bg_file_restored = restore_custom_background_settings(
            state,
            bytes,
            &mut filtered,
            &media_outcome.legacy_media_ids,
        )
        .await;
        if let Ok(update) =
            serde_json::from_value::<crate::settings::SettingsUpdate>(Value::Object(filtered))
        {
            update.apply(&mut current);
        }
        crate::custom_background::finalize_settings_update(
            &state.inner.config.data_dir,
            &mut current,
            settings.contains_key("custom_background"),
        )?;
    }

    let mut booru_imported = 0usize;
    if let Some(items) = backup.get("booru_config").and_then(Value::as_array) {
        if !items.is_empty() {
            let mut configs = current
                .extra
                .get("booru_configs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in items {
                let Some(domain) = item
                    .get("domain")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let username = item
                    .get("username")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let api_key = item
                    .get("api_key")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let has_api_key = api_key.as_deref().is_some_and(|key| !key.is_empty());
                let entry = json!({
                    "domain": domain,
                    "username": username,
                    "api_key": api_key,
                    "has_api_key": has_api_key,
                });
                configs.retain(|existing| {
                    existing
                        .get("domain")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        != Some(domain)
                });
                configs.push(entry);
                booru_imported += 1;
            }
            if booru_imported > 0 {
                current
                    .extra
                    .insert("booru_configs".into(), Value::Array(configs));
                settings_changed = true;
            }
        }
    }

    if settings_changed {
        if state.inner.demo_mode {
            crate::demo::save_settings(&state.inner.config.data_dir, &current)?;
        } else if let Some(pool) = state.inner.pool.as_ref() {
            crate::db::save_settings(pool, &current).await?;
        }
        *state.inner.settings.write().await = current;
    }

    Ok(json!({
        "message": "Import completed successfully",
        "stats": {
            "tags": tags_stats,
            "media": media_stats,
            "albums": album_stats,
            "tag_implications": implications_stats,
            "booru_config": { "imported": booru_imported },
            "custom_themes": { "imported": themes_imported },
            "settings": {
                "imported": settings_imported,
                "keys": settings_keys,
                "custom_background_file_restored": custom_bg_file_restored
            }
        }
    }))
}

/// Import a Danbooru tag export: `name,category_id,post_count,aliases`.
fn csv_db_error(step: &str, error: sqlx::Error) -> AppError {
    tracing::error!("CSV import failed at {step}: {error}");
    AppError::Internal(format!("CSV import failed at {step}: {error}"))
}

async fn import_tags_csv(state: &AppState, bytes: &Bytes) -> AppResult<Value> {
    let pool =
        state.inner.pool.as_ref().ok_or_else(|| {
            AppError::BadRequest("CSV import requires database-backed mode".into())
        })?;

    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(&bytes[..]);

    let mut rows: Vec<(String, &'static str)> = Vec::new();
    let mut aliases: Vec<(String, String)> = Vec::new();
    let mut by_category: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut skipped_long_tags = 0usize;
    let mut skipped_long_aliases = 0usize;
    let mut errors = Vec::new();

    for (index, record) in reader.records().enumerate() {
        let row_number = index + 1;
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                if errors.len() < 25 {
                    errors.push(json!({
                        "key": "notifications.admin.error_row_error",
                        "row": row_number,
                        "error": error.to_string()
                    }));
                }
                continue;
            }
        };
        if record.len() < 2 {
            continue;
        }
        let name = record[0].trim().to_lowercase();
        if name.is_empty() {
            continue;
        }
        if name.len() > 255 {
            skipped_long_tags += 1;
            if errors.len() < 25 {
                errors.push(json!({
                    "key": "notifications.admin.error_tag_too_long",
                    "row": row_number,
                    "tag": name.chars().take(50).collect::<String>(),
                    "length": name.len()
                }));
            }
            continue;
        }
        let category = match record[1].trim().parse::<i32>().unwrap_or(0) {
            1 => "artist",
            3 => "copyright",
            4 => "character",
            5 => "meta",
            _ => "general",
        };
        // Column 3 is part of the upstream format, but its post_count is ignored:
        // local counts are maintained by the tags post_count trigger, not file data.
        let _post_count = record
            .get(2)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(0)
            .clamp(0, i32::MAX as i64) as i32;

        if let Some(names) = record.get(3) {
            for alias in names.split(',') {
                let alias = alias.trim().to_lowercase();
                if alias.is_empty() || alias == name {
                    continue;
                }
                if alias.len() > 255 {
                    skipped_long_aliases += 1;
                    continue;
                }
                aliases.push((alias, name.clone()));
            }
        }

        by_category.entry(category).or_default().push(name.clone());
        rows.push((name, category));
    }

    let rows_processed = rows.len();
    let mut tags_created = 0usize;
    let mut tags_updated = 0usize;
    let mut aliases_created = 0usize;
    let mut tx = pool.begin().await?;

    for batch in rows.chunks(500) {
        let mut query = QueryBuilder::<Postgres>::new("INSERT INTO tags (name, category) ");
        query.push_values(batch, |mut builder, (name, category)| {
            // `push_values` separates every push with a comma, so the enum
            // cast must be part of a single push, not a separate one.
            // `category` is from a fixed allowlist, so a literal is safe.
            builder.push_bind(name);
            builder.push(format!("'{}'::tag_category_enum", category));
        });
        query.push(" ON CONFLICT (name) DO NOTHING");
        tags_created += query
            .build()
            .execute(&mut *tx)
            .await
            .map_err(|error| csv_db_error("inserting tags", error))?
            .rows_affected() as usize;
    }

    for (category, names) in &by_category {
        for chunk in names.chunks(500) {
            let mut query = QueryBuilder::<Postgres>::new("UPDATE tags SET category = ");
            query
                .push_bind(*category)
                .push("::tag_category_enum WHERE name = ANY(");
            query
                .push_bind(chunk.to_vec())
                .push(") AND category IS DISTINCT FROM ");
            query.push_bind(*category).push("::tag_category_enum");
            tags_updated += query
                .build()
                .execute(&mut *tx)
                .await
                .map_err(|error| csv_db_error("updating tag categories", error))?
                .rows_affected() as usize;
        }
    }

    let mut seen = HashSet::new();
    let unique_aliases = aliases
        .into_iter()
        .filter(|alias| seen.insert(alias.clone()))
        .collect::<Vec<_>>();
    for batch in unique_aliases.chunks(500) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO tag_aliases (alias_name, target_tag_id) \
             SELECT v.alias, t.id FROM (",
        );
        query.push_values(batch, |mut builder, (alias, tag_name)| {
            builder.push_bind(alias).push_bind(tag_name);
        });
        query.push(
            ") AS v(alias, tag_name) JOIN tags t ON t.name = v.tag_name \
             ON CONFLICT (alias_name) DO NOTHING",
        );
        aliases_created += query
            .build()
            .execute(&mut *tx)
            .await
            .map_err(|error| csv_db_error("inserting tag aliases", error))?
            .rows_affected() as usize;
    }

    tx.commit()
        .await
        .map_err(|error| csv_db_error("committing import", error))?;

    Ok(json!({
        "message_key": "notifications.admin.tags_imported",
        "message": "Tag CSV imported",
        "rows_processed": rows_processed,
        "tags_created": tags_created,
        "tags_updated": tags_updated,
        "aliases_created": aliases_created,
        "skipped_long_tags": skipped_long_tags,
        "skipped_long_aliases": skipped_long_aliases,
        "total_errors": errors.len(),
        "errors": errors
    }))
}

fn theme_files(dir: &std::path::Path) -> Vec<Value> {
    let mut themes = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("css") {
                continue;
            }
            if let Some(id) = path.file_stem().and_then(|value| value.to_str()) {
                themes.push(json!({ "id": id, "name": id }));
            }
        }
    }
    themes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::AppState;

    async fn test_state(root: &std::path::Path) -> AppState {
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
        AppState::new(config).await.unwrap()
    }

    #[tokio::test]
    async fn extract_archive_supports_tar_gz() {
        let root = std::env::temp_dir().join(format!("blombooru-targz-{}", uuid::Uuid::new_v4()));
        let chunks = root.join("data/uploads/chunks/test-upload");
        std::fs::create_dir_all(&chunks).unwrap();
        std::fs::create_dir_all(root.join("media/original")).unwrap();

        let payload = b"fake png data";
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_data(&mut header, "pictures/sample.png", &payload[..])
            .unwrap();
        let tar_bytes = builder.into_inner().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &tar_bytes).unwrap();
        std::fs::write(chunks.join("00000000.part"), encoder.finish().unwrap()).unwrap();

        let state = test_state(&root).await;
        let files = extract_archive(&state, "test-upload").await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["filename"], "sample.png");
        assert!(root.join("media/original/sample.png").exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn extract_archive_rejects_tar_links() {
        let root = std::env::temp_dir().join(format!("blombooru-tarlink-{}", uuid::Uuid::new_v4()));
        let chunks = root.join("data/uploads/chunks/test-link-upload");
        std::fs::create_dir_all(&chunks).unwrap();
        std::fs::create_dir_all(root.join("media/original")).unwrap();

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_link_name("outside-target").unwrap();
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, &[][..]).unwrap();
        let tar_bytes = builder.into_inner().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &tar_bytes).unwrap();
        std::fs::write(chunks.join("00000000.part"), encoder.finish().unwrap()).unwrap();

        let state = test_state(&root).await;
        assert!(extract_archive(&state, "test-link-upload").await.is_err());
        assert!(!root.join("media/original/outside-target").exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn batch_resolve_combined_returns_predicted_tags() {
        let root = std::env::temp_dir().join(format!("blombooru-resolve-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("media/original")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        let state = test_state(&root).await;
        let payload = json!({
            "items": [{
                "id": 1,
                "current_tags": [],
                "new_tags": ["1girl", "solo"]
            }]
        });
        let result = batch_resolve_combined(&state, &payload).await.unwrap();
        assert_eq!(result["results"]["1"]["added_tags"][0], "1girl");
        assert_eq!(result["results"]["1"]["new_tags"][1], "solo");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn csv_import_enum_cast_is_inline_in_values() {
        let batch = vec![("tag".to_owned(), "general")];
        let mut query = QueryBuilder::<Postgres>::new("INSERT INTO tags (name, category) ");
        query.push_values(&batch, |mut builder, (name, category)| {
            builder.push_bind(name);
            builder.push(format!("'{}'::tag_category_enum", category));
        });
        query.push(" ON CONFLICT (name) DO NOTHING");
        let sql = query.sql().as_str().to_owned();
        assert!(sql.contains("'general'::tag_category_enum"), "{sql}");
        assert!(!sql.contains(", ::"), "{sql}");
    }

    #[tokio::test]
    async fn spawned_jobs_publish_progress_while_running() {
        let root = std::env::temp_dir().join(format!("blombooru-jobs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("media/original")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        let state = test_state(&root).await;
        let job = format!("async_smoke_{}", uuid::Uuid::new_v4());

        let response = spawn_job(&state, &job, &[], |handle, _state| async move {
            handle.progress(1, 2, Some("a.png"), json!({ "generated": 1 }));
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            handle.progress(2, 2, Some("b.png"), json!({ "generated": 2 }));
            Ok(json!({ "generated": 2 }))
        })
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let running = crate::job_registry::get(&job).unwrap();
        assert_eq!(running["running"], true);

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let progressing = crate::job_registry::get(&job).unwrap();
        assert_eq!(progressing["running"], true);
        assert_eq!(progressing["current"], 1);
        assert_eq!(progressing["generated"], 1);

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let finished = crate::job_registry::get(&job).unwrap();
        assert_eq!(finished["running"], false);
        assert_eq!(finished["result"]["generated"], 2);
        assert!(!crate::job_registry::is_running(&job));

        std::fs::remove_dir_all(root).unwrap();
    }
}
