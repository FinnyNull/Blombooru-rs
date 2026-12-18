use crate::error::{AppError, AppResult};
use crate::models::User;
use crate::state::AppState;
use argon2::password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use axum::http::{HeaderMap, Uri};
use chrono::{Duration, Utc};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const SESSION_DAYS: i64 = 30;

#[derive(Debug, Clone)]
pub struct AuthContext {
    pub user: Option<User>,
    pub permission: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    sub: String,
    exp: i64,
    iat: i64,
    ver: i32,
}

pub fn hash_password(password: &str) -> AppResult<String> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|error| AppError::PasswordHash(error.to_string()))?
        .to_string())
}

/// Classic Python Blombooru stored PBKDF2-HMAC-SHA256 hashes as
/// `<64-hex-char salt>$<64-hex-char hash>` with 100,000 iterations.
fn parse_legacy_pbkdf2_hash(encoded: &str) -> Option<(&str, &str)> {
    let (salt, hash) = encoded.split_once('$')?;
    if salt.len() != 64
        || hash.len() != 64
        || !salt.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some((salt, hash))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let mut hasher = Sha256::new();
        hasher.update(key);
        key_block[..32].copy_from_slice(&hasher.finalize());
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; 64];
    let mut outer_pad = [0x5cu8; 64];
    for index in 0..64 {
        inner_pad[index] ^= key_block[index];
        outer_pad[index] ^= key_block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(data);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut block = hmac_sha256(password, &salt_block);
    let mut derived = block;
    for _ in 1..iterations {
        block = hmac_sha256(password, &block);
        for (accumulator, byte) in derived.iter_mut().zip(block.iter()) {
            *accumulator ^= *byte;
        }
    }
    derived
}

fn verify_legacy_pbkdf2(password: &str, salt: &str, expected_hex: &str) -> bool {
    const ITERATIONS: u32 = 100_000;
    let Ok(expected) = hex::decode(expected_hex) else {
        return false;
    };
    let derived = pbkdf2_sha256(password.as_bytes(), salt.as_bytes(), ITERATIONS);
    expected.len() == derived.len()
        && expected
            .iter()
            .zip(derived.iter())
            .fold(0u8, |diff, (left, right)| diff | (left ^ right))
            == 0
}

pub fn is_legacy_password_hash(encoded: &str) -> bool {
    parse_legacy_pbkdf2_hash(encoded).is_some()
}

pub fn verify_password(password: &str, encoded: &str) -> bool {
    if let Some((salt, expected_hex)) = parse_legacy_pbkdf2_hash(encoded) {
        return verify_legacy_pbkdf2(password, salt, expected_hex);
    }
    PasswordHash::new(encoded).ok().is_some_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    })
}

pub fn create_token(state: &AppState, username: &str, version: i32) -> AppResult<String> {
    let now = Utc::now();
    let claims = Claims {
        sub: username.to_owned(),
        exp: (now + Duration::days(SESSION_DAYS)).timestamp(),
        iat: now.timestamp(),
        ver: version,
    };
    let key = EncodingKey::from_secret(state.inner.config.secret_key.as_slice())?;
    Ok(encode(&Header::new(Algorithm::HS256), &claims, &key)?)
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?.to_str().ok()?;
    raw.split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_owned())
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("authorization")?.to_str().ok()?;
    value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .map(str::to_owned)
}

fn api_key_from_headers(headers: &HeaderMap) -> Option<String> {
    use base64::Engine;
    let value = headers.get("authorization")?.to_str().ok()?;
    if let Some(token) = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
    {
        return token.starts_with("blom_").then(|| token.to_owned());
    }
    if value.starts_with("blom_") {
        return Some(value.to_owned());
    }
    if let Some(encoded) = value.strip_prefix("Basic ") {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        let decoded = String::from_utf8(decoded).ok()?;
        let (_, password) = decoded.split_once(':')?;
        return password.starts_with("blom_").then(|| password.to_owned());
    }
    None
}

/// Query-string API keys are a Danbooru compatibility feature only; they are
/// ignored everywhere else so they cannot leak into non-compat access logs.
fn query_api_key(uri: &Uri) -> Option<String> {
    let path = uri.path();
    if !(path.starts_with("/api/media")
        || path.starts_with("/api/tags")
        || path.starts_with("/api/posts"))
    {
        return None;
    }
    let query = uri.query()?;
    query.split('&').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key == "api_key").then(|| value.to_owned())
    })
}

pub async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
) -> AppResult<AuthContext> {
    let Some(pool) = state.inner.pool.as_ref() else {
        return Ok(AuthContext {
            user: None,
            permission: "read".into(),
        });
    };

    if let Some(token) = bearer_token(headers).or_else(|| cookie_value(headers, "admin_token")) {
        if !token.starts_with("blom_") {
            if let Some(user) = user_from_token(state, pool, &token).await? {
                return Ok(AuthContext {
                    user: Some(user),
                    permission: "admin".into(),
                });
            }
        }
    }

    if let Some(key) = api_key_from_headers(headers).or_else(|| query_api_key(uri)) {
        if key.starts_with("blom_") {
            if let Some((user, permission)) = user_from_api_key_with_permission(pool, &key).await? {
                return Ok(AuthContext {
                    user: Some(user),
                    permission,
                });
            }
        }
    }

    Ok(AuthContext {
        user: None,
        permission: "read".into(),
    })
}

async fn user_from_token(
    state: &AppState,
    pool: &sqlx::PgPool,
    token: &str,
) -> AppResult<Option<User>> {
    let validation = Validation::new(Algorithm::HS256);
    let Ok(key) = DecodingKey::from_secret(state.inner.config.secret_key.as_slice()) else {
        return Ok(None);
    };
    let data = match decode::<Claims>(token, &key, &validation) {
        Ok(data) => data,
        Err(_) => return Ok(None),
    };
    match crate::db::find_user_by_username(pool, &data.claims.sub).await? {
        Some(user) if user.token_version == data.claims.ver => Ok(Some(user)),
        _ => Ok(None),
    }
}

async fn user_from_api_key_with_permission(
    pool: &sqlx::PgPool,
    key: &str,
) -> AppResult<Option<(User, String)>> {
    let hash = hex::encode(Sha256::digest(key.as_bytes()));
    let row = sqlx::query_as::<_, (i64, String, String, i32, String)>(
        "SELECT u.id, u.username, u.password_hash, u.token_version, k.permission FROM api_keys k \
         JOIN users u ON u.id = k.user_id WHERE k.key_hash = $1 AND k.is_active = true",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    let row = row.map(|(id, username, password_hash, token_version, permission)| {
        (
            User {
                id,
                username,
                password_hash,
                token_version,
            },
            permission,
        )
    });
    if row.is_some() {
        sqlx::query(
            "UPDATE api_keys SET last_used_at = now() WHERE key_hash = $1 \
             AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')",
        )
        .bind(hex::encode(Sha256::digest(key.as_bytes())))
        .execute(pool)
        .await?;
    }
    Ok(row)
}

pub async fn require_write(state: &AppState, headers: &HeaderMap, uri: &Uri) -> AppResult<User> {
    let auth = authenticate(state, headers, uri).await?;
    let Some(user) = auth.user else {
        return Err(AppError::Unauthorized);
    };
    if !matches!(auth.permission.as_str(), "write" | "admin") {
        return Err(AppError::Forbidden);
    }
    Ok(user)
}

/// Admin gate for privileged features. Demo/local-gallery mode has no accounts,
/// so it is exempt; every other mode requires real admin credentials.
pub async fn require_admin_or_demo(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
) -> AppResult<()> {
    if state.inner.demo_mode {
        return Ok(());
    }
    require_admin(state, headers, uri).await.map(|_| ())
}

pub async fn require_admin(state: &AppState, headers: &HeaderMap, uri: &Uri) -> AppResult<User> {
    let auth = authenticate(state, headers, uri).await?;
    let Some(user) = auth.user else {
        return Err(AppError::Unauthorized);
    };
    if auth.permission != "admin" {
        return Err(AppError::Forbidden);
    }
    Ok(user)
}

pub fn session_cookie(token: &str, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "admin_token={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{secure}",
        SESSION_DAYS * 86400
    )
}

pub fn admin_mode_cookie(enabled: bool, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("admin_mode={enabled}; Path=/; SameSite=Lax{secure}")
}

pub fn clear_session_cookies(secure: bool) -> Vec<String> {
    let secure = if secure { "; Secure" } else { "" };
    vec![
        format!("admin_token=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}"),
        format!("admin_mode=; Path=/; SameSite=Lax; Max-Age=0{secure}"),
    ]
}

pub fn generate_api_key() -> (String, String, String) {
    let key = format!("blom_{}", uuid::Uuid::new_v4().simple());
    let hash = hex::encode(Sha256::digest(key.as_bytes()));
    let prefix = key[..12.min(key.len())].to_owned();
    (key, hash, prefix)
}

pub fn flatten_translations(
    value: &serde_json::Value,
    prefix: &str,
    output: &mut HashMap<String, String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_translations(value, &path, output);
            }
        }
        serde_json::Value::String(text) => {
            output.insert(prefix.to_owned(), text.clone());
        }
        _ => {}
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    fn cookie_name() -> impl Strategy<Value = String> {
        prop::collection::vec(b'a'..=b'z', 1..9)
            .prop_map(|bytes| bytes.into_iter().map(char::from).collect())
    }

    fn cookie_value_text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![(b'a'..=b'z'), Just(b'='), Just(b'_'), Just(b'-')],
            1..12,
        )
        .prop_map(|bytes| {
            let mut text: String = bytes.into_iter().map(char::from).collect();
            text.push('='); // always exercise a value that contains '='
            text
        })
    }

    fn token_text() -> impl Strategy<Value = String> {
        prop::collection::vec(b'a'..=b'z', 1..16).prop_map(|bytes| {
            format!(
                "tok_{}",
                bytes.into_iter().map(char::from).collect::<String>()
            )
        })
    }

    fn cookie_header(raw: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(raw)
                .expect("generated cookie bytes are valid header bytes"),
        );
        headers
    }

    proptest! {
        #[test]
        fn exp_cookie_value_exact_match_preserves_equals(
            name in cookie_name(),
            value in cookie_value_text(),
        ) {
            // The fixed cookie names contain '_' so they can never collide with
            // a generated name (which is letters only).
            let raw = format!("other_1=dark; {name}={value}; other_2=true");
            let headers = cookie_header(&raw);
            prop_assert_eq!(cookie_value(&headers, &name), Some(value));

            let longer = format!("{name}_x");
            prop_assert_eq!(cookie_value(&headers, &longer), None);
            let preceded = format!("x_{name}");
            prop_assert_eq!(cookie_value(&headers, &preceded), None);
        }

        #[test]
        fn exp_cookie_value_prefix_suffix_not_matched(
            name in cookie_name(),
            extra in cookie_name(),
        ) {
            let long_name = format!("{name}{extra}");
            let headers = cookie_header(&format!("{long_name}=v; other_1=x"));
            // `name` is a prefix of `long_name`; `extra` is a suffix.
            prop_assert_eq!(cookie_value(&headers, &name), None);
            prop_assert_eq!(cookie_value(&headers, &extra), None);
            prop_assert_eq!(cookie_value(&headers, &long_name), Some("v".to_owned()));
        }

        #[test]
        fn exp_cookie_value_malformed_never_panics(
            raw_bytes in prop::collection::vec(
                prop_oneof![
                    (b'a'..=b'z'),
                    Just(b';'),
                    Just(b'='),
                    Just(b' '),
                    Just(b'_'),
                    Just(b':'),
                ],
                0..40,
            ),
            name in cookie_name(),
        ) {
            let raw: String = raw_bytes.into_iter().map(char::from).collect();
            let headers = cookie_header(&raw);
            if let Some(value) = cookie_value(&headers, &name) {
                // The returned value is always a slice of the original header.
                prop_assert!(raw.contains(&value));
            }
        }

        #[test]
        fn exp_session_cookie_attributes(
            token in token_text(),
            secure in any::<bool>(),
        ) {
            let cookie = session_cookie(&token, secure);
            prop_assert!(cookie.contains("HttpOnly"));
            prop_assert!(cookie.contains("Path=/"));
            prop_assert!(cookie.contains("Max-Age=2592000"));
            prop_assert_eq!(cookie.contains("Secure"), secure);
            prop_assert_eq!(cookie.matches(&token).count(), 1);
        }
    }

    /// Randomness makes a proptest strategy awkward here, so use a fixed sample set.
    #[test]
    fn exp_generate_api_key_structure() {
        for _ in 0..64 {
            let (key, hash, prefix) = generate_api_key();
            assert!(key.starts_with("blom_"));
            assert_eq!(
                hash,
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(key.as_bytes()))
            );
            assert_eq!(prefix, &key[..12]);
        }
    }

    fn json_strategy(depth: u32) -> proptest::strategy::BoxedStrategy<serde_json::Value> {
        let leaf = prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            any::<i32>().prop_map(|number| serde_json::Value::Number(number.into())),
            any::<String>().prop_map(serde_json::Value::String),
        ]
        .boxed();
        if depth == 0 {
            return leaf;
        }
        prop_oneof![
            leaf,
            prop::collection::vec(json_strategy(depth - 1), 0..4)
                .prop_map(serde_json::Value::Array),
            prop::collection::vec((any::<String>(), json_strategy(depth - 1)), 0..4)
                .prop_map(|entries| serde_json::Value::Object(entries.into_iter().collect())),
        ]
        .boxed()
    }

    proptest! {
        #[test]
        fn exp_flatten_translations_never_panics(
            value in json_strategy(3),
            prefix in any::<String>(),
        ) {
            let mut output = HashMap::new();
            flatten_translations(&value, &prefix, &mut output);
            // At depth 3 with at most 4 children per node there are at most 64 leaves.
            prop_assert!(output.len() <= 64);
        }
    }

    fn has_no_empty_segment(key: &str) -> bool {
        !key.is_empty() && !key.starts_with('.') && !key.ends_with('.') && !key.contains("..")
    }

    fn json_with_tricky_keys() -> proptest::strategy::BoxedStrategy<serde_json::Value> {
        prop_oneof![
            Just(serde_json::json!({ "": "value" })),
            Just(serde_json::json!({ "a": { "": "value" } })),
            Just(serde_json::json!({ "a": { "..": "value" } })),
            json_strategy(3),
        ]
        .boxed()
    }

    proptest! {
        #[test]
        #[ignore = "EXP counterexample: an empty object key emits output key \"\" (or \"a.\" under prefix a), which contains an empty path segment"]
        fn exp_flatten_translations_no_empty_path_segments(
            value in json_with_tricky_keys(),
            prefix in any::<String>(),
        ) {
            let mut output = HashMap::new();
            flatten_translations(&value, &prefix, &mut output);
            prop_assert!(output.keys().all(|key| has_no_empty_segment(key)));
        }
    }
}

#[cfg(test)]
mod exp_counterexamples {
    use super::*;

    #[test]
    #[ignore = "EXP counterexample: an empty translation key yields an empty path segment"]
    fn exp_counterexample_empty_translation_key() {
        let value = serde_json::json!({ "": "value" });
        let mut output = HashMap::new();
        flatten_translations(&value, "", &mut output);
        assert!(
            output
                .keys()
                .all(|key| !key.is_empty() && !key.split('.').any(|part| part.is_empty())),
            "empty path segment in {output:?}"
        );
    }
}
