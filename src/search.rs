use crate::db;
use crate::error::{AppError, AppResult};
use crate::media::load_tags_for_response;
use crate::models::{AdjacentMedia, ListResponse, Media, MediaResponse};
use crate::settings::Settings;
use crate::state::AppState;
use chrono::{DateTime, Duration as TimeDuration, NaiveDate, Utc};
use regex::Regex;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use std::sync::OnceLock;

/// Strict near-duplicate cutoff used by `similar_to_strict` and `-similar_to`.
/// The Python app reads this from its settings; the Rust app has no matching
/// setting, so the documented default is used.
const SIMILARITY_MAX_DISTANCE: i32 = 14;

#[derive(Debug, Clone, Default)]
pub struct ParsedQuery {
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub ratings: Vec<String>,
    pub file_types: Vec<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub page: Option<i64>,
    pub limit: Option<i64>,
    pub id: Option<i64>,
    pub parent: Option<ParentFilter>,
    pub canonical: String,
    /// Folded meta qualifiers: one entry per (key, negation), with every value
    /// from repeated qualifiers combined into `values` (OR semantics).
    pub meta: Vec<Qualifier>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qualifier {
    pub key: String,
    pub negated: bool,
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum ParentFilter {
    None,
    Any,
    Id(i64),
}

#[derive(Debug, Clone)]
struct Similarity {
    negated: bool,
    strict: bool,
    hexes: Vec<String>,
    ids: Vec<i64>,
    unresolved: bool,
}

#[derive(Debug, Clone)]
enum SqlValue {
    Int(i64),
    Float(f64),
    Date(NaiveDate),
    Timestamp(DateTime<Utc>),
}

#[derive(Debug, Clone)]
enum Bound {
    Eq(Vec<SqlValue>),
    Between(SqlValue, SqlValue),
    Ge(SqlValue),
    Gt(SqlValue),
    Le(SqlValue),
    Lt(SqlValue),
    Ne(SqlValue),
}

fn known_key(key: &str) -> bool {
    matches!(
        key,
        "rating"
            | "tagcount"
            | "gentags"
            | "arttags"
            | "chartags"
            | "copytags"
            | "metatags"
            | "id"
            | "width"
            | "height"
            | "duration"
            | "filesize"
            | "date"
            | "age"
            | "filetype"
            | "type"
            | "source"
            | "md5"
            | "hash"
            | "album"
            | "pool"
            | "album_tree"
            | "pool_tree"
            | "parent"
            | "child"
            | "custom_date"
            | "custom_age"
            | "filename"
            | "name"
            | "similar_to"
            | "similar_to_strict"
            | "sort"
            | "order"
            | "limit"
            | "page"
    )
}

fn push_meta(parsed: &mut ParsedQuery, key: &str, negated: bool, value: &str) {
    let split_similar = matches!(key, "similar_to" | "similar_to_strict");
    let mut parts = Vec::new();
    for raw in value.split(',') {
        if split_similar {
            for token in raw.split(|c: char| c == '[' || c == ']' || c.is_whitespace()) {
                if !token.is_empty() {
                    parts.push(token.to_owned());
                }
            }
        } else {
            let part = raw.trim();
            if !part.is_empty() && !parts.iter().any(|existing: &String| existing == part) {
                parts.push(part.to_owned());
            }
        }
    }
    if parts.is_empty() {
        return;
    }
    if let Some(entry) = parsed
        .meta
        .iter_mut()
        .find(|entry| entry.key == key && entry.negated == negated)
    {
        for part in parts {
            if !entry.values.contains(&part) {
                entry.values.push(part);
            }
        }
    } else {
        parsed.meta.push(Qualifier {
            key: key.to_owned(),
            negated,
            values: parts,
        });
    }
}

fn meta_values<'a>(parsed: &'a ParsedQuery, key: &str, negated: bool) -> Vec<&'a str> {
    parsed
        .meta
        .iter()
        .filter(|entry| entry.key == key && entry.negated == negated)
        .flat_map(|entry| entry.values.iter().map(String::as_str))
        .collect()
}

pub fn parse(query: &str) -> ParsedQuery {
    let token_regex = token_regex();
    let mut parsed = ParsedQuery::default();
    let mut canonical = Vec::new();
    for capture in token_regex.captures_iter(query) {
        let negated = capture
            .get(1)
            .is_some_and(|value| !value.as_str().is_empty());
        let qualifier = capture.get(2).map(|value| value.as_str().to_lowercase());
        let raw = capture
            .get(3)
            .map(|value| value.as_str())
            .unwrap_or("")
            .trim();
        if raw.is_empty() {
            continue;
        }
        let value = raw.trim_matches('"').to_lowercase();
        match qualifier.as_deref() {
            Some("sort" | "order") => {
                if !negated {
                    if qualifier.as_deref() == Some("sort") {
                        parsed.sort = Some(value);
                    } else {
                        parsed.order = Some(value);
                    }
                }
            }
            Some("limit") => {
                if !negated {
                    parsed.limit = value.parse().ok();
                }
            }
            Some("page") => {
                if !negated {
                    parsed.page = value.parse().ok();
                }
            }
            Some("id") => {
                if !negated && parsed.id.is_none() {
                    parsed.id = value
                        .parse()
                        .ok()
                        .or_else(|| value.split(',').next().and_then(|part| part.parse().ok()));
                }
                push_meta(&mut parsed, "id", negated, &value);
            }
            Some("parent") => {
                if !negated && parsed.parent.is_none() {
                    parsed.parent = match value.as_str() {
                        "none" => Some(ParentFilter::None),
                        "any" => Some(ParentFilter::Any),
                        other => other.parse::<i64>().ok().map(ParentFilter::Id),
                    };
                }
                push_meta(&mut parsed, "parent", negated, &value);
            }
            Some("rating") => {
                if !negated {
                    parsed.ratings.extend(
                        value
                            .split(',')
                            .filter_map(normalize_rating_value)
                            .map(str::to_owned),
                    );
                }
                push_meta(&mut parsed, "rating", negated, &value);
            }
            Some("type") => {
                if !negated {
                    parsed.file_types.extend(
                        value
                            .split(',')
                            .filter_map(normalize_type)
                            .map(str::to_owned),
                    );
                }
                push_meta(&mut parsed, "type", negated, &value);
            }
            Some(key) if known_key(key) => push_meta(&mut parsed, key, negated, &value),
            _ => {
                let tag = match qualifier.as_deref() {
                    Some(qualifier) => format!("{qualifier}:{}", value.replace(' ', "_")),
                    None => value.replace(' ', "_"),
                };
                if negated {
                    parsed.exclude_tags.push(tag);
                } else {
                    parsed.include_tags.push(tag);
                }
                canonical.push(if negated {
                    format!("-{raw}")
                } else {
                    raw.to_owned()
                });
            }
        }
    }
    parsed.canonical = canonical.join(" ");
    parsed
}

fn token_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#"(-?)(?:([a-zA-Z0-9_]+):)?("[^"]*"|[^\s"]+)"#).unwrap())
}

fn normalize_rating_value(value: &str) -> Option<&'static str> {
    match value.trim().to_lowercase().as_str() {
        "s" | "safe" => Some("safe"),
        "q" | "questionable" => Some("questionable"),
        "e" | "explicit" => Some("explicit"),
        _ => None,
    }
}

fn normalize_type(value: &str) -> Option<&'static str> {
    match value.trim().to_lowercase().as_str() {
        "image" => Some("image"),
        "gif" => Some("gif"),
        "video" => Some("video"),
        _ => None,
    }
}

pub async fn search_media(
    state: &AppState,
    query: &str,
    rating_filter: Option<&str>,
) -> AppResult<(ListResponse<MediaResponse>, String)> {
    let pool = state.pool()?;
    let mut parsed = parse(query);
    merge_rating_filter(&mut parsed, rating_filter);

    let settings = state.inner.settings.read().await.clone();
    let page = parsed.page.unwrap_or(1).clamp(1, 10_000);
    let limit = parsed
        .limit
        .unwrap_or(settings.items_per_page)
        .clamp(1, 500);
    let similarities = resolve_similarities(pool, &parsed).await?;
    let (base_sort, ascending, seed, ranked_hexes) =
        resolve_ordering(&parsed, &settings, &similarities);

    let mut count = QueryBuilder::<Postgres>::new("SELECT count(*) FROM media m WHERE 1=1");
    let mut select = QueryBuilder::<Postgres>::new(media_select());
    apply_filters(&mut count, &mut select, &parsed, &similarities);

    let total = count.build_query_scalar::<i64>().fetch_one(pool).await?;

    push_order(
        &mut select,
        &base_sort,
        ascending,
        &seed,
        &parsed,
        &ranked_hexes,
    );
    select
        .push(" LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind((page - 1) * limit);
    let media = select.build_query_as::<Media>().fetch_all(pool).await?;
    let items = load_tags_for_response(pool, media).await?;
    let pages = ((total + limit - 1) / limit).max(1);
    let unfiltered_total = if total == 0
        && (!parsed.ratings.is_empty()
            || !parsed.include_tags.is_empty()
            || !parsed.exclude_tags.is_empty()
            || !parsed.meta.is_empty()
            || !similarities.is_empty())
    {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media")
            .fetch_one(pool)
            .await?
    } else {
        total
    };
    Ok((
        ListResponse {
            items,
            total,
            unfiltered_total,
            page,
            pages,
        },
        parsed.canonical,
    ))
}

fn merge_rating_filter(parsed: &mut ParsedQuery, rating_filter: Option<&str>) {
    if let Some(rating_filter) = rating_filter {
        for value in rating_filter.split(',') {
            if let Some(rating) = normalize_rating_value(value) {
                parsed.ratings.push(rating.to_owned());
            }
        }
    }
    parsed.ratings.sort();
    parsed.ratings.dedup();
}

/// Resolve the effective sort/order exactly like the gallery list does, so
/// adjacent navigation follows the same sequence.
fn resolve_ordering(
    parsed: &ParsedQuery,
    settings: &Settings,
    similarities: &[Similarity],
) -> (String, bool, String, Vec<String>) {
    let has_query_order = parsed.sort.is_some() || parsed.order.is_some();
    let auto_similarity = !has_query_order && similarities.iter().any(|item| !item.negated);
    let raw_order = if auto_similarity {
        "similarity".to_owned()
    } else {
        parsed
            .order
            .clone()
            .or_else(|| parsed.sort.clone())
            .unwrap_or_else(|| settings.default_sort.clone())
    };
    let direction_only = parsed.order.as_deref().is_some_and(|value| {
        value.eq_ignore_ascii_case("asc") || value.eq_ignore_ascii_case("desc")
    });
    let (base_sort, ascending) = resolve_sort(&raw_order, direction_only, parsed.sort.as_deref());
    let ascending = if auto_similarity {
        true
    } else if has_query_order {
        match ascending {
            Some(value) => value,
            None => {
                if direction_only {
                    parsed
                        .order
                        .as_deref()
                        .is_some_and(|v| v.eq_ignore_ascii_case("asc"))
                } else {
                    default_ascending(&base_sort)
                }
            }
        }
    } else {
        settings.default_order.eq_ignore_ascii_case("asc")
    };
    let seed_source = if direction_only {
        parsed.sort.as_deref().unwrap_or(&raw_order)
    } else {
        &raw_order
    };
    let seed = seed_source
        .split_once(':')
        .map(|(_, seed)| seed.trim().to_owned())
        .unwrap_or_else(|| "0".to_owned());
    let ranked_hexes = similarities
        .iter()
        .filter(|item| !item.negated)
        .flat_map(|item| item.hexes.iter().cloned())
        .collect::<Vec<_>>();
    (base_sort, ascending, seed, ranked_hexes)
}

/// Previous/next media for `id` inside the same filtered and sorted result set
/// as [`search_media`]. Returns `None` when `id` is not part of that context.
pub async fn adjacent_for_query(
    pool: &PgPool,
    id: i64,
    query: &str,
    rating_filter: Option<&str>,
    settings: &Settings,
) -> AppResult<Option<AdjacentMedia>> {
    let mut parsed = parse(query);
    merge_rating_filter(&mut parsed, rating_filter);
    let similarities = resolve_similarities(pool, &parsed).await?;
    let (base_sort, ascending, seed, ranked_hexes) =
        resolve_ordering(&parsed, settings, &similarities);

    let mut sql = QueryBuilder::<Postgres>::new(
        "SELECT prev_id, prev_hash, prev_rating, next_id, next_hash, next_rating FROM (\
         SELECT m.id, m.hash, m.rating::text AS rating, \
         lag(m.id) OVER w AS prev_id, lag(m.hash) OVER w AS prev_hash, \
         lag(m.rating::text) OVER w AS prev_rating, \
         lead(m.id) OVER w AS next_id, lead(m.hash) OVER w AS next_hash, \
         lead(m.rating::text) OVER w AS next_rating \
         FROM media m WHERE 1=1",
    );
    apply_filters_to(&mut sql, &parsed, &similarities);
    sql.push(" WINDOW w AS (ORDER BY ");
    push_order_expr(
        &mut sql,
        &base_sort,
        ascending,
        &seed,
        &parsed,
        &ranked_hexes,
    );
    sql.push(")) neighbours WHERE neighbours.id = ")
        .push_bind(id);
    Ok(sql
        .build_query_as::<AdjacentMedia>()
        .fetch_optional(pool)
        .await?)
}

pub async fn browse_media(
    state: &AppState,
    rating_filter: Option<&str>,
    sort: Option<&str>,
    order: Option<&str>,
    page: i64,
    limit: Option<i64>,
    search: Option<&str>,
) -> AppResult<ListResponse<MediaResponse>> {
    let settings = state.inner.settings.read().await.clone();
    let ratings = rating_filter
        .unwrap_or("")
        .split(',')
        .filter_map(normalize_rating_value)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let page = page.max(1);
    let limit = limit.unwrap_or(settings.items_per_page).clamp(1, 500);
    let (media, total) = db::list_media(
        state.pool()?,
        &[],
        &[],
        &ratings,
        sort.unwrap_or(&settings.default_sort),
        order.unwrap_or(&settings.default_order),
        page,
        limit,
        search,
    )
    .await?;
    let items = load_tags_for_response(state.pool()?, media).await?;
    let unfiltered_total = if total == 0 && !ratings.is_empty() {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media")
            .fetch_one(state.pool()?)
            .await?
    } else {
        total
    };
    let pages = ((total + limit - 1) / limit).max(1);
    Ok(ListResponse {
        items,
        total,
        unfiltered_total,
        page,
        pages,
    })
}

fn media_select() -> &'static str {
    "SELECT m.id, m.filename, m.path, m.transcoded_path, m.thumbnail_path, m.hash, \
     m.file_type::text AS file_type, m.mime_type, m.file_size, m.width, m.height, m.duration, \
     m.rating::text AS rating, m.star_rating, m.uploaded_at, m.custom_date, m.is_shared, m.share_uuid, \
     m.share_ai_metadata, m.share_language, m.source, m.description, m.parent_id, \
     m.parent_sort_position FROM media m WHERE 1=1"
}

fn apply_filters(
    count: &mut QueryBuilder<Postgres>,
    select: &mut QueryBuilder<Postgres>,
    parsed: &ParsedQuery,
    similarities: &[Similarity],
) {
    apply_filters_to(count, parsed, similarities);
    apply_filters_to(select, parsed, similarities);
}

fn apply_filters_to(
    query: &mut QueryBuilder<Postgres>,
    parsed: &ParsedQuery,
    similarities: &[Similarity],
) {
    for tag in &parsed.include_tags {
        push_tag_filter(query, tag, false);
    }
    for tag in &parsed.exclude_tags {
        push_tag_filter(query, tag, true);
    }
    if !parsed.ratings.is_empty() {
        query
            .push(" AND m.rating = ANY(")
            .push_bind(parsed.ratings.clone())
            .push("::rating_enum[])");
    }
    for term in &parsed.meta {
        let joined = term.values.join(",");
        match term.key.as_str() {
            "rating" => {
                let values = term
                    .values
                    .iter()
                    .filter_map(|value| normalize_rating_value(value))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if !values.is_empty() {
                    push_enum_list(query, "m.rating", &values, "rating_enum", term.negated);
                }
            }
            "type" | "filetype" => push_filetype_term(query, &joined, term.negated),
            "id" => push_bound_group(
                query,
                "m.id",
                &parse_bounds(&joined, int_value),
                "bigint",
                term.negated,
            ),
            "width" => push_bound_group(
                query,
                "m.width",
                &parse_bounds(&joined, int_value),
                "integer",
                term.negated,
            ),
            "height" => push_bound_group(
                query,
                "m.height",
                &parse_bounds(&joined, int_value),
                "integer",
                term.negated,
            ),
            "duration" => push_bound_group(
                query,
                "m.duration",
                &parse_bounds(&joined, float_value),
                "double precision",
                term.negated,
            ),
            "filesize" => push_bound_group(
                query,
                "m.file_size",
                &filesize_bounds(&joined),
                "bigint",
                term.negated,
            ),
            "date" => push_bound_group(
                query,
                "DATE(m.uploaded_at)",
                &parse_bounds(&joined, date_value),
                "date",
                term.negated,
            ),
            "custom_date" => push_bound_group(
                query,
                "DATE(m.custom_date)",
                &parse_bounds(&joined, date_value),
                "date",
                term.negated,
            ),
            "age" => push_bound_group(
                query,
                "m.uploaded_at",
                &age_bounds(&joined),
                "timestamptz",
                term.negated,
            ),
            "custom_age" => push_bound_group(
                query,
                "m.custom_date",
                &age_bounds(&joined),
                "timestamptz",
                term.negated,
            ),
            "source" => push_source_term(query, &term.values, term.negated),
            "md5" | "hash" => push_hash_term(query, &term.values, term.negated),
            "filename" | "name" => push_filename_term(query, &term.values, term.negated),
            "album" | "pool" => push_album_term(query, &term.values, term.negated, false),
            "album_tree" | "pool_tree" => push_album_term(query, &term.values, term.negated, true),
            "parent" => push_parent_term(query, &term.values, term.negated),
            "child" => push_child_term(query, &term.values, term.negated),
            "tagcount" | "gentags" | "arttags" | "chartags" | "copytags" | "metatags" => {
                push_tagcount_term(query, &term.key, &joined, term.negated)
            }
            "similar_to" | "similar_to_strict" => {}
            _ => {}
        }
    }
    // Legacy callers may construct `parent` directly without filling `meta`.
    if parsed.parent.is_some() && !parsed.meta.iter().any(|term| term.key == "parent") {
        match parsed.parent {
            Some(ParentFilter::None) => {
                query.push(" AND m.parent_id IS NULL");
            }
            Some(ParentFilter::Any) => {
                query.push(" AND m.parent_id IS NOT NULL");
            }
            Some(ParentFilter::Id(parent_id)) => {
                query
                    .push(" AND (m.parent_id = ")
                    .push_bind(parent_id)
                    .push("::bigint OR m.id = ")
                    .push_bind(parent_id)
                    .push("::bigint)");
            }
            None => {}
        }
    }
    for similarity in similarities {
        push_similarity_filter(query, similarity);
    }
}

fn push_tag_filter(query: &mut QueryBuilder<Postgres>, tag: &str, exclude: bool) {
    query.push(if exclude {
        " AND NOT EXISTS"
    } else {
        " AND EXISTS"
    });
    query.push(" (SELECT 1 FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND ");
    if tag.contains('*') || tag.contains('?') {
        query
            .push("lower(t.name) ~* ")
            .push_bind(wildcard_to_regex(tag))
            .push(")");
    } else {
        query
            .push("lower(t.name) = ")
            .push_bind(tag.to_lowercase())
            .push(")");
    }
}

fn wildcard_to_regex(pattern: &str) -> String {
    let mut regex = String::from("^");
    for ch in pattern.chars() {
        match ch {
            '*' => regex.push_str(".*"),
            '?' => regex.push_str(".?"),
            '\\' | '.' | '^' | '$' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | '|' => {
                regex.push('\\');
                regex.push(ch);
            }
            _ => regex.push(ch),
        }
    }
    regex.push('$');
    regex
}

fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn int_value(value: &str) -> Option<SqlValue> {
    value.trim().parse::<i64>().ok().map(SqlValue::Int)
}

fn float_value(value: &str) -> Option<SqlValue> {
    let parsed = value.trim().parse::<f64>().ok()?;
    parsed.is_finite().then_some(SqlValue::Float(parsed))
}

fn date_value(value: &str) -> Option<SqlValue> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .ok()
        .map(SqlValue::Date)
}

fn parse_bounds<F>(value: &str, convert: F) -> Vec<Bound>
where
    F: Fn(&str) -> Option<SqlValue>,
{
    let mut bounds = Vec::new();
    let mut exact = Vec::new();
    for raw in value.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once("..") {
            let low = if start.is_empty() {
                None
            } else {
                convert(start)
            };
            let high = if end.is_empty() { None } else { convert(end) };
            match (low, high) {
                (None, Some(high)) => bounds.push(Bound::Le(high)),
                (Some(low), None) => bounds.push(Bound::Ge(low)),
                (Some(low), Some(high)) => bounds.push(Bound::Between(low, high)),
                (None, None) => {}
            }
            continue;
        }
        let (op, rest) = if let Some(rest) = part.strip_prefix(">=") {
            (Some(BoundOp::Ge), rest)
        } else if let Some(rest) = part.strip_prefix("<=") {
            (Some(BoundOp::Le), rest)
        } else if let Some(rest) = part.strip_prefix("!=") {
            (Some(BoundOp::Ne), rest)
        } else if let Some(rest) = part.strip_prefix('>') {
            (Some(BoundOp::Gt), rest)
        } else if let Some(rest) = part.strip_prefix('<') {
            (Some(BoundOp::Lt), rest)
        } else {
            (None, part)
        };
        if let Some(op) = op {
            if let Some(value) = convert(rest) {
                bounds.push(match op {
                    BoundOp::Ge => Bound::Ge(value),
                    BoundOp::Gt => Bound::Gt(value),
                    BoundOp::Le => Bound::Le(value),
                    BoundOp::Lt => Bound::Lt(value),
                    BoundOp::Ne => Bound::Ne(value),
                });
            }
        } else if let Some(value) = convert(part) {
            exact.push(value);
        }
    }
    if !exact.is_empty() {
        bounds.push(Bound::Eq(exact));
    }
    bounds
}

#[derive(Clone, Copy)]
enum BoundOp {
    Ge,
    Gt,
    Le,
    Lt,
    Ne,
}

fn push_value(query: &mut QueryBuilder<Postgres>, value: &SqlValue) {
    match value {
        SqlValue::Int(value) => {
            query.push_bind(*value);
        }
        SqlValue::Float(value) => {
            query.push_bind(*value);
        }
        SqlValue::Date(value) => {
            query.push_bind(*value);
        }
        SqlValue::Timestamp(value) => {
            query.push_bind(*value);
        }
    }
}

fn push_bound_group(
    query: &mut QueryBuilder<Postgres>,
    expr: &str,
    bounds: &[Bound],
    cast: &str,
    negated: bool,
) {
    if bounds.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, bound) in bounds.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        match bound {
            Bound::Eq(values) => {
                if values.len() > 1 {
                    query.push("(");
                }
                for (position, value) in values.iter().enumerate() {
                    if position > 0 {
                        query.push(" OR ");
                    }
                    query.push(expr).push(" = ");
                    push_value(query, value);
                    query.push("::").push(cast);
                }
                if values.len() > 1 {
                    query.push(")");
                }
            }
            Bound::Between(low, high) => {
                query.push(expr).push(" BETWEEN ");
                push_value(query, low);
                query.push("::").push(cast);
                query.push(" AND ");
                push_value(query, high);
                query.push("::").push(cast);
            }
            Bound::Ge(value) => {
                query.push(expr).push(" >= ");
                push_value(query, value);
                query.push("::").push(cast);
            }
            Bound::Gt(value) => {
                query.push(expr).push(" > ");
                push_value(query, value);
                query.push("::").push(cast);
            }
            Bound::Le(value) => {
                query.push(expr).push(" <= ");
                push_value(query, value);
                query.push("::").push(cast);
            }
            Bound::Lt(value) => {
                query.push(expr).push(" < ");
                push_value(query, value);
                query.push("::").push(cast);
            }
            Bound::Ne(value) => {
                query.push(expr).push(" <> ");
                push_value(query, value);
                query.push("::").push(cast);
            }
        }
    }
    query.push(")");
}

fn strip_size_unit(value: &str) -> (String, f64) {
    let lower = value.trim().to_lowercase();
    for (suffix, multiplier) in [
        ("kb", 1024.0),
        ("mb", 1024.0 * 1024.0),
        ("gb", 1024.0 * 1024.0 * 1024.0),
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return (stripped.to_owned(), multiplier);
        }
    }
    for (suffix, multiplier) in [
        ("k", 1024.0),
        ("m", 1024.0 * 1024.0),
        ("g", 1024.0 * 1024.0 * 1024.0),
        ("b", 1.0),
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return (stripped.to_owned(), multiplier);
        }
    }
    (lower, 1.0)
}

fn size_value(value: &str) -> Option<SqlValue> {
    let (numeric, multiplier) = strip_size_unit(value);
    let parsed = numeric.parse::<f64>().ok()?;
    parsed
        .is_finite()
        .then_some(SqlValue::Int((parsed * multiplier) as i64))
}

fn filesize_bounds(value: &str) -> Vec<Bound> {
    let mut bounds = Vec::new();
    for raw in value.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let (numeric, multiplier) = strip_size_unit(part);
        let fuzzy = multiplier > 1.0
            && !part.contains("..")
            && !part.starts_with('>')
            && !part.starts_with('<')
            && !part.contains("!=");
        if fuzzy {
            if let Ok(parsed) = numeric.parse::<f64>() {
                if parsed.is_finite() {
                    let start = (parsed * multiplier) as i64;
                    bounds.push(Bound::Between(
                        SqlValue::Int(start),
                        SqlValue::Int(start + multiplier as i64 - 1),
                    ));
                    continue;
                }
            }
        }
        bounds.extend(parse_bounds(part, size_value));
    }
    bounds
}

fn parse_time_unit(value: &str) -> Option<TimeDuration> {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    let regex = REGEX.get_or_init(|| Regex::new(r"(?i)^(\d+)([a-z]+)$").unwrap());
    let captures = regex.captures(value.trim())?;
    let amount = captures.get(1)?.as_str().parse::<i64>().ok()?;
    let unit = captures.get(2)?.as_str().to_lowercase();
    if unit.starts_with("mo") {
        Some(TimeDuration::days(amount.saturating_mul(30)))
    } else if unit.starts_with('y') {
        Some(TimeDuration::days(amount.saturating_mul(365)))
    } else if unit.starts_with('w') {
        Some(TimeDuration::weeks(amount))
    } else if unit.starts_with('d') {
        Some(TimeDuration::days(amount))
    } else if unit.starts_with('h') {
        Some(TimeDuration::hours(amount))
    } else if unit.starts_with("mi") || unit == "m" {
        Some(TimeDuration::minutes(amount))
    } else if unit.starts_with('s') {
        Some(TimeDuration::seconds(amount))
    } else {
        None
    }
}

fn age_bounds(value: &str) -> Vec<Bound> {
    let now = Utc::now();
    let mut bounds = Vec::new();
    for raw in value.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let ago = |text: &str| -> DateTime<Utc> {
            let unit = parse_time_unit(text).unwrap_or(TimeDuration::zero());
            now.checked_sub_signed(unit).unwrap_or(now)
        };
        if let Some((start, end)) = part.split_once("..") {
            let first = if start.is_empty() { now } else { ago(start) };
            let second = if end.is_empty() { now } else { ago(end) };
            let (older, newer) = if first < second {
                (first, second)
            } else {
                (second, first)
            };
            bounds.push(Bound::Between(
                SqlValue::Timestamp(older),
                SqlValue::Timestamp(newer),
            ));
            continue;
        }
        let (op, rest) = if let Some(rest) = part.strip_prefix(">=") {
            (Some(BoundOp::Ge), rest)
        } else if let Some(rest) = part.strip_prefix("<=") {
            (Some(BoundOp::Le), rest)
        } else if let Some(rest) = part.strip_prefix('>') {
            (Some(BoundOp::Gt), rest)
        } else if let Some(rest) = part.strip_prefix('<') {
            (Some(BoundOp::Lt), rest)
        } else {
            (None, part)
        };
        let moment = ago(rest);
        let bound = match op {
            // Age is the inverse of a date: "older than 1w" means "date before now-1w".
            Some(BoundOp::Ge) => Bound::Le(SqlValue::Timestamp(moment)),
            Some(BoundOp::Gt) => Bound::Lt(SqlValue::Timestamp(moment)),
            Some(BoundOp::Le) => Bound::Ge(SqlValue::Timestamp(moment)),
            Some(BoundOp::Lt) => Bound::Gt(SqlValue::Timestamp(moment)),
            Some(BoundOp::Ne) => continue,
            None => Bound::Between(
                SqlValue::Timestamp(moment - TimeDuration::hours(12)),
                SqlValue::Timestamp(moment + TimeDuration::hours(12)),
            ),
        };
        bounds.push(bound);
    }
    bounds
}

fn push_enum_list(
    query: &mut QueryBuilder<Postgres>,
    expr: &str,
    values: &[String],
    enum_type: &str,
    negated: bool,
) {
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        query
            .push(expr)
            .push(" = '")
            .push(value)
            .push("'::")
            .push(enum_type);
    }
    query.push(")");
}

fn push_filetype_term(query: &mut QueryBuilder<Postgres>, value: &str, negated: bool) {
    let values = value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        match *value {
            "image" | "video" => query
                .push("m.file_type = '")
                .push(*value)
                .push("'::media_type_enum"),
            "gif" => {
                query.push("(m.file_type = 'gif'::media_type_enum OR m.filename ILIKE '%.gif')")
            }
            extension => query
                .push("m.filename ILIKE ")
                .push_bind(format!("%.{}", escape_like(extension)))
                .push(" ESCAPE '\\'"),
        };
    }
    query.push(")");
}

fn push_source_term(query: &mut QueryBuilder<Postgres>, values: &[String], negated: bool) {
    let values = values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        match *value {
            "none" => {
                query.push("(m.source IS NULL OR m.source = '')");
            }
            "http" => {
                query.push("m.source ILIKE ").push_bind("http%".to_owned());
            }
            text => {
                let escaped = escape_like(text);
                query
                    .push("(m.source ILIKE ")
                    .push_bind(format!("%{escaped}%"))
                    .push(" ESCAPE '\\' OR m.source ILIKE ")
                    .push_bind(format!("{escaped}%"))
                    .push(" ESCAPE '\\')");
            }
        }
    }
    query.push(")");
}

fn is_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn push_hash_term(query: &mut QueryBuilder<Postgres>, values: &[String], negated: bool) {
    let values = values
        .iter()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        if is_hex(value, 32) {
            query.push("m.hash LIKE ").push_bind(format!("{value}%"));
        } else {
            query.push("m.hash = ").push_bind(value.clone());
        }
    }
    query.push(")");
}

fn push_filename_term(query: &mut QueryBuilder<Postgres>, values: &[String], negated: bool) {
    let values = values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        let has_wildcard = value.contains('*') || value.contains('?');
        let escaped = escape_like(value);
        if has_wildcard {
            let pattern = escaped.replace('*', "%").replace('?', "_");
            query
                .push("m.filename ILIKE ")
                .push_bind(pattern)
                .push(" ESCAPE '\\'");
        } else if value.contains('.') {
            query
                .push("m.filename ILIKE ")
                .push_bind(escaped)
                .push(" ESCAPE '\\'");
        } else {
            query
                .push("(m.filename ILIKE ")
                .push_bind(escaped.clone())
                .push(" ESCAPE '\\' OR m.filename ILIKE ")
                .push_bind(format!("{escaped}.%"))
                .push(" ESCAPE '\\')");
        }
    }
    query.push(")");
}

fn push_album_term(
    query: &mut QueryBuilder<Postgres>,
    values: &[String],
    negated: bool,
    recursive: bool,
) {
    let values = values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        match *value {
            "any" => {
                query.push("EXISTS (SELECT 1 FROM album_media am WHERE am.media_id = m.id)");
            }
            "none" => {
                query.push("NOT EXISTS (SELECT 1 FROM album_media am WHERE am.media_id = m.id)");
            }
            "favorites" => push_album_tree_condition(query, None, Some("favorites")),
            text if text.bytes().all(|byte| byte.is_ascii_digit()) => {
                if recursive {
                    push_album_tree_condition(query, text.parse::<i64>().ok(), None);
                } else {
                    query
                        .push("EXISTS (SELECT 1 FROM album_media am WHERE am.media_id = m.id AND am.album_id = ")
                        .push_bind(text.parse::<i64>().unwrap_or(0))
                        .push("::bigint)");
                }
            }
            text => {
                let name = text.replace('_', " ");
                if recursive {
                    push_album_tree_condition(query, None, Some(&name));
                } else {
                    query
                        .push("EXISTS (SELECT 1 FROM album_media am JOIN albums a ON a.id = am.album_id WHERE am.media_id = m.id AND a.name ILIKE ")
                        .push_bind(name)
                        .push(" ESCAPE '\\')");
                }
            }
        };
    }
    query.push(")");
}

fn push_album_tree_condition(
    query: &mut QueryBuilder<Postgres>,
    album_id: Option<i64>,
    album_name: Option<&str>,
) {
    query.push(
        "EXISTS (SELECT 1 FROM album_media am WHERE am.media_id = m.id AND am.album_id IN (\
         WITH RECURSIVE album_tree(id, depth) AS (SELECT id, 0 FROM albums WHERE ",
    );
    if let Some(id) = album_id {
        query
            .push("id = ")
            .push_bind(id)
            .push("::bigint UNION ALL SELECT h.child_album_id, t.depth + 1 FROM album_hierarchy h JOIN album_tree t ON h.parent_album_id = t.id WHERE t.depth < 100");
    } else {
        query
            .push("name ILIKE ")
            .push_bind(album_name.unwrap_or("").to_owned())
            .push(" UNION ALL SELECT h.child_album_id, t.depth + 1 FROM album_hierarchy h JOIN album_tree t ON h.parent_album_id = t.id WHERE t.depth < 100");
    }
    query.push(") SELECT id FROM album_tree))");
}

fn push_parent_term(query: &mut QueryBuilder<Postgres>, values: &[String], negated: bool) {
    let values = values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        match *value {
            "none" => query.push("m.parent_id IS NULL"),
            "any" => query.push("m.parent_id IS NOT NULL"),
            text if text.bytes().all(|byte| byte.is_ascii_digit()) => query
                .push("(m.parent_id = ")
                .push_bind(text.parse::<i64>().unwrap_or(0))
                .push("::bigint OR m.id = ")
                .push_bind(text.parse::<i64>().unwrap_or(0))
                .push("::bigint)"),
            _ => query.push("FALSE"),
        };
    }
    query.push(")");
}

fn push_child_term(query: &mut QueryBuilder<Postgres>, values: &[String], negated: bool) {
    let values = values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return;
    }
    query.push(if negated { " AND NOT (" } else { " AND (" });
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        match *value {
            "none" => query.push(
                "NOT EXISTS (SELECT 1 FROM media child WHERE child.parent_id = m.id)",
            ),
            "any" => {
                query.push("EXISTS (SELECT 1 FROM media child WHERE child.parent_id = m.id)")
            }
            text if text.bytes().all(|byte| byte.is_ascii_digit()) => query
                .push("EXISTS (SELECT 1 FROM media child WHERE child.parent_id = m.id AND child.id = ")
                .push_bind(text.parse::<i64>().unwrap_or(0))
                .push("::bigint)"),
            _ => query.push("FALSE"),
        };
    }
    query.push(")");
}

fn tagcount_expression(key: &str) -> &'static str {
    match key {
        "gentags" => "(SELECT count(*) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.category = 'general'::tag_category_enum)",
        "arttags" => "(SELECT count(*) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.category = 'artist'::tag_category_enum)",
        "chartags" => "(SELECT count(*) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.category = 'character'::tag_category_enum)",
        "copytags" => "(SELECT count(*) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.category = 'copyright'::tag_category_enum)",
        "metatags" => "(SELECT count(*) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.category = 'meta'::tag_category_enum)",
        _ => "(SELECT count(*) FROM media_tags mt WHERE mt.media_id = m.id)",
    }
}

fn push_tagcount_term(query: &mut QueryBuilder<Postgres>, key: &str, value: &str, negated: bool) {
    push_bound_group(
        query,
        tagcount_expression(key),
        &parse_bounds(value, int_value),
        "bigint",
        negated,
    );
}

async fn resolve_similarities(pool: &PgPool, parsed: &ParsedQuery) -> AppResult<Vec<Similarity>> {
    let mut terms = Vec::new();
    let mut all_ids = Vec::new();
    for key in ["similar_to", "similar_to_strict"] {
        for negated in [false, true] {
            let values = meta_values(parsed, key, negated);
            if values.is_empty() {
                continue;
            }
            let mut hexes = Vec::new();
            let mut ids = Vec::new();
            let mut unresolved = false;
            for token in values
                .iter()
                .flat_map(|value| value.split(|c: char| c == '[' || c == ']' || c.is_whitespace()))
                .filter(|token| !token.is_empty())
            {
                if is_hex(token, 64) {
                    let hex = token.to_lowercase();
                    if !hexes.contains(&hex) {
                        hexes.push(hex);
                    }
                } else if let Ok(id) = token.parse::<i64>() {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                } else {
                    unresolved = true;
                }
            }
            all_ids.extend(ids.iter().copied());
            terms.push(Similarity {
                negated,
                strict: key == "similar_to_strict",
                hexes,
                ids,
                unresolved,
            });
        }
    }
    if all_ids.is_empty() {
        return Ok(terms);
    }
    all_ids.sort_unstable();
    all_ids.dedup();
    let rows = sqlx::query("SELECT id, phash FROM media WHERE id = ANY($1::bigint[])")
        .bind(all_ids)
        .fetch_all(pool)
        .await?;
    let mut found = std::collections::HashMap::new();
    for row in rows {
        let id: i64 = row.try_get("id")?;
        let phash: Option<String> = row.try_get("phash")?;
        found.insert(id, phash);
    }
    for term in &mut terms {
        for id in &term.ids {
            match found
                .get(id)
                .and_then(|value| value.as_deref())
                .filter(|value| is_hex(value, 64))
            {
                Some(hex) => {
                    let hex = hex.to_lowercase();
                    if !term.hexes.contains(&hex) {
                        term.hexes.push(hex);
                    }
                }
                None => term.unresolved = true,
            }
        }
    }
    Ok(terms)
}

fn phash_distance_sql(hex: &str) -> String {
    let mut expression = String::from(
        "(CASE WHEN m.phash IS NULL OR length(m.phash) < 64 OR m.phash !~ '^[0-9a-fA-F]{64}$' THEN 256 ELSE (",
    );
    for index in 0..4 {
        if index > 0 {
            expression.push_str(" + ");
        }
        expression.push_str(&format!(
            "bit_count(('x' || substr(m.phash, {}, 16))::bit(64) # ('x' || '{}')::bit(64))",
            index * 16 + 1,
            &hex[index * 16..index * 16 + 16]
        ));
    }
    expression.push_str(") END)");
    expression
}

fn push_min_distance(query: &mut QueryBuilder<Postgres>, hexes: &[String]) {
    if hexes.len() == 1 {
        query.push(phash_distance_sql(&hexes[0]));
        return;
    }
    query.push("LEAST(");
    for (index, hex) in hexes.iter().enumerate() {
        if index > 0 {
            query.push(", ");
        }
        query.push(phash_distance_sql(hex));
    }
    query.push(")");
}

fn push_similarity_filter(query: &mut QueryBuilder<Postgres>, similarity: &Similarity) {
    if similarity.negated {
        if similarity.unresolved || similarity.hexes.is_empty() {
            return;
        }
        query.push(" AND NOT (");
        push_min_distance(query, &similarity.hexes);
        query
            .push(" <= ")
            .push(SIMILARITY_MAX_DISTANCE.to_string())
            .push(")");
        return;
    }
    if similarity.unresolved || similarity.hexes.is_empty() {
        query.push(" AND FALSE");
        return;
    }
    query.push(" AND (");
    if similarity.strict {
        push_min_distance(query, &similarity.hexes);
        query.push(" <= ").push(SIMILARITY_MAX_DISTANCE.to_string());
    } else {
        query.push("TRUE");
    }
    for id in &similarity.ids {
        query.push(" AND m.id <> ").push_bind(*id).push("::bigint");
    }
    query.push(")");
}

fn default_ascending(base_sort: &str) -> bool {
    matches!(
        base_sort,
        "filename" | "name" | "md5" | "hash" | "rating" | "similarity" | "similar" | "custom"
    )
}

fn resolve_sort(
    order_value: &str,
    direction_only: bool,
    fallback_sort: Option<&str>,
) -> (String, Option<bool>) {
    let raw = if direction_only {
        fallback_sort.unwrap_or("uploaded_at").to_lowercase()
    } else {
        order_value.trim().to_lowercase()
    };
    let (mut base, mut ascending) = if let Some(stripped) = raw.strip_suffix("_asc") {
        (stripped.to_owned(), Some(true))
    } else if let Some(stripped) = raw.strip_suffix("_desc") {
        (stripped.to_owned(), Some(false))
    } else {
        (raw.clone(), None)
    };
    if let Some((head, _)) = base.split_once(':') {
        base = head.to_owned();
    }
    if direction_only {
        ascending = Some(order_value.eq_ignore_ascii_case("asc"));
    }
    (base, ascending)
}

fn push_order(
    query: &mut QueryBuilder<Postgres>,
    base_sort: &str,
    ascending: bool,
    seed: &str,
    parsed: &ParsedQuery,
    similarity_hexes: &[String],
) {
    query.push(" ORDER BY ");
    push_order_expr(query, base_sort, ascending, seed, parsed, similarity_hexes);
}

fn push_order_expr(
    query: &mut QueryBuilder<Postgres>,
    base_sort: &str,
    ascending: bool,
    seed: &str,
    parsed: &ParsedQuery,
    similarity_hexes: &[String],
) {
    let is_random = matches!(base_sort, "random" | "rank" | "shuffle");
    match base_sort {
        "id" => {
            query.push("m.id");
        }
        "date" | "uploaded_at" | "created_at" | "time" | "star_rating" => {
            if base_sort == "star_rating" {
                query.push("m.star_rating");
            } else {
                query.push("m.uploaded_at");
            }
        }
        "custom_date" => {
            query.push("m.custom_date");
        }
        "filesize" | "file_size" | "size" => {
            query.push("m.file_size");
        }
        "width" => {
            query.push("m.width");
        }
        "height" => {
            query.push("m.height");
        }
        "mpixels" | "resolution" | "pixels" | "area" => {
            query.push("(m.width * m.height)");
        }
        "duration" => {
            query.push("m.duration");
        }
        "landscape" | "aspect_ratio" => {
            query.push("(m.width::double precision / NULLIF(m.height, 0))");
        }
        "portrait" => {
            query.push("(m.height::double precision / NULLIF(m.width, 0))");
        }
        "tagcount" | "tag_count" | "tags" => {
            query.push("(SELECT count(*) FROM media_tags mt WHERE mt.media_id = m.id)");
        }
        "gentags" | "arttags" | "chartags" | "copytags" | "metatags" => {
            query.push(tagcount_expression(base_sort));
        }
        "rating" => {
            query.push("m.rating");
        }
        "filename" | "name" => {
            query.push("m.filename");
        }
        "filetype" | "file_type" => {
            query.push("m.file_type");
        }
        "md5" | "hash" => {
            query.push("m.hash");
        }
        "random" | "rank" | "shuffle" => {
            query
                .push("md5(m.id::text || ")
                .push_bind(seed.to_owned())
                .push(")");
        }
        "custom" => {
            let ids = meta_values(parsed, "id", false)
                .iter()
                .filter_map(|value| value.parse::<i64>().ok())
                .collect::<Vec<_>>();
            if ids.is_empty() {
                query.push("m.uploaded_at");
            } else {
                query.push("CASE m.id ");
                for (position, id) in ids.iter().enumerate() {
                    query
                        .push("WHEN ")
                        .push_bind(*id)
                        .push("::bigint THEN ")
                        .push(position.to_string())
                        .push(" ");
                }
                query.push("ELSE 10000 END");
            }
        }
        "similarity" | "similar" => {
            if similarity_hexes.is_empty() {
                query.push("m.uploaded_at");
            } else {
                push_min_distance(query, similarity_hexes);
            }
        }
        _ => {
            query.push("m.uploaded_at");
        }
    }
    if !is_random {
        query.push(if ascending { " ASC" } else { " DESC" });
    }
    query.push(", m.id ");
    // Random sort has no meaningful direction; keep its tie-break stable.
    query.push(if ascending || is_random {
        "ASC"
    } else {
        "DESC"
    });
}

pub async fn random(state: &AppState, rating: Option<&str>) -> AppResult<Option<MediaResponse>> {
    let ratings = rating
        .unwrap_or("")
        .split(',')
        .filter_map(normalize_rating_value)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let media = db::random_media(state.pool()?, &ratings).await?;
    match media {
        Some(media) => {
            let tags = db::media_tags(state.pool()?, media.id).await?;
            let has_children = db::has_children(state.pool()?, media.id).await?;
            Ok(Some(MediaResponse::from_media(media, tags, has_children)))
        }
        None => Ok(None),
    }
}

pub fn validate_sort(sort: &str) -> AppResult<()> {
    let mut base = sort.trim().to_lowercase();
    if let Some(stripped) = base
        .strip_suffix("_asc")
        .or_else(|| base.strip_suffix("_desc"))
    {
        base = stripped.to_owned();
    }
    if let Some((head, _)) = base.split_once(':') {
        base = head.to_owned();
    }
    if matches!(
        base.as_str(),
        "id" | "date"
            | "uploaded_at"
            | "created_at"
            | "time"
            | "custom_date"
            | "filesize"
            | "file_size"
            | "size"
            | "width"
            | "height"
            | "mpixels"
            | "resolution"
            | "pixels"
            | "area"
            | "duration"
            | "landscape"
            | "aspect_ratio"
            | "portrait"
            | "tagcount"
            | "tag_count"
            | "tags"
            | "gentags"
            | "arttags"
            | "chartags"
            | "copytags"
            | "metatags"
            | "rating"
            | "filename"
            | "name"
            | "filetype"
            | "file_type"
            | "md5"
            | "hash"
            | "star_rating"
            | "random"
            | "rank"
            | "shuffle"
            | "similarity"
            | "similar"
            | "custom"
    ) {
        Ok(())
    } else {
        Err(AppError::BadRequest("Invalid sort field".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_sort_defaults_to_ascending() {
        // `order:custom` must preserve the supplied id order, so the CASE
        // position has to be ordered ascending unless `_desc` was explicit.
        assert!(default_ascending("custom"));
        assert!(default_ascending("filename"));
        assert!(!default_ascending("filesize"));
    }

    #[test]
    fn phash_distance_expression_covers_four_64_bit_words() {
        let hex = "0123456789abcdef".repeat(4);
        let sql = phash_distance_sql(&hex);
        assert_eq!(sql.matches("bit_count(").count(), 4);
        assert!(sql.contains("substr(m.phash, 1, 16)"));
        assert!(sql.contains("substr(m.phash, 49, 16)"));
        assert!(sql.contains(&hex[48..64]));
    }

    #[test]
    fn bound_parser_keeps_lists_and_ranges() {
        let bounds = parse_bounds("1,2,5..9,>=20,!=30", int_value);
        assert!(matches!(bounds[0], Bound::Between(_, _)));
        assert!(matches!(bounds[1], Bound::Ge(_)));
        assert!(matches!(bounds[2], Bound::Ne(_)));
        assert!(matches!(bounds[3], Bound::Eq(ref values) if values.len() == 2));
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn exp_parse_never_panics(q in "\\PC*") {
            let parsed = parse(&q);
            // Every emitted tag comes from a distinct non-empty regex match,
            // so there cannot be more tags than bytes in the input.
            prop_assert!(parsed.include_tags.len() <= q.len());
        }

        #[test]
        #[ignore = "canonical is the raw tag tokens; nested qualifiers are not re-canonicalized"]
        fn exp_canonical_fixpoint(q in "\\PC*") {
            let first = parse(&q).canonical;
            let second = parse(&first).canonical;
            prop_assert_eq!(second, first);
        }

        #[test]
        fn exp_negated_qualifiers_are_not_tag_filters(
            qualifier in prop_oneof![
                Just("rating"),
                Just("type"),
                Just("sort"),
                Just("order"),
                Just("limit"),
                Just("page"),
                Just("id"),
                Just("parent"),
                Just("similar_to"),
                Just("similar_to_strict"),
            ]
        ) {
            let parsed = parse(&format!("-{qualifier}:x"));
            let forbidden = format!("{qualifier}:x");
            prop_assert!(!parsed.include_tags.contains(&forbidden));
            prop_assert!(!parsed.exclude_tags.contains(&forbidden));
            prop_assert!(parsed.include_tags.is_empty());
            prop_assert!(parsed.exclude_tags.is_empty());
            prop_assert!(parsed.canonical.is_empty());
        }

        #[test]
        fn exp_validate_sort_known_values(
            sort in prop_oneof![
                Just("uploaded_at"),
                Just("custom_date"),
                Just("filename"),
                Just("file_size"),
                Just("file_type"),
                Just("rating"),
                Just("star_rating"),
                Just("id"),
                Just("random"),
            ]
        ) {
            prop_assert!(validate_sort(sort).is_ok());
        }
    }
}

#[cfg(test)]
mod exp_counterexamples {
    use super::*;

    #[test]
    #[ignore = "EXP counterexample: canonical is not a fixpoint for nested qualifiers"]
    fn exp_counterexample_canonical_nested_qualifier() {
        let first = parse("a:123:foo").canonical;
        let second = parse(&first).canonical;
        assert_eq!(
            second, first,
            "canonical must be a fixpoint (first={first:?})"
        );
    }
}
