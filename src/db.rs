use crate::error::AppResult;
use crate::models::{AdjacentMedia, Album, Media, Tag, User};
use crate::settings::Settings;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, QueryBuilder};

pub async fn connect(database_url: &str) -> AppResult<PgPool> {
    // Postgres may still be starting when this container first boots (Quadlet
    // only guarantees the container was created, not that it accepts queries).
    let max_connections = std::env::var("DB_MAX_CONNECTIONS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let acquire_timeout = std::env::var("DB_ACQUIRE_TIMEOUT_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(10);
    let mut last_error = None;
    for _ in 0..30 {
        match PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(std::time::Duration::from_secs(acquire_timeout))
            .connect(database_url)
            .await
        {
            Ok(pool) => {
                sqlx::migrate!("./migrations").run(&pool).await?;
                return Ok(pool);
            }
            Err(error) => {
                last_error = Some(error);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
    Err(last_error
        .expect("retry loop always records an error")
        .into())
}

pub async fn is_onboarded(pool: &PgPool) -> AppResult<bool> {
    let exists = sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM users)")
        .fetch_one(pool)
        .await?;
    Ok(exists)
}

/// Monotonic revision of the catalog, maintained by triggers on every table
/// whose contents can appear in a cached response.
pub async fn catalog_revision(pool: &PgPool) -> AppResult<i64> {
    let rev = sqlx::query_scalar::<_, i64>("SELECT rev FROM catalog_revision")
        .fetch_one(pool)
        .await?;
    Ok(rev)
}

pub async fn create_user(pool: &PgPool, username: &str, password_hash: &str) -> AppResult<User> {
    let user = sqlx::query_as::<_, User>(
        "INSERT INTO users (username, password_hash) VALUES ($1, $2) RETURNING id, username, password_hash, token_version",
    )
    .bind(username)
    .bind(password_hash)
    .fetch_one(pool)
    .await?;
    Ok(user)
}

pub async fn find_user_by_username(pool: &PgPool, username: &str) -> AppResult<Option<User>> {
    Ok(sqlx::query_as::<_, User>(
        "SELECT id, username, password_hash, token_version FROM users WHERE username = $1",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?)
}

pub async fn load_settings(pool: &PgPool) -> AppResult<Settings> {
    let data =
        sqlx::query_scalar::<_, serde_json::Value>("SELECT data FROM app_settings WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    match data {
        Some(value) => Ok(serde_json::from_value(value)?),
        None => {
            let settings = Settings::default();
            save_settings(pool, &settings).await?;
            Ok(settings)
        }
    }
}

pub async fn save_settings(pool: &PgPool, settings: &Settings) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO app_settings (id, data, updated_at) VALUES (1, $1, now()) \
         ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data, updated_at = now()",
    )
    .bind(serde_json::to_value(settings)?)
    .execute(pool)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn list_media(
    pool: &PgPool,
    include_tags: &[String],
    exclude_tags: &[String],
    ratings: &[String],
    sort: &str,
    order: &str,
    page: i64,
    limit: i64,
    search: Option<&str>,
) -> AppResult<(Vec<Media>, i64)> {
    let mut count_query = QueryBuilder::<Postgres>::new("SELECT count(*) FROM media m WHERE 1=1");
    let mut query = QueryBuilder::<Postgres>::new(
        "SELECT m.id, m.filename, m.path, m.transcoded_path, m.thumbnail_path, m.hash, \
         m.file_type::text AS file_type, m.mime_type, m.file_size, m.width, m.height, m.duration, \
         m.rating::text AS rating, m.star_rating, m.uploaded_at, m.custom_date, m.is_shared, m.share_uuid, \
         m.share_ai_metadata, m.share_language, m.source, m.description, m.parent_id, \
         m.parent_sort_position FROM media m WHERE 1=1",
    );

    for tag in include_tags {
        count_query.push(" AND EXISTS (SELECT 1 FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND lower(t.name) = ");
        count_query.push_bind(tag.to_lowercase()).push(")");
        query.push(" AND EXISTS (SELECT 1 FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND lower(t.name) = ");
        query.push_bind(tag.to_lowercase()).push(")");
    }
    for tag in exclude_tags {
        count_query.push(" AND NOT EXISTS (SELECT 1 FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND lower(t.name) = ");
        count_query.push_bind(tag.to_lowercase()).push(")");
        query.push(" AND NOT EXISTS (SELECT 1 FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND lower(t.name) = ");
        query.push_bind(tag.to_lowercase()).push(")");
    }
    if !ratings.is_empty() {
        count_query
            .push(" AND m.rating = ANY(")
            .push_bind(ratings)
            .push("::rating_enum[])");
        query
            .push(" AND m.rating = ANY(")
            .push_bind(ratings)
            .push("::rating_enum[])");
    }
    if let Some(search) = search.map(str::trim).filter(|value| !value.is_empty()) {
        let pattern = format!("%{search}%");
        count_query
            .push(" AND m.filename ILIKE ")
            .push_bind(pattern.clone());
        query.push(" AND m.filename ILIKE ").push_bind(pattern);
    }

    let total = count_query
        .build_query_scalar::<i64>()
        .fetch_one(pool)
        .await?;
    let sort_column = match sort {
        "filename" => "m.filename",
        "file_size" => "m.file_size",
        "file_type" => "m.file_type",
        "custom_date" => "m.custom_date",
        "rating" => "m.rating",
        "star_rating" => "m.star_rating",
        "id" => "m.id",
        _ => "m.uploaded_at",
    };
    let direction = if order.eq_ignore_ascii_case("asc") {
        "ASC"
    } else {
        "DESC"
    };
    query
        .push(" ORDER BY ")
        .push(sort_column)
        .push(" ")
        .push(direction)
        .push(", m.id DESC");
    query
        .push(" LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind((page - 1).max(0) * limit);
    let media = query.build_query_as::<Media>().fetch_all(pool).await?;
    Ok((media, total))
}

pub async fn random_media(pool: &PgPool, ratings: &[String]) -> AppResult<Option<Media>> {
    let mut query = QueryBuilder::<Postgres>::new(
        "SELECT m.id, m.filename, m.path, m.transcoded_path, m.thumbnail_path, m.hash, \
         m.file_type::text AS file_type, m.mime_type, m.file_size, m.width, m.height, m.duration, \
         m.rating::text AS rating, m.star_rating, m.uploaded_at, m.custom_date, m.is_shared, m.share_uuid, \
         m.share_ai_metadata, m.share_language, m.source, m.description, m.parent_id, \
         m.parent_sort_position FROM media m WHERE 1=1",
    );
    if !ratings.is_empty() {
        query
            .push(" AND m.rating = ANY(")
            .push_bind(ratings)
            .push("::rating_enum[])");
    }
    query.push(" ORDER BY random() LIMIT 1");
    Ok(query.build_query_as::<Media>().fetch_optional(pool).await?)
}

pub async fn find_media_by_hash(pool: &PgPool, hash: &str) -> AppResult<Option<Media>> {
    Ok(sqlx::query_as::<_, Media>(
        "SELECT id, filename, path, transcoded_path, thumbnail_path, hash, file_type::text AS file_type, \
         mime_type, file_size, width, height, duration, rating::text AS rating, star_rating, uploaded_at, custom_date, \
         is_shared, share_uuid, share_ai_metadata, share_language, source, description, parent_id, \
         parent_sort_position FROM media WHERE hash = $1",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await?)
}

pub async fn find_media(pool: &PgPool, id: i64) -> AppResult<Option<Media>> {
    Ok(sqlx::query_as::<_, Media>(
        "SELECT id, filename, path, transcoded_path, thumbnail_path, hash, file_type::text AS file_type, \
         mime_type, file_size, width, height, duration, rating::text AS rating, star_rating, uploaded_at, custom_date, \
         is_shared, share_uuid, share_ai_metadata, share_language, source, description, parent_id, \
         parent_sort_position FROM media WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

pub async fn find_shared_media(pool: &PgPool, share_uuid: uuid::Uuid) -> AppResult<Option<Media>> {
    Ok(sqlx::query_as::<_, Media>(
        "SELECT id, filename, path, transcoded_path, thumbnail_path, hash, file_type::text AS file_type, \
         mime_type, file_size, width, height, duration, rating::text AS rating, star_rating, uploaded_at, custom_date, \
         is_shared, share_uuid, share_ai_metadata, share_language, source, description, parent_id, \
         parent_sort_position FROM media WHERE share_uuid = $1 AND is_shared = true",
    )
    .bind(share_uuid)
    .fetch_optional(pool)
    .await?)
}

pub async fn media_tags(pool: &PgPool, media_id: i64) -> AppResult<Vec<Tag>> {
    Ok(sqlx::query_as::<_, Tag>(
        "SELECT t.id, t.name, t.category::text AS category, t.rating::text AS rating, t.post_count \
         FROM tags t JOIN media_tags mt ON mt.tag_id = t.id WHERE mt.media_id = $1 \
         ORDER BY t.category, lower(t.name)",
    )
    .bind(media_id)
    .fetch_all(pool)
    .await?)
}

pub async fn tags_for_media_ids(
    pool: &PgPool,
    media_ids: &[i64],
) -> AppResult<std::collections::HashMap<i64, Vec<Tag>>> {
    let mut map = std::collections::HashMap::new();
    if media_ids.is_empty() {
        return Ok(map);
    }
    let rows = sqlx::query_as::<_, (i64, i64, String, String, Option<String>, i32)>(
        "SELECT mt.media_id, t.id, t.name, t.category::text, t.rating::text, t.post_count \
         FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = ANY($1) \
         ORDER BY mt.media_id, t.category, lower(t.name)",
    )
    .bind(media_ids)
    .fetch_all(pool)
    .await?;
    for (media_id, id, name, category, rating, post_count) in rows {
        map.entry(media_id).or_insert_with(Vec::new).push(Tag {
            id,
            name,
            category,
            rating,
            post_count,
        });
    }
    Ok(map)
}

pub async fn has_children(pool: &PgPool, media_id: i64) -> AppResult<bool> {
    Ok(
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM media WHERE parent_id = $1)")
            .bind(media_id)
            .fetch_one(pool)
            .await?,
    )
}

pub async fn list_tags(
    pool: &PgPool,
    search: Option<&str>,
    page: i64,
    limit: i64,
) -> AppResult<(Vec<Tag>, i64)> {
    let search = search.unwrap_or("").trim();
    let offset = (page - 1).max(0) * limit;
    if search.is_empty() {
        let total = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tags")
            .fetch_one(pool)
            .await?;
        let tags = sqlx::query_as::<_, Tag>(
            "SELECT id, name, category::text AS category, rating::text AS rating, post_count FROM tags \
             ORDER BY post_count DESC, lower(name) LIMIT $1 OFFSET $2",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
        return Ok((tags, total));
    }
    // Keep the pattern as a bound parameter and avoid the `$1 = '' OR ...`
    // form so the trigram index can serve both the count and the page.
    let pattern = format!("%{}%", search.to_lowercase());
    let total = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tags WHERE lower(name) LIKE $1")
        .bind(&pattern)
        .fetch_one(pool)
        .await?;
    let tags = sqlx::query_as::<_, Tag>(
        "SELECT id, name, category::text AS category, rating::text AS rating, post_count FROM tags \
         WHERE lower(name) LIKE $1 ORDER BY post_count DESC, lower(name) LIMIT $2 OFFSET $3",
    )
    .bind(&pattern)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((tags, total))
}

pub async fn autocomplete_tags(pool: &PgPool, search: &str, limit: i64) -> AppResult<Vec<Tag>> {
    Ok(sqlx::query_as::<_, Tag>(
        "SELECT id, name, category::text AS category, rating::text AS rating, post_count FROM tags \
         WHERE lower(name) LIKE '%' || lower($1) || '%' ORDER BY post_count DESC, lower(name) LIMIT $2",
    )
    .bind(search)
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await?)
}

pub async fn get_or_create_tags(pool: &PgPool, names: &[String]) -> AppResult<Vec<Tag>> {
    let mut result = Vec::new();
    for raw in names {
        let name = raw.trim().replace(' ', "_");
        if name.is_empty()
            || name
                .chars()
                .any(|ch| matches!(ch, '<' | '>') || ch.is_control())
        {
            continue;
        }
        let (category, name) = split_category(&name);
        let tag = sqlx::query_as::<_, Tag>(
            "INSERT INTO tags (name, category) VALUES ($1, $2::tag_category_enum) \
             ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id, name, category::text AS category, rating::text AS rating, post_count",
        )
        .bind(&name)
        .bind(category)
        .fetch_one(pool)
        .await?;
        result.push(tag);
    }
    Ok(result)
}

pub fn split_category(name: &str) -> (&'static str, String) {
    for prefix in ["artist", "character", "copyright", "meta", "general"] {
        let marker = format!("{prefix}:");
        if let Some(value) = name.strip_prefix(&marker) {
            return (prefix, value.to_string());
        }
    }
    ("general", name.to_string())
}

pub async fn set_media_tags(pool: &PgPool, media_id: i64, names: &[String]) -> AppResult<Vec<Tag>> {
    let tags = get_or_create_tags(pool, names).await?;
    let mut tx = pool.begin().await?;
    let old_tag_ids =
        sqlx::query_scalar::<_, i64>("SELECT tag_id FROM media_tags WHERE media_id = $1")
            .bind(media_id)
            .fetch_all(&mut *tx)
            .await?;
    sqlx::query("DELETE FROM media_tags WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *tx)
        .await?;
    for tag in &tags {
        sqlx::query(
            "INSERT INTO media_tags (media_id, tag_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(media_id)
        .bind(tag.id)
        .execute(&mut *tx)
        .await?;
    }
    let mut affected = old_tag_ids;
    affected.extend(tags.iter().map(|tag| tag.id));
    affected.sort_unstable();
    affected.dedup();
    sqlx::query(
        "UPDATE tags SET post_count = (SELECT count(*) FROM media_tags WHERE tag_id = tags.id) \
         WHERE id = ANY($1)",
    )
    .bind(affected)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(tags)
}

pub async fn list_albums(
    pool: &PgPool,
    root_only: bool,
    page: i64,
    limit: i64,
) -> AppResult<(Vec<Album>, i64)> {
    let total = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM albums a WHERE NOT $1 OR NOT EXISTS (SELECT 1 FROM album_hierarchy h WHERE h.child_album_id = a.id)",
    )
    .bind(root_only)
    .fetch_one(pool)
    .await?;
    let albums = sqlx::query_as::<_, Album>(
        "SELECT a.id, a.name, a.created_at, a.updated_at, a.last_modified, a.cached_rating::text, \
         a.cached_media_count, a.cached_direct_media_count, a.sort_position, a.default_sort, a.default_order \
         FROM albums a WHERE NOT $1 OR NOT EXISTS (SELECT 1 FROM album_hierarchy h WHERE h.child_album_id = a.id) \
         ORDER BY a.sort_position NULLS LAST, a.last_modified DESC LIMIT $2 OFFSET $3",
    )
    .bind(root_only)
    .bind(limit)
    .bind((page - 1).max(0) * limit)
    .fetch_all(pool)
    .await?;
    Ok((albums, total))
}

pub async fn find_album(pool: &PgPool, id: i64) -> AppResult<Option<Album>> {
    Ok(sqlx::query_as::<_, Album>(
        "SELECT id, name, created_at, updated_at, last_modified, cached_rating::text, cached_media_count, \
         cached_direct_media_count, sort_position, default_sort, default_order FROM albums WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

pub async fn album_thumbnails_batch(
    pool: &PgPool,
    album_ids: &[i64],
) -> AppResult<std::collections::HashMap<i64, Vec<(String, String)>>> {
    let rows = sqlx::query_as::<_, (i64, Option<String>, Option<String>)>(
        "SELECT a.id, t.path, t.rating FROM unnest($1::bigint[]) AS a(id) \
         LEFT JOIN LATERAL (SELECT '/api/media/' || m.id || '/thumbnail' AS path, m.rating::text AS rating \
             FROM album_media am JOIN media m ON m.id = am.media_id \
             WHERE am.album_id = a.id AND m.thumbnail_path IS NOT NULL \
             ORDER BY am.added_at DESC LIMIT 4) AS t ON true",
    )
    .bind(album_ids)
    .fetch_all(pool)
    .await?;
    let mut result = std::collections::HashMap::new();
    for (id, path, rating) in rows {
        if let (Some(path), Some(rating)) = (path, rating) {
            result
                .entry(id)
                .or_insert_with(Vec::new)
                .push((path, rating));
        }
    }
    Ok(result)
}

pub async fn create_album(
    pool: &PgPool,
    name: &str,
    parent_album_id: Option<i64>,
) -> AppResult<Album> {
    let mut tx = pool.begin().await?;
    let album = sqlx::query_as::<_, Album>(
        "INSERT INTO albums (name) VALUES ($1) RETURNING id, name, created_at, updated_at, last_modified, \
         cached_rating::text, cached_media_count, cached_direct_media_count, sort_position, default_sort, default_order",
    )
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(parent_id) = parent_album_id {
        sqlx::query(
            "INSERT INTO album_hierarchy (parent_album_id, child_album_id) VALUES ($1, $2)",
        )
        .bind(parent_id)
        .bind(album.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(album)
}

pub async fn album_media(
    pool: &PgPool,
    album_id: i64,
    page: i64,
    limit: i64,
) -> AppResult<(Vec<Media>, i64)> {
    let total =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM album_media WHERE album_id = $1")
            .bind(album_id)
            .fetch_one(pool)
            .await?;
    let media = sqlx::query_as::<_, Media>(
        "SELECT m.id, m.filename, m.path, m.transcoded_path, m.thumbnail_path, m.hash, \
         m.file_type::text AS file_type, m.mime_type, m.file_size, m.width, m.height, m.duration, \
         m.rating::text AS rating, m.star_rating, m.uploaded_at, m.custom_date, m.is_shared, m.share_uuid, \
         m.share_ai_metadata, m.share_language, m.source, m.description, m.parent_id, \
         m.parent_sort_position FROM album_media am JOIN media m ON m.id = am.media_id \
         WHERE am.album_id = $1 ORDER BY am.sort_position NULLS LAST, am.added_at DESC LIMIT $2 OFFSET $3",
    )
    .bind(album_id)
    .bind(limit)
    .bind((page - 1).max(0) * limit)
    .fetch_all(pool)
    .await?;
    Ok((media, total))
}

/// Previous/next media inside an album, following the album's own ordering.
pub async fn adjacent_in_album(
    pool: &PgPool,
    album_id: i64,
    id: i64,
    parents_only: bool,
) -> AppResult<Option<AdjacentMedia>> {
    Ok(sqlx::query_as::<_, AdjacentMedia>(
        "SELECT prev_id, prev_hash, prev_rating, next_id, next_hash, next_rating FROM (\
         SELECT m.id, m.hash, m.rating::text AS rating, \
         lag(m.id) OVER w AS prev_id, lag(m.hash) OVER w AS prev_hash, \
         lag(m.rating::text) OVER w AS prev_rating, \
         lead(m.id) OVER w AS next_id, lead(m.hash) OVER w AS next_hash, \
         lead(m.rating::text) OVER w AS next_rating \
         FROM album_media am JOIN media m ON m.id = am.media_id \
         WHERE am.album_id = $1 AND (NOT $3 OR m.parent_id IS NULL) \
         WINDOW w AS (ORDER BY am.sort_position NULLS LAST, am.added_at DESC, am.media_id DESC)\
         ) neighbours WHERE neighbours.id = $2",
    )
    .bind(album_id)
    .bind(id)
    .bind(parents_only)
    .fetch_optional(pool)
    .await?)
}

pub async fn add_media_to_album(pool: &PgPool, album_id: i64, media_id: i64) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO album_media (album_id, media_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(album_id)
    .bind(media_id)
    .execute(pool)
    .await?;
    refresh_album_counts(pool, album_id).await?;
    Ok(())
}

pub async fn refresh_album_counts(pool: &PgPool, album_id: i64) -> AppResult<()> {
    sqlx::query(
        "UPDATE albums SET cached_media_count = (SELECT count(*) FROM album_media WHERE album_id = albums.id), \
         cached_direct_media_count = (SELECT count(*) FROM album_media WHERE album_id = albums.id), last_modified = now(), updated_at = now() WHERE id = $1",
    )
    .bind(album_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_media(pool: &PgPool, media_id: i64) -> AppResult<()> {
    let tag_ids = sqlx::query_scalar::<_, i64>("SELECT tag_id FROM media_tags WHERE media_id = $1")
        .bind(media_id)
        .fetch_all(pool)
        .await?;
    let album_ids =
        sqlx::query_scalar::<_, i64>("SELECT album_id FROM album_media WHERE media_id = $1")
            .bind(media_id)
            .fetch_all(pool)
            .await?;
    sqlx::query("DELETE FROM media WHERE id = $1")
        .bind(media_id)
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE tags SET post_count = (SELECT count(*) FROM media_tags WHERE tag_id = tags.id) WHERE id = ANY($1)",
    )
    .bind(tag_ids)
    .execute(pool)
    .await?;
    for album_id in album_ids {
        refresh_album_counts(pool, album_id).await?;
    }
    Ok(())
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    // Prefixes are the ones checked by split_category.
    const PREFIXES: [&str; 5] = ["artist", "character", "copyright", "meta", "general"];

    fn category_prefix() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            Just("artist"),
            Just("character"),
            Just("copyright"),
            Just("meta"),
            Just("general"),
        ]
    }

    fn remainder_text() -> impl Strategy<Value = String> {
        prop::collection::vec(b'a'..=b'z', 1..9)
            .prop_map(|bytes| bytes.into_iter().map(char::from).collect())
    }

    proptest! {
        #[test]
        fn exp_split_category_known_prefix_roundtrip(
            prefix in category_prefix(),
            remainder in remainder_text(),
        ) {
            let name = format!("{prefix}:{remainder}");
            let (category, stripped) = split_category(&name);
            prop_assert_eq!(category, prefix);
            prop_assert_eq!(format!("{category}:{stripped}"), name);
            prop_assert_eq!(stripped, remainder);
        }

        #[test]
        fn exp_split_category_arbitrary_never_panics(name in any::<String>()) {
            let (category, stripped) = split_category(&name);
            prop_assert!(PREFIXES.contains(&category));
            if category == "general" {
                prop_assert_eq!(stripped, name);
            } else {
                prop_assert_eq!(name, format!("{category}:{stripped}"));
            }
        }
    }
}
