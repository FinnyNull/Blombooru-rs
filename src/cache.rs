//! Read-through cache for expensive JSON responses.
//!
//! Correctness model: every cached payload is tagged with `catalog_revision()`
//! from Postgres. The revision is incremented by statement-level triggers on
//! every table that can change a cached payload (see migration
//! `20261204000001_exp_catalog_cache.sql`). A cache entry is only served when
//! its revision matches the current one, so any write - through this process,
//! another process, or psql - invalidates it without extra code.
//!
//! Entries are bounded; when the map is full we drop entries from older
//! revisions first, then an arbitrary entry, keeping memory flat.

use crate::error::{AppError, AppResult};
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

const MAX_ENTRIES: usize = 192;

struct Entry {
    rev: i64,
    etag: Arc<str>,
    json: Bytes,
    gzip: Mutex<Option<Bytes>>,
}

#[derive(Default)]
pub struct ResponseCache {
    entries: Mutex<HashMap<String, Arc<Entry>>>,
}

/// Short, stable ETag for a (revision, cache key) pair.
pub fn etag(rev: i64, key: &str) -> String {
    // FNV-1a: cheap and stable across restarts for the same key/revision.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{rev:x}-{hash:016x}")
}

impl ResponseCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a cached payload for `key` if it was built at `rev`.
    pub async fn get(&self, rev: i64, key: &str) -> Option<Cached> {
        let entries = self.entries.lock().await;
        entries
            .get(key)
            .filter(|entry| entry.rev == rev)
            .map(|entry| Cached(entry.clone()))
    }

    /// Stores `json` for `key`. `etag` should come from [`etag`].
    pub async fn insert(&self, rev: i64, key: String, etag: String, json: Vec<u8>) {
        let mut entries = self.entries.lock().await;
        if entries.len() >= MAX_ENTRIES {
            entries.retain(|_, entry| entry.rev == rev);
            if entries.len() >= MAX_ENTRIES {
                if let Some(victim) = entries.keys().next().cloned() {
                    entries.remove(&victim);
                }
            }
        }
        entries.insert(
            key,
            Arc::new(Entry {
                rev,
                etag: Arc::from(etag),
                json: Bytes::from(json),
                gzip: Mutex::new(None),
            }),
        );
    }
}

pub struct Cached(Arc<Entry>);

impl Cached {
    /// Builds the response, honouring `If-None-Match` (304) and
    /// `Accept-Encoding: gzip` (pre-compressed once per revision).
    pub async fn respond(&self, headers: &HeaderMap) -> Response {
        let tag = format!("\"{}\"", self.0.etag);
        let tag_value = HeaderValue::from_str(&tag).expect("etag is header-safe");

        if let Some(inm) = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
        {
            if inm.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == tag || candidate == "*"
            }) {
                let mut response = StatusCode::NOT_MODIFIED.into_response();
                response.headers_mut().insert(header::ETAG, tag_value);
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, no_cache());
                response
                    .headers_mut()
                    .insert(header::VARY, accept_encoding());
                return response;
            }
        }

        let wants_gzip = headers
            .get(header::ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value.split(',').any(|part| {
                    part.trim()
                        .split(';')
                        .next()
                        .is_some_and(|encoding| encoding.eq_ignore_ascii_case("gzip"))
                })
            })
            .unwrap_or(false);

        let mut response = if wants_gzip {
            let mut slot = self.0.gzip.lock().await;
            if slot.is_none() {
                *slot = Some(gzip_bytes(&self.0.json));
            }
            let body = slot.clone().expect("gzip body was just built");
            let mut response = Response::new(Body::from(body));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            response
                .headers_mut()
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            response
        } else {
            let mut response = Response::new(Body::from(self.0.json.clone()));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            response
        };

        response.headers_mut().insert(header::ETAG, tag_value);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, no_cache());
        response
            .headers_mut()
            .insert(header::VARY, accept_encoding());
        response
    }
}

impl ResponseCache {
    /// Serves `key` from cache at `rev`, or builds it with `build`, caches the
    /// serialized JSON, and serves it. The build runs at most once per miss.
    pub async fn respond_json<F, Fut>(
        &self,
        rev: i64,
        key: &str,
        headers: &HeaderMap,
        build: F,
    ) -> AppResult<Response>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<serde_json::Value>>,
    {
        if let Some(cached) = self.get(rev, key).await {
            return Ok(cached.respond(headers).await);
        }
        let value = build().await?;
        let body = serde_json::to_vec(&value)?;
        let tag = etag(rev, key);
        self.insert(rev, key.to_string(), tag, body).await;
        let cached = self
            .get(rev, key)
            .await
            .ok_or_else(|| AppError::Internal("response cache lost an insert".into()))?;
        Ok(cached.respond(headers).await)
    }
}

fn no_cache() -> HeaderValue {
    HeaderValue::from_static("private, no-cache")
}

fn accept_encoding() -> HeaderValue {
    HeaderValue::from_static("accept-encoding")
}

fn gzip_bytes(input: &[u8]) -> Bytes {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    if encoder.write_all(input).is_err() {
        return Bytes::from(input.to_vec());
    }
    match encoder.finish() {
        Ok(bytes) => Bytes::from(bytes),
        Err(_) => Bytes::from(input.to_vec()),
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn exp_etag_is_deterministic(rev in any::<i64>(), key in "\\PC*") {
            prop_assert_eq!(etag(rev, &key), etag(rev, &key));
        }

        #[test]
        fn exp_etag_is_non_empty_and_header_safe(rev in any::<i64>(), key in "\\PC*") {
            let tag = etag(rev, &key);
            prop_assert!(!tag.is_empty());
            prop_assert!(
                tag.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-'),
                "etag has a non-header-safe byte: {:?}",
                tag
            );
            let header = format!("\"{}\"", tag);
            prop_assert!(HeaderValue::from_str(&header).is_ok());
        }

        #[test]
        fn exp_etag_changes_with_revision(rev in any::<i64>(), key in "\\PC*") {
            // No injectivity claim: FNV-1a can collide for different keys.
            prop_assert_ne!(etag(rev, &key), etag(rev.wrapping_add(1), &key));
        }
    }
}
