use crate::auth::require_write;
use crate::db;
use crate::error::{AppError, AppResult};
use crate::media::load_tags_for_response;
use crate::models::{
    AlbumCreate, AlbumListResponse, AlbumResponse, AlbumUpdate, ListResponse, MediaIds,
};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_albums).post(create_album))
        .route("/autocomplete", get(autocomplete_albums))
        .route("/tree", get(tree))
        .route("/stats", get(stats))
        .route("/reorder", axum::routing::put(reorder_albums))
        .route(
            "/{id}",
            get(get_album).put(update_album).delete(delete_album),
        )
        .route("/{id}/parents", get(album_parents))
        .route("/{id}/children", get(album_children))
        .route("/{id}/contents", get(album_contents))
        .route("/{id}/tags", get(album_tags))
        .route(
            "/{id}/sub-albums/reorder",
            axum::routing::put(reorder_sub_albums),
        )
        .route(
            "/{id}/media/reorder",
            axum::routing::put(reorder_album_media),
        )
        .route(
            "/{id}/media",
            get(album_media)
                .post(add_album_media)
                .delete(remove_album_media),
        )
        .route("/{id}/media/{media_id}", delete(remove_one_media))
}

#[derive(Debug, Deserialize)]
struct AlbumQuery {
    page: Option<i64>,
    limit: Option<i64>,
    #[serde(default)]
    root_only: bool,
    q: Option<String>,
}

async fn list_albums(
    State(state): State<AppState>,
    Query(query): Query<AlbumQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let page = query.page.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let (albums, total) = db::list_albums(state.pool()?, query.root_only, page, limit).await?;
    let ids = albums.iter().map(|album| album.id).collect::<Vec<_>>();
    let thumbnails = db::album_thumbnails_batch(state.pool()?, &ids).await?;
    let mut items = Vec::new();
    for album in albums {
        if let Some(search) = query.q.as_deref() {
            if !album.name.to_lowercase().contains(&search.to_lowercase()) {
                continue;
            }
        }
        let (paths, ratings): (Vec<_>, Vec<_>) = thumbnails
            .get(&album.id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .unzip();
        items.push(AlbumListResponse {
            id: album.id,
            name: album.name,
            last_modified: album.last_modified,
            thumbnail_paths: paths,
            thumbnail_ratings: ratings,
            rating: album.cached_rating,
            media_count: album.cached_media_count,
            parent_path: None,
        });
    }
    let pages = ((total + limit - 1) / limit).max(1);
    let response = ListResponse {
        items,
        total,
        unfiltered_total: total,
        page,
        pages,
    };
    Ok(Json(serde_json::to_value(response)?))
}

async fn autocomplete_albums(
    State(state): State<AppState>,
    Query(query): Query<AlbumQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let albums = sqlx::query_as::<_, crate::models::Album>(
        "SELECT id, name, created_at, updated_at, last_modified, cached_rating::text, cached_media_count, \
         cached_direct_media_count, sort_position, default_sort, default_order FROM albums \
         WHERE lower(name) LIKE '%' || lower($1) || '%' ORDER BY lower(name) LIMIT $2",
    )
    .bind(query.q.unwrap_or_default())
    .bind(query.limit.unwrap_or(20).clamp(1, 100))
    .fetch_all(state.pool()?)
    .await?;
    let items = albums.into_iter().map(|album| json!({
        "id": album.id, "name": album.name, "parent_path": null, "media_count": album.cached_media_count, "rating": album.cached_rating
    })).collect::<Vec<_>>();
    Ok(Json(json!(items)))
}

/// True when making `parent` the parent of `child` would close a cycle.
async fn would_create_cycle(pool: &sqlx::PgPool, parent: i64, child: i64) -> AppResult<bool> {
    if parent == child {
        return Ok(true);
    }
    let mut pending = vec![parent];
    let mut visited = std::collections::HashSet::new();
    let mut depth = 0usize;
    while let Some(id) = pending.pop() {
        if depth > 1000 || !visited.insert(id) {
            continue;
        }
        depth += 1;
        if id == child {
            return Ok(true);
        }
        let children = sqlx::query_scalar::<_, i64>(
            "SELECT child_album_id FROM album_hierarchy WHERE parent_album_id = $1",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        pending.extend(children);
    }
    Ok(false)
}

async fn album_parents(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let rows = sqlx::query_as::<_, (i64, String)>(
        "WITH RECURSIVE ancestors AS (SELECT h.parent_album_id, a.name, 1 AS depth FROM album_hierarchy h JOIN albums a ON a.id = h.parent_album_id WHERE h.child_album_id = $1 \
         UNION ALL SELECT h.parent_album_id, a.name, x.depth + 1 FROM album_hierarchy h JOIN albums a ON a.id = h.parent_album_id JOIN ancestors x ON x.parent_album_id = h.child_album_id WHERE x.depth < 64) \
         SELECT parent_album_id, name FROM ancestors",
    )
    .bind(id).fetch_all(state.pool()?).await?;
    let parents = rows
        .into_iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect::<Vec<_>>();
    Ok(Json(json!({ "parents": parents })))
}

async fn album_children(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let rows = sqlx::query_as::<_, crate::models::Album>(
        "SELECT a.id, a.name, a.created_at, a.updated_at, a.last_modified, a.cached_rating::text, a.cached_media_count, \
         a.cached_direct_media_count, a.sort_position, a.default_sort, a.default_order FROM albums a \
         JOIN album_hierarchy h ON h.child_album_id = a.id WHERE h.parent_album_id = $1 ORDER BY h.sort_position NULLS LAST, lower(a.name)",
    )
    .bind(id).fetch_all(state.pool()?).await?;
    let items = rows.into_iter().map(|album| json!({
        "id": album.id, "name": album.name, "last_modified": album.last_modified, "thumbnail_paths": [], "thumbnail_ratings": [],
        "rating": album.cached_rating, "media_count": album.cached_media_count, "parent_path": null
    })).collect::<Vec<_>>();
    Ok(Json(json!(items)))
}

async fn album_contents(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<AlbumQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let page = query.page.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let (media, total_media) = db::album_media(state.pool()?, id, page, limit).await?;
    let media = load_tags_for_response(state.pool()?, media).await?;
    let child_rows = sqlx::query_as::<_, (i64, String, i32, String)>(
        "SELECT a.id, a.name, a.cached_media_count, a.cached_rating::text FROM albums a JOIN album_hierarchy h ON h.child_album_id = a.id WHERE h.parent_album_id = $1",
    ).bind(id).fetch_all(state.pool()?).await?;
    let albums = child_rows.into_iter().map(|(id, name, media_count, rating)| json!({
        "id": id, "name": name, "last_modified": chrono::Utc::now(), "thumbnail_paths": [], "thumbnail_ratings": [], "rating": rating, "media_count": media_count, "parent_path": null
    })).collect::<Vec<_>>();
    Ok(Json(json!({
        "media": media, "albums": albums, "total_media": total_media, "unfiltered_total_media": total_media,
        "unfiltered_total_albums": albums.len(), "page": page, "limit": limit, "pages": ((total_media + limit - 1) / limit).max(1)
    })))
}

async fn album_tags(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<AlbumQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let rows = sqlx::query_as::<_, (i64, String, String, Option<String>, i64)>(
        "SELECT t.id, t.name, t.category::text, t.rating::text, count(*) FROM album_media am JOIN media_tags mt ON mt.media_id = am.media_id \
         JOIN tags t ON t.id = mt.tag_id WHERE am.album_id = $1 GROUP BY t.id ORDER BY count(*) DESC LIMIT $2",
    ).bind(id).bind(query.limit.unwrap_or(50).clamp(1, 200)).fetch_all(state.pool()?).await?;
    let tags = rows.into_iter().map(|(id, name, category, rating, count)| json!({
        "id": id, "name": name, "category": category, "rating": rating.unwrap_or_else(|| "none".into()), "count": count
    })).collect::<Vec<_>>();
    Ok(Json(json!({ "tags": tags })))
}

async fn get_album(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    let album = db::find_album(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let children_count = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM album_hierarchy WHERE parent_album_id = $1",
    )
    .bind(id)
    .fetch_one(state.pool()?)
    .await? as i32;
    let parent_ids = sqlx::query_scalar::<_, i64>(
        "SELECT parent_album_id FROM album_hierarchy WHERE child_album_id = $1",
    )
    .bind(id)
    .fetch_all(state.pool()?)
    .await?;
    let response = AlbumResponse {
        id: album.id,
        name: album.name,
        created_at: album.created_at,
        updated_at: album.updated_at,
        last_modified: album.last_modified,
        rating: album.cached_rating,
        media_count: album.cached_media_count,
        children_count,
        parent_ids,
        default_sort: album.default_sort,
        default_order: album.default_order,
    };
    Ok(Json(serde_json::to_value(response)?))
}

async fn create_album(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<AlbumCreate>,
) -> AppResult<(StatusCode, Json<serde_json::Value>)> {
    require_write(&state, &headers, &uri).await?;
    let name = payload.name.trim();
    if name.is_empty() || name.len() > 255 {
        return Err(AppError::BadRequest("Invalid album name".into()));
    }
    let album = db::create_album(state.pool()?, name, payload.parent_album_id).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": album.id, "name": album.name })),
    ))
}

async fn update_album(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<AlbumUpdate>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    if let Some(parent_id) = payload.parent_album_id {
        if would_create_cycle(state.pool()?, parent_id, id).await? {
            return Err(AppError::BadRequest(
                "An album cannot be its own parent or an ancestor of itself".into(),
            ));
        }
        sqlx::query("DELETE FROM album_hierarchy WHERE child_album_id = $1")
            .bind(id)
            .execute(state.pool()?)
            .await?;
        sqlx::query(
            "INSERT INTO album_hierarchy (parent_album_id, child_album_id) VALUES ($1, $2)",
        )
        .bind(parent_id)
        .bind(id)
        .execute(state.pool()?)
        .await?;
    }
    sqlx::query(
        "UPDATE albums SET name = COALESCE($1, name), default_sort = COALESCE($2, default_sort), \
         default_order = COALESCE($3, default_order), updated_at = now(), last_modified = now() WHERE id = $4",
    )
    .bind(payload.name)
    .bind(payload.default_sort)
    .bind(payload.default_order)
    .bind(id)
    .execute(state.pool()?)
    .await?;
    Ok(Json(json!({ "status": "success" })))
}

async fn delete_album(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<StatusCode> {
    require_write(&state, &headers, &uri).await?;
    sqlx::query("DELETE FROM albums WHERE id = $1")
        .bind(id)
        .execute(state.pool()?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn album_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<AlbumQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let page = query.page.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let (media, total) = db::album_media(state.pool()?, id, page, limit).await?;
    let items = load_tags_for_response(state.pool()?, media).await?;
    let pages = ((total + limit - 1) / limit).max(1);
    let response = ListResponse {
        items,
        total,
        unfiltered_total: total,
        page,
        pages,
    };
    Ok(Json(serde_json::to_value(response)?))
}

async fn add_album_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<MediaIds>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    let count = payload.media_ids.len();
    for media_id in payload.media_ids {
        db::add_media_to_album(state.pool()?, id, media_id).await?;
    }
    Ok(Json(
        json!({ "message": format!("Added {count} media item(s) to album") }),
    ))
}

async fn remove_album_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<MediaIds>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    sqlx::query("DELETE FROM album_media WHERE album_id = $1 AND media_id = ANY($2)")
        .bind(id)
        .bind(payload.media_ids)
        .execute(state.pool()?)
        .await?;
    db::refresh_album_counts(state.pool()?, id).await?;
    Ok(Json(json!({ "message": "Media removed from album" })))
}

async fn remove_one_media(
    State(state): State<AppState>,
    Path((id, media_id)): Path<(i64, i64)>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<StatusCode> {
    require_write(&state, &headers, &uri).await?;
    sqlx::query("DELETE FROM album_media WHERE album_id = $1 AND media_id = $2")
        .bind(id)
        .bind(media_id)
        .execute(state.pool()?)
        .await?;
    db::refresh_album_counts(state.pool()?, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn tree(State(state): State<AppState>) -> AppResult<Json<serde_json::Value>> {
    let rows = sqlx::query_as::<_, (i64, String, Option<i64>, i32, i32, i32, String)>(
        "SELECT a.id, a.name, h.parent_album_id, a.cached_media_count, a.cached_direct_media_count, \
         (SELECT count(*) FROM album_hierarchy h2 WHERE h2.parent_album_id = a.id)::int, a.cached_rating::text \
         FROM albums a LEFT JOIN album_hierarchy h ON h.child_album_id = a.id ORDER BY lower(a.name)",
    )
    .fetch_all(state.pool()?)
    .await?;
    let items = rows.into_iter().map(|(id, name, parent_id, media_count, direct_media_count, children_count, rating)| json!({
        "id": id, "name": name, "parent_id": parent_id, "media_count": media_count,
        "direct_media_count": direct_media_count, "children_count": children_count, "rating": rating
    })).collect::<Vec<_>>();
    Ok(Json(json!({ "items": items })))
}

async fn stats(State(state): State<AppState>) -> AppResult<Json<serde_json::Value>> {
    let total = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM albums")
        .fetch_one(state.pool()?)
        .await?;
    let roots = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM albums a WHERE NOT EXISTS (SELECT 1 FROM album_hierarchy h WHERE h.child_album_id = a.id)").fetch_one(state.pool()?).await?;
    let media = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM album_media")
        .fetch_one(state.pool()?)
        .await?;
    Ok(Json(
        json!({ "total_albums": total, "root_albums": roots, "total_media_in_albums": media }),
    ))
}

#[derive(Debug, Deserialize)]
struct ReorderRequest {
    album_ids: Vec<i64>,
}

async fn reorder_albums(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<ReorderRequest>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    for (position, id) in payload.album_ids.into_iter().enumerate() {
        sqlx::query("UPDATE albums SET sort_position = $1 WHERE id = $2")
            .bind(position as i32)
            .bind(id)
            .execute(state.pool()?)
            .await?;
    }
    Ok(Json(json!({ "message": "Album order updated" })))
}

#[derive(Debug, Deserialize)]
struct ReorderSubAlbums {
    album_ids: Vec<i64>,
}

async fn reorder_sub_albums(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<ReorderSubAlbums>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    for (position, child_id) in payload.album_ids.into_iter().enumerate() {
        sqlx::query(
            "UPDATE album_hierarchy SET sort_position = $1 \
             WHERE parent_album_id = $2 AND child_album_id = $3",
        )
        .bind(position as i32)
        .bind(id)
        .bind(child_id)
        .execute(state.pool()?)
        .await?;
    }
    Ok(Json(json!({ "message": "Sub-album order updated" })))
}

async fn reorder_album_media(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<MediaIds>,
) -> AppResult<Json<serde_json::Value>> {
    require_write(&state, &headers, &uri).await?;
    for (position, media_id) in payload.media_ids.into_iter().enumerate() {
        sqlx::query(
            "UPDATE album_media SET sort_position = $1 WHERE album_id = $2 AND media_id = $3",
        )
        .bind(position as i32)
        .bind(id)
        .bind(media_id)
        .execute(state.pool()?)
        .await?;
    }
    Ok(Json(json!({ "message": "Album media order updated" })))
}
