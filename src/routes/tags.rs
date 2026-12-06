use crate::auth::require_write;
use crate::db;
use crate::error::{AppError, AppResult};
use crate::models::{ListResponse, TagCreate, TagResponse};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::cmp::Reverse;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_tags_simple).post(create_tag))
        .route("/list", get(list_tags))
        .route("/list/", get(list_tags))
        .route("/autocomplete", get(autocomplete))
        .route("/suggested", get(suggested))
        .route("/batch-validate", post(batch_validate))
        .route("/search-related", get(search_related))
        .route("/aliases", get(list_aliases).post(create_alias))
        .route("/aliases/{id}", delete(delete_alias))
        .route("/{name}/related", get(related_by_name))
        .route("/{name}", get(get_tag).patch(update_tag).delete(delete_tag))
}

#[derive(Debug, Deserialize)]
pub(crate) struct TagQuery {
    q: Option<String>,
    search: Option<String>,
    names: Option<String>,
    category: Option<String>,
    rating: Option<String>,
    page: Option<i64>,
    limit: Option<i64>,
}

pub(crate) async fn list_tags_simple(
    State(state): State<AppState>,
    Query(query): Query<TagQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let tags = if let Some(names) = query.names {
        let names = names
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        sqlx::query_as::<_, crate::models::Tag>(
            "SELECT id, name, category::text AS category, rating::text AS rating, post_count FROM tags WHERE lower(name) = ANY($1) LIMIT $2",
        )
        .bind(names.iter().map(|value| value.to_lowercase()).collect::<Vec<_>>())
        .bind(limit)
        .fetch_all(state.pool()?)
        .await?
    } else {
        db::autocomplete_tags(
            state.pool()?,
            query.search.as_deref().or(query.q.as_deref()).unwrap_or(""),
            limit,
        )
        .await?
    };
    let tags = tags
        .into_iter()
        .filter(|tag| {
            query
                .category
                .as_deref()
                .is_none_or(|category| tag.category == category)
                && query
                    .rating
                    .as_deref()
                    .is_none_or(|rating| tag.rating.as_deref().unwrap_or("none") == rating)
        })
        .map(TagResponse::from)
        .collect::<Vec<_>>();
    Ok(Json(serde_json::to_value(tags)?))
}

async fn list_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TagQuery>,
) -> AppResult<Response> {
    let pool = state.pool()?;
    let page = query.page.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let search = query.q.as_deref().or(query.search.as_deref());
    let key = format!(
        "tags:list:{}:{}:{}:{}",
        search.unwrap_or(""),
        query.category.as_deref().unwrap_or(""),
        page,
        limit
    );
    let rev = db::catalog_revision(pool).await?;
    state
        .inner
        .caches
        .respond_json(rev, &key, &headers, || async {
            let (tags, total) = db::list_tags(pool, search, page, limit).await?;
            let pages = ((total + limit - 1) / limit).max(1);
            let response = ListResponse {
                items: tags.into_iter().map(TagResponse::from).collect::<Vec<_>>(),
                total,
                unfiltered_total: total,
                page,
                pages,
            };
            Ok(serde_json::to_value(response)?)
        })
        .await
}

async fn autocomplete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TagQuery>,
) -> AppResult<Response> {
    let pool = state.pool()?;
    let search = query.q.as_deref().unwrap_or("");
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let key = format!("tags:ac:{search}:{limit}");
    let rev = db::catalog_revision(pool).await?;
    state
        .inner
        .caches
        .respond_json(rev, &key, &headers, || async {
            let tags = db::autocomplete_tags(pool, search, limit).await?;
            let items = tags
                .into_iter()
                .map(|tag| {
                    let response = TagResponse::from(tag);
                    json!({ "name": response.name, "category": response.category, "count": response.post_count, "rating": response.rating })
                })
                .collect::<Vec<_>>();
            Ok(json!(items))
        })
        .await
}

async fn suggested(State(state): State<AppState>) -> AppResult<Json<serde_json::Value>> {
    let tags = sqlx::query_as::<_, crate::models::Tag>(
        "SELECT id, name, category::text AS category, rating::text AS rating, post_count FROM tags ORDER BY post_count DESC LIMIT 20",
    )
    .fetch_all(state.pool()?)
    .await?;
    let items = tags.into_iter().map(|tag| json!({
        "id": tag.id, "name": tag.name, "category": tag.category, "post_count": tag.post_count, "cosine_similarity": 0.0
    })).collect::<Vec<_>>();
    Ok(Json(json!({ "items": items, "status": "ready" })))
}

/// Resolve a tag path segment that may be either a numeric ID or a tag name.
async fn find_tag(state: &AppState, key: &str) -> AppResult<crate::models::Tag> {
    let pool = state.pool()?;
    let normalized = key.trim().replace(' ', "_").to_lowercase();
    let tag = if let Ok(id) = key.parse::<i64>() {
        sqlx::query_as::<_, crate::models::Tag>(
            "SELECT id, name, category::text AS category, rating::text AS rating, post_count FROM tags WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?
    } else {
        sqlx::query_as::<_, crate::models::Tag>(
            "SELECT id, name, category::text AS category, rating::text AS rating, post_count FROM tags WHERE lower(name) = $1",
        )
        .bind(normalized)
        .fetch_optional(pool)
        .await?
    };
    tag.ok_or(AppError::NotFound)
}

async fn get_tag(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let tag = find_tag(&state, &name).await?;
    Ok(Json(serde_json::to_value(TagResponse::from(tag))?))
}

async fn related_by_name(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<TagQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let tag = find_tag(&state, &name).await?;
    let rows = sqlx::query_as::<_, (String, String, i32)>(
        "SELECT t.name, t.category::text, count(*)::int AS count FROM tags t \
         JOIN media_tags mt ON mt.tag_id = t.id \
         WHERE mt.media_id IN (SELECT media_id FROM media_tags WHERE tag_id = $1) \
         AND t.id <> $1 GROUP BY t.id ORDER BY count DESC LIMIT $2",
    )
    .bind(tag.id)
    .bind(query.limit.unwrap_or(20).clamp(1, 100))
    .fetch_all(state.pool()?)
    .await?;
    let items = rows
        .into_iter()
        .map(
            |(name, category, count)| json!({ "name": name, "category": category, "count": count }),
        )
        .collect::<Vec<_>>();
    Ok(Json(json!(items)))
}

pub(crate) async fn create_tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<TagCreate>,
) -> AppResult<(StatusCode, Json<serde_json::Value>)> {
    require_write(&state, &headers, &uri).await?;
    let name = payload.name.trim().replace(' ', "_");
    if name.is_empty() || name.len() > 255 {
        return Err(AppError::BadRequest("Invalid tag name".into()));
    }
    if name
        .chars()
        .any(|ch| matches!(ch, '<' | '>') || ch.is_control())
    {
        return Err(AppError::BadRequest("Invalid tag name".into()));
    }
    let category = payload.category.unwrap_or_else(|| "general".into());
    if !matches!(
        category.as_str(),
        "general" | "artist" | "character" | "copyright" | "meta"
    ) {
        return Err(AppError::BadRequest("Invalid tag category".into()));
    }
    let rating = payload.rating.unwrap_or_else(|| "none".into());
    if !matches!(
        rating.as_str(),
        "none" | "safe" | "questionable" | "explicit"
    ) {
        return Err(AppError::BadRequest("Invalid tag rating".into()));
    }
    // The enum has no "none"; NULL is the unrated state.
    let rating_value = if rating == "none" {
        None
    } else {
        Some(rating.clone())
    };
    let tag = sqlx::query_as::<_, crate::models::Tag>(
        "INSERT INTO tags (name, category, rating) VALUES ($1, $2::tag_category_enum, $3::rating_enum) \
         ON CONFLICT (name) DO UPDATE SET category = EXCLUDED.category, rating = EXCLUDED.rating \
         RETURNING id, name, category::text AS category, rating::text AS rating, post_count",
    )
    .bind(name)
    .bind(category)
    .bind(rating_value)
    .fetch_one(state.pool()?)
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(TagResponse::from(tag))?),
    ))
}

#[derive(Debug, Deserialize)]
struct TagUpdate {
    category: Option<String>,
    rating: Option<String>,
}

async fn update_tag(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(payload): Query<TagUpdate>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    let category = payload
        .category
        .as_deref()
        .map(crate::media::normalize_category)
        .transpose()?;
    // "none" clears the rating; the enum has no such value.
    let rating = match payload.rating.as_deref() {
        None => None,
        Some("none") => Some(None),
        Some(value) => Some(Some(crate::media::normalize_rating(value)?)),
    };
    let id = find_tag(&state, &name).await?.id;
    let tag = sqlx::query_as::<_, crate::models::Tag>(
        "UPDATE tags SET category = COALESCE($1::tag_category_enum, category), \
         rating = CASE WHEN $2 THEN $3::rating_enum ELSE rating END \
         WHERE id = $4 RETURNING id, name, category::text AS category, rating::text AS rating, post_count",
    )
    .bind(category)
    .bind(rating.is_some())
    .bind(rating.flatten())
    .bind(id)
    .fetch_optional(state.pool()?)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(Json(serde_json::to_value(TagResponse::from(tag))?))
}

async fn delete_tag(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<StatusCode> {
    require_write(&state, &headers, &uri).await?;
    let id = find_tag(&state, &name).await?.id;
    sqlx::query("DELETE FROM tags WHERE id = $1")
        .bind(id)
        .execute(state.pool()?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct BatchValidateRequest {
    names: Vec<String>,
}

async fn batch_validate(
    State(state): State<AppState>,
    Json(payload): Json<BatchValidateRequest>,
) -> AppResult<Json<serde_json::Value>> {
    let mut resolved = serde_json::Map::new();
    for name in payload.names {
        let normalized = name.trim().replace(' ', "_").to_lowercase();
        let tag = sqlx::query_as::<_, (String, String)>(
            "SELECT name, category::text FROM tags WHERE lower(name) = $1",
        )
        .bind(&normalized)
        .fetch_optional(state.pool()?)
        .await?;
        resolved.insert(
            name,
            tag.map(|(name, category)| json!({ "name": name, "category": category }))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    Ok(Json(json!({ "resolved": resolved })))
}

async fn search_related(
    State(state): State<AppState>,
    Query(query): Query<TagQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let parsed = crate::search::parse(query.q.as_deref().unwrap_or(""));
    let mut tags = Vec::new();
    for name in parsed.include_tags.iter().take(10) {
        let rows = sqlx::query_as::<_, (String, String, i32)>(
            "SELECT t.name, t.category::text, count(*)::int AS count FROM tags t \
             JOIN media_tags mt ON mt.tag_id = t.id \
             WHERE mt.media_id IN (SELECT mt2.media_id FROM media_tags mt2 JOIN tags t2 ON t2.id = mt2.tag_id WHERE lower(t2.name) = $1) \
             AND lower(t.name) <> $1 GROUP BY t.id ORDER BY count DESC LIMIT $2",
        )
        .bind(name)
        .bind(query.limit.unwrap_or(20).clamp(1, 100))
        .fetch_all(state.pool()?)
        .await?;
        for (name, category, count) in rows {
            tags.push(json!({ "name": name, "category": category, "count": count }));
        }
    }
    tags.sort_by_key(|item| Reverse(item["count"].as_i64().unwrap_or(0)));
    tags.truncate(query.limit.unwrap_or(20).clamp(1, 100) as usize);
    Ok(Json(json!(tags)))
}

async fn list_aliases(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Response> {
    let pool = state.pool()?;
    let rev = db::catalog_revision(pool).await?;
    let key = "tag-aliases";
    if let Some(cached) = state.inner.caches.get(rev, key).await {
        return Ok(cached.respond(&headers).await);
    }
    let rows = sqlx::query_as::<_, (i64, String, i64, String)>(
        "SELECT a.id, a.alias_name, a.target_tag_id, t.name FROM tag_aliases a JOIN tags t ON t.id = a.target_tag_id ORDER BY lower(a.alias_name)",
    )
    .fetch_all(pool)
    .await?;
    let items = rows.into_iter().map(|(id, alias_name, target_tag_id, target_name)| json!({
        "id": id, "alias_name": alias_name, "target_tag_id": target_tag_id, "target_name": target_name
    })).collect::<Vec<_>>();
    let body = serde_json::to_vec(&json!({ "items": items }))?;
    let tag = crate::cache::etag(rev, key);
    state
        .inner
        .caches
        .insert(rev, key.to_string(), tag, body)
        .await;
    let cached = state
        .inner
        .caches
        .get(rev, key)
        .await
        .ok_or_else(|| AppError::Internal("response cache lost an insert".into()))?;
    Ok(cached.respond(&headers).await)
}

#[derive(Debug, Deserialize)]
struct AliasCreate {
    alias_name: String,
    target_tag_id: i64,
}

async fn create_alias(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<AliasCreate>,
) -> AppResult<(StatusCode, Json<serde_json::Value>)> {
    require_write(&state, &headers, &uri).await?;
    let row = sqlx::query_as::<_, (i64,)>(
        "INSERT INTO tag_aliases (alias_name, target_tag_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(payload.alias_name.trim().replace(' ', "_").to_lowercase())
    .bind(payload.target_tag_id)
    .fetch_one(state.pool()?)
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": row.0 }))))
}

async fn delete_alias(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<StatusCode> {
    require_write(&state, &headers, &uri).await?;
    sqlx::query("DELETE FROM tag_aliases WHERE id = $1")
        .bind(id)
        .execute(state.pool()?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
