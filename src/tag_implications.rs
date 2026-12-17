use crate::error::{AppError, AppResult};
use crate::job_registry::JobHandle;
use crate::state::AppState;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone)]
struct Rule {
    targets: Vec<String>,
    patterns: Vec<String>,
    implied: Vec<String>,
}

fn parse_names(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text)
        .unwrap_or_default()
        .into_iter()
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .collect()
}

/// Match `*` / `?` wildcards without compiling a regex on every comparison.
fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let name = name.chars().collect::<Vec<_>>();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star = None;
    let mut retry = 0usize;
    while ni < name.len() {
        // Check the wildcard first: when the name itself contains '*', testing
        // the literal branch first would consume the pattern '*' as a literal.
        if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            pi += 1;
            retry = ni;
        } else if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == name[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some(index) = star {
            pi = index + 1;
            retry += 1;
            ni = retry;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

async fn resolve_ids(conn: &mut sqlx::PgConnection, names: &[String]) -> AppResult<Vec<i64>> {
    let mut ids = Vec::new();
    for name in names {
        let id = sqlx::query_scalar::<_, i64>("SELECT id FROM tags WHERE lower(name) = lower($1)")
            .bind(name)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| AppError::BadRequest(format!("Tag not found: {name}")))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn payload_names(payload: &Value, key: &str) -> Vec<String> {
    payload[key]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|name| name.trim().to_lowercase())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

async fn implication_json(pool: &sqlx::PgPool, id: i64) -> AppResult<Value> {
    let row = sqlx::query_as::<_, (String, String, String)>(
        "SELECT COALESCE((ti.target_tag_patterns::text), '[]'), \
         COALESCE((SELECT json_agg(json_build_object('id', t.id, 'name', t.name, \
             'category', t.category::text, 'rating', COALESCE(t.rating::text, 'none'))) \
             FROM implication_targets x JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]'::json)::text, \
         COALESCE((SELECT json_agg(json_build_object('id', t.id, 'name', t.name, \
             'category', t.category::text, 'rating', COALESCE(t.rating::text, 'none'))) \
             FROM implication_implied x JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]'::json)::text \
         FROM tag_implications ti WHERE ti.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(json!({
        "id": id,
        "target_tag_patterns": serde_json::from_str::<Value>(&row.0).unwrap_or(json!([])),
        "target_tags": serde_json::from_str::<Value>(&row.1).unwrap_or(json!([])),
        "implied_tags": serde_json::from_str::<Value>(&row.2).unwrap_or(json!([]))
    }))
}

pub async fn list(
    state: &AppState,
    search: Option<&str>,
    tag: Option<&str>,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<Value>, i64)> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let rows = sqlx::query_as::<_, (i64, String, String, String)>(
        "SELECT ti.id, COALESCE(ti.target_tag_patterns::text, '[]'), \
         COALESCE((SELECT json_agg(t.name) FROM implication_targets x JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]'::json)::text, \
         COALESCE((SELECT json_agg(t.name) FROM implication_implied x JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]'::json)::text \
         FROM tag_implications ti ORDER BY ti.id DESC",
    )
    .fetch_all(pool)
    .await?;

    let mut items = Vec::new();
    for (id, patterns, targets, implied) in rows {
        let patterns = parse_names(&patterns);
        let targets = parse_names(&targets);
        let implied = parse_names(&implied);
        if let Some(needle) = search {
            let needle = needle.to_lowercase();
            let mut haystack = targets.iter().chain(implied.iter()).chain(patterns.iter());
            if !haystack.any(|name| name.to_lowercase().contains(&needle)) {
                continue;
            }
        }
        if let Some(tag) = tag {
            let tag = tag.to_lowercase();
            let exact = targets
                .iter()
                .chain(implied.iter())
                .any(|name| *name == tag);
            let wildcard = patterns.iter().any(|pattern| glob_match(pattern, &tag));
            if !exact && !wildcard {
                continue;
            }
        }
        items.push(implication_json(pool, id).await?);
    }
    let total = items.len() as i64;
    let start = offset.max(0) as usize;
    let end = (start + limit.max(0) as usize).min(items.len());
    let page = if start <= items.len() {
        items[start..end].to_vec()
    } else {
        Vec::new()
    };
    Ok((page, total))
}

#[allow(clippy::explicit_auto_deref)]
async fn write_rule(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: i64,
    payload: &Value,
) -> AppResult<()> {
    let targets = payload_names(payload, "target_tags");
    let patterns = payload_names(payload, "target_tag_patterns");
    let implied = payload_names(payload, "implied_tags");
    if targets.is_empty() && patterns.is_empty() {
        return Err(AppError::BadRequest(
            "At least one target or pattern is required".into(),
        ));
    }
    if implied.is_empty() {
        return Err(AppError::BadRequest(
            "At least one implied tag is required".into(),
        ));
    }
    let target_ids = resolve_ids(&mut **tx, &targets).await?;
    let implied_ids = resolve_ids(&mut **tx, &implied).await?;
    sqlx::query("DELETE FROM implication_targets WHERE implication_id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM implication_implied WHERE implication_id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    for tag_id in target_ids {
        sqlx::query("INSERT INTO implication_targets (implication_id, tag_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(id).bind(tag_id).execute(&mut **tx).await?;
    }
    for tag_id in implied_ids {
        sqlx::query("INSERT INTO implication_implied (implication_id, tag_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(id).bind(tag_id).execute(&mut **tx).await?;
    }
    let pattern_json = if patterns.is_empty() {
        Value::Null
    } else {
        json!(patterns)
    };
    sqlx::query("UPDATE tag_implications SET target_tag_patterns = $1::jsonb WHERE id = $2")
        .bind(pattern_json.to_string())
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn create(state: &AppState, payload: &Value) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let mut tx = pool.begin().await?;
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO tag_implications (target_tag_patterns) VALUES ('[]'::jsonb) RETURNING id",
    )
    .fetch_one(&mut *tx)
    .await?;
    write_rule(&mut tx, id, payload).await?;
    tx.commit().await?;
    implication_json(pool, id).await
}

pub async fn update(state: &AppState, id: i64, payload: &Value) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let mut tx = pool.begin().await?;
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM tag_implications WHERE id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(AppError::NotFound);
    }
    write_rule(&mut tx, id, payload).await?;
    tx.commit().await?;
    implication_json(pool, id).await
}

pub async fn delete(state: &AppState, id: i64) -> AppResult<()> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    sqlx::query("DELETE FROM tag_implications WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn rules(state: &AppState) -> AppResult<Vec<Rule>> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let rows = sqlx::query_as::<_, (String, String, String)>(
        "SELECT COALESCE(ti.target_tag_patterns::text, '[]'), \
         COALESCE((SELECT json_agg(t.name) FROM implication_targets x JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]'::json)::text, \
         COALESCE((SELECT json_agg(t.name) FROM implication_implied x JOIN tags t ON t.id = x.tag_id WHERE x.implication_id = ti.id), '[]'::json)::text \
         FROM tag_implications ti",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(patterns, targets, implied)| Rule {
            patterns: parse_names(&patterns),
            targets: parse_names(&targets),
            implied: parse_names(&implied),
        })
        .collect())
}

fn expand_with_rules(
    rules: &[Rule],
    input: &[String],
    seeds: &[String],
) -> (Vec<String>, Map<String, Value>) {
    let mut active: Vec<String> = input.to_vec();
    let mut implied_by: Map<String, Value> = Map::new();
    for _ in 0..10 {
        let before = active.len();
        for rule in rules {
            if !rule.targets.iter().all(|target| active.contains(target)) {
                continue;
            }
            let pattern_hits: Vec<String> = rule
                .patterns
                .iter()
                .flat_map(|pattern| {
                    active
                        .iter()
                        .filter(|name| glob_match(pattern, name))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .collect();
            if !rule
                .patterns
                .iter()
                .all(|pattern| pattern_hits.iter().any(|hit| glob_match(pattern, hit)))
            {
                continue;
            }
            let mut triggers = rule.targets.clone();
            triggers.extend(pattern_hits);
            triggers.sort();
            triggers.dedup();
            for name in &rule.implied {
                if !active.contains(name) {
                    active.push(name.clone());
                }
                if seeds.is_empty() || triggers.iter().any(|trigger| seeds.contains(trigger)) {
                    let groups = implied_by.entry(name.clone()).or_insert_with(|| json!([]));
                    if let Some(array) = groups.as_array_mut() {
                        if !array.contains(&json!(triggers)) {
                            array.push(json!(triggers));
                        }
                    }
                }
            }
        }
        if active.len() == before {
            break;
        }
    }
    let new_tags = active
        .into_iter()
        .filter(|name| !input.contains(name))
        .collect::<Vec<_>>();
    let mut sorted = new_tags;
    sorted.sort();
    sorted.dedup();
    (sorted, implied_by)
}

pub async fn expand(state: &AppState, tags: &[String], new_tags: &[String]) -> AppResult<Value> {
    let rules = rules(state).await?;
    let (implied, reasons) = expand_with_rules(&rules, tags, new_tags);
    Ok(json!({ "implied_tags": implied, "implied_by": reasons }))
}

pub async fn simulate_apply_all(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let rules = rules(state).await?;
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT m.id, COALESCE((SELECT json_agg(t.name) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id), '[]'::json)::text \
         FROM media m",
    )
    .fetch_all(pool)
    .await?;
    let mut affected = Vec::new();
    let total = rows.len();
    for (index, (media_id, names)) in rows.into_iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                total as i64,
                None,
                json!({ "checked": index + 1, "affected": affected.len() }),
            );
        }
        let current = parse_names(&names);
        let (implied, reasons) = expand_with_rules(&rules, &current, &[]);
        let added = implied
            .into_iter()
            .filter(|name| !current.contains(name))
            .collect::<Vec<_>>();
        if !added.is_empty() {
            affected
                .push(json!({ "media_id": media_id, "added_tags": added, "implied_by": reasons }));
        }
    }
    Ok(json!({ "affected_media": affected }))
}

pub async fn backfill(state: &AppState, handle: Option<&JobHandle>) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let rules = rules(state).await?;
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT m.id, COALESCE((SELECT json_agg(t.name) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id), '[]'::json)::text \
         FROM media m",
    )
    .fetch_all(pool)
    .await?;
    let mut updated_media = 0i64;
    let mut updated_tags = 0i64;
    let total = rows.len();
    for (index, (media_id, names)) in rows.into_iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                total as i64,
                None,
                json!({ "updated_tags": updated_tags, "updated_media": updated_media }),
            );
        }
        let current = parse_names(&names);
        let (implied, reasons) = expand_with_rules(&rules, &current, &[]);
        let mut media_updated = 0i64;
        for name in implied {
            if !current.contains(&name) {
                continue;
            }
            if let Some(groups) = reasons.get(&name) {
                let result = sqlx::query(
                    "UPDATE media_tags SET implied = true, implied_by = $1::jsonb \
                     WHERE media_id = $2 AND tag_id = (SELECT id FROM tags WHERE lower(name) = lower($3))",
                )
                .bind(groups.to_string())
                .bind(media_id)
                .bind(&name)
                .execute(pool)
                .await?;
                media_updated += result.rows_affected() as i64;
                updated_tags += result.rows_affected() as i64;
            }
        }
        if media_updated > 0 {
            updated_media += 1;
        }
    }
    Ok(json!({
        "status": "success",
        "updated_media_count": updated_media,
        "updated_tags_count": updated_tags
    }))
}

pub async fn simulate_apply_aliases(
    state: &AppState,
    handle: Option<&JobHandle>,
) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let aliases = sqlx::query_as::<_, (String, String)>(
        "SELECT a.alias_name, t.name FROM tag_aliases a JOIN tags t ON t.id = a.target_tag_id",
    )
    .fetch_all(pool)
    .await?;
    let alias_map: std::collections::HashMap<String, String> = aliases.into_iter().collect();
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT m.id, COALESCE((SELECT json_agg(t.name) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id), '[]'::json)::text \
         FROM media m",
    )
    .fetch_all(pool).await?;
    let mut affected = Vec::new();
    let total = rows.len();
    for (index, (media_id, names)) in rows.into_iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                total as i64,
                None,
                json!({ "checked": index + 1, "affected": affected.len() }),
            );
        }
        let current = parse_names(&names);
        let removed = current
            .iter()
            .filter(|name| alias_map.contains_key(*name))
            .cloned()
            .collect::<Vec<_>>();
        let mut added = removed
            .iter()
            .filter_map(|name| alias_map.get(name).cloned())
            .collect::<Vec<_>>();
        added.retain(|name| !current.contains(name));
        added.sort();
        added.dedup();
        if !added.is_empty() || !removed.is_empty() {
            affected.push(
                json!({ "media_id": media_id, "added_tags": added, "removed_tags": removed }),
            );
        }
    }
    Ok(json!({ "affected_media": affected }))
}

pub async fn simulate_apply_tag_ratings(
    state: &AppState,
    handle: Option<&JobHandle>,
) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let rated = sqlx::query_as::<_, (String, String)>(
        "SELECT t.name, t.rating::text FROM tags t WHERE t.rating IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let rating_map: std::collections::HashMap<String, String> = rated.into_iter().collect();
    if rating_map.is_empty() {
        return Ok(json!({ "affected_media": [] }));
    }
    let rows = sqlx::query_as::<_, (i64, String, String)>(
        "SELECT m.id, m.rating::text, COALESCE((SELECT json_agg(t.name) FROM media_tags mt JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id), '[]') \
         FROM media m WHERE m.rating <> 'explicit'::rating_enum",
    )
    .fetch_all(pool).await?;
    let rank = |rating: &str| match rating {
        "explicit" => 3,
        "questionable" => 2,
        _ => 1,
    };
    let mut affected = Vec::new();
    let total = rows.len();
    for (index, (media_id, current, names)) in rows.into_iter().enumerate() {
        if let Some(handle) = handle {
            handle.progress(
                index as i64 + 1,
                total as i64,
                None,
                json!({ "checked": index + 1, "affected": affected.len() }),
            );
        }
        let mut escalated = current.clone();
        for name in parse_names(&names) {
            if let Some(rating) = rating_map.get(&name) {
                if rank(rating) > rank(&escalated) {
                    escalated = rating.clone();
                }
            }
        }
        if escalated != current {
            affected.push(
                json!({ "media_id": media_id, "current_rating": current, "new_rating": escalated }),
            );
        }
    }
    Ok(json!({ "affected_media": affected }))
}

pub async fn cleanup_aliased_tags(state: &AppState) -> AppResult<Value> {
    let pool = state.inner.pool.as_ref().ok_or(AppError::NotFound)?;
    let result = sqlx::query(
        "DELETE FROM tags WHERE lower(name) IN (SELECT lower(alias_name) FROM tag_aliases)",
    )
    .execute(pool)
    .await?;
    Ok(json!({ "deleted_count": result.rows_affected() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_patterns_match_tag_names() {
        assert!(glob_match("*_eyes", "blue_eyes"));
        assert!(glob_match("solo", "solo"));
        assert!(!glob_match("*_eyes", "blue_hair"));
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    // Reference semantics for glob_match: '?' matches exactly one character,
    // '*' matches zero or more characters (including '/'), every other
    // character matches literally (case-sensitive), and the whole name must
    // be consumed.
    fn exp_reference_match(pattern: &[char], name: &[char]) -> bool {
        if pattern.is_empty() {
            return name.is_empty();
        }
        match pattern[0] {
            '*' => {
                exp_reference_match(&pattern[1..], name)
                    || (!name.is_empty() && exp_reference_match(pattern, &name[1..]))
            }
            '?' => !name.is_empty() && exp_reference_match(&pattern[1..], &name[1..]),
            literal => {
                !name.is_empty()
                    && name[0] == literal
                    && exp_reference_match(&pattern[1..], &name[1..])
            }
        }
    }

    fn exp_char() -> impl Strategy<Value = char> {
        prop_oneof![
            Just('a'),
            Just('b'),
            Just('_'),
            Just('/'),
            Just('*'),
            Just('?'),
        ]
    }

    fn exp_small_string() -> impl Strategy<Value = String> {
        prop::collection::vec(exp_char(), 0..=6).prop_map(|chars| chars.into_iter().collect())
    }

    fn exp_tag() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("a".to_string()),
            Just("b".to_string()),
            Just("c".to_string()),
        ]
    }

    fn exp_rule() -> impl Strategy<Value = Rule> {
        (
            prop::collection::vec(exp_tag(), 0..=2),
            prop::collection::vec(exp_small_string(), 0..=2),
            prop::collection::vec(exp_tag(), 0..=2),
        )
            .prop_map(|(targets, patterns, implied)| Rule {
                targets,
                patterns,
                implied,
            })
    }

    proptest! {
        #[test]
        fn exp_glob_match_agrees_with_reference(
            pattern in exp_small_string(),
            name in exp_small_string(),
        ) {
            let p: Vec<char> = pattern.chars().collect();
            let n: Vec<char> = name.chars().collect();
            prop_assert_eq!(
                glob_match(&pattern, &name),
                exp_reference_match(&p, &n),
                "pattern={:?}, name={:?}",
                pattern,
                name
            );
        }

        #[test]
        fn exp_expand_terminates_and_excludes_input_tags(
            rules in prop::collection::vec(exp_rule(), 0..=4),
            input in prop::collection::vec(exp_tag(), 0..=6),
            seeds in prop::collection::vec(exp_tag(), 0..=3),
        ) {
            let (implied, _reasons) = expand_with_rules(&rules, &input, &seeds);
            for tag in &implied {
                prop_assert!(!input.contains(tag), "input tag returned as implied: {:?}", tag);
            }

            // The helper is pure and loop-bounded; from the closed set it must
            // reach a fixpoint (the tiny tag alphabet keeps that within the
            // hard 10-iteration cap).
            let mut closed = input.clone();
            for tag in &implied {
                if !closed.contains(tag) {
                    closed.push(tag.clone());
                }
            }
            let (again, _) = expand_with_rules(&rules, &closed, &seeds);
            prop_assert!(again.is_empty(), "expansion did not reach a fixpoint: {again:?}");
        }
    }
}
