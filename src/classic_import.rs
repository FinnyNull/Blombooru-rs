//! One-way importer for a native classic Python Blombooru PostgreSQL database.
//! Runs before the HTTP server: `blombooru-rs migrate-classic ...`.

use chrono::{DateTime, Utc};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgConnection, PgPool};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const USAGE: &str = "\
Usage: blombooru-rs migrate-classic [OPTIONS]

Import a native classic Python Blombooru PostgreSQL database into Blombooru-rs.

Options:
  --target-db <URL>    Target Blombooru-rs PostgreSQL URL (default: DATABASE_URL)
  --source-db <URL>    Classic Blombooru PostgreSQL URL (default: SOURCE_DATABASE_URL
                       or the target URL when both schemas share a database)
  --media-dir <PATH>   Media root containing original/ (default: MEDIA_DIR)
  --data-dir <PATH>    Optional Blombooru-rs data directory for the resumable
                       hash_index.json cache (default: DATA_DIR when set)
  --dry-run            Validate source, files, hashes and target without writing
  --merge              Allow a non-empty target: existing media matched by
                       normalized path or SHA-256 stay unchanged and only
                       missing tags/links are added; absent classic media are
                       added with their metadata and tags
  --help, -h           Show this help

The source database must have the classic Blombooru 2.1.0 schema
(blombooru_media, blombooru_tags, ...). Target rows must be empty unless
--merge is used; a real run applies Blombooru-rs migrations automatically.
Legacy hashes are converted to SHA-256 from originals under --media-dir, and
media/... paths are normalized to original/... paths. Files are only read,
never copied or modified.";

type ImportResult<T> = Result<T, String>;

pub async fn run_cli(args: &[String]) -> ImportResult<()> {
    let Some(options) = CliOptions::parse(args)? else {
        return Ok(());
    };
    run(options).await
}

struct CliOptions {
    target_db: String,
    source_db: String,
    media_dir: PathBuf,
    data_dir: Option<PathBuf>,
    dry_run: bool,
    merge: bool,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

impl CliOptions {
    fn parse(args: &[String]) -> ImportResult<Option<Self>> {
        let mut target_db = env_nonempty("DATABASE_URL");
        let mut source_db = env_nonempty("SOURCE_DATABASE_URL");
        let mut media_dir = env_nonempty("MEDIA_DIR").map(PathBuf::from);
        let mut data_dir = env_nonempty("DATA_DIR").map(PathBuf::from);
        let mut dry_run = false;
        let mut merge = false;
        let mut index = 0;

        while index < args.len() {
            let arg = args[index].as_str();
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (arg, None),
            };
            match name {
                "--help" | "-h" if inline.is_none() => {
                    println!("{USAGE}");
                    return Ok(None);
                }
                "--dry-run" if inline.is_none() => dry_run = true,
                "--merge" if inline.is_none() => merge = true,
                "--target-db" | "--source-db" | "--media-dir" | "--data-dir" => {
                    let value = match inline {
                        Some(value) if !value.trim().is_empty() => value,
                        Some(_) => return Err(format!("{name} requires a non-empty value")),
                        None => {
                            index += 1;
                            args.get(index)
                                .cloned()
                                .ok_or_else(|| format!("missing value for {name}\n\n{USAGE}"))?
                        }
                    };
                    match name {
                        "--target-db" => target_db = Some(value),
                        "--source-db" => source_db = Some(value),
                        "--media-dir" => media_dir = Some(PathBuf::from(value)),
                        "--data-dir" => data_dir = Some(PathBuf::from(value)),
                        _ => unreachable!(),
                    }
                }
                _ => return Err(format!("unknown argument: {arg}\n\n{USAGE}")),
            }
            index += 1;
        }

        let target_db =
            target_db.ok_or_else(|| format!("missing --target-db (or DATABASE_URL)\n\n{USAGE}"))?;
        let source_db = source_db.unwrap_or_else(|| target_db.clone());
        let media_dir =
            media_dir.ok_or_else(|| format!("missing --media-dir (or MEDIA_DIR)\n\n{USAGE}"))?;
        Ok(Some(Self {
            target_db,
            source_db,
            media_dir,
            data_dir,
            dry_run,
            merge,
        }))
    }
}

async fn connect_pool(url: &str, role: &str) -> ImportResult<PgPool> {
    PgPoolOptions::new()
        .max_connections(4)
        .connect(url)
        .await
        .map_err(|error| format!("could not connect to {role} database: {error}"))
}

async fn run(options: CliOptions) -> ImportResult<()> {
    let media_root = std::fs::canonicalize(&options.media_dir).map_err(|error| {
        format!(
            "media directory {} is not accessible: {error}",
            options.media_dir.display()
        )
    })?;
    if !media_root.is_dir() {
        return Err(format!(
            "media path is not a directory: {}",
            media_root.display()
        ));
    }

    let target = connect_pool(&options.target_db, "target").await?;
    let source = if options.source_db == options.target_db {
        target.clone()
    } else {
        connect_pool(&options.source_db, "source").await?
    };

    let missing_source = missing_source_tables(&source).await?;
    if !missing_source.is_empty() {
        return Err(format!(
            "classic Blombooru tables not found in the source database: {missing_source}"
        ));
    }

    let mut target_initialized = target_schema_present(&target).await?;
    if !options.dry_run {
        sqlx::migrate!("./migrations")
            .run(&target)
            .await
            .map_err(|error| format!("failed to apply target database migrations: {error}"))?;
        target_initialized = true;
    }
    let used_target_rows = if target_initialized {
        target_row_count(&target).await?
    } else {
        0
    };
    if used_target_rows > 0 && !options.merge {
        return Err(target_not_empty(used_target_rows));
    }
    let merge_existing = options.merge && used_target_rows > 0;

    let data = load_and_prepare(
        &source,
        &media_root,
        options.data_dir.as_deref(),
        options.dry_run,
    )
    .await?;

    if options.dry_run {
        println!("Source: {}", counts_line(&data));
        println!(
            "Media files: {} originals resolved under {}",
            data.media.len(),
            media_root.display()
        );
        println!(
            "Hashes: {} converted to SHA-256, {} already SHA-256",
            data.hashes_converted, data.hashes_unchanged
        );
        if merge_existing {
            let plan = plan_merge(&target, &data).await?;
            println!("{}", merge_plan_line(&plan));
            println!("Target: merge mode (existing media unchanged; missing tags/media added)");
        } else if target_initialized {
            println!("Target: schema initialized and empty");
        } else {
            println!("Target: schema not initialized (a real run applies migrations)");
        }
        println!("Dry run complete; no changes made.");
        return Ok(());
    }

    if merge_existing {
        let stats = merge_into_target(&target, &data).await?;
        println!("Merged classic Blombooru data into Blombooru-rs");
        println!("  {}", merge_plan_line(&stats));
        println!(
            "  hashes_converted={} hashes_unchanged={}",
            data.hashes_converted, data.hashes_unchanged
        );
        return Ok(());
    }

    let mut tx = target
        .begin()
        .await
        .map_err(|error| format!("could not start target transaction: {error}"))?;
    let used: i64 = sqlx::query_scalar(TARGET_ROW_COUNT_SQL)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| format!("could not inspect target tables: {error}"))?;
    if used > 0 {
        return Err(target_not_empty(used));
    }

    insert_all(&mut tx, &data).await?;
    tx.commit()
        .await
        .map_err(|error| format!("could not commit imported data: {error}"))?;

    println!("Imported classic Blombooru data into Blombooru-rs");
    println!("  {}", counts_line(&data));
    println!(
        "  hashes_converted={} hashes_unchanged={}",
        data.hashes_converted, data.hashes_unchanged
    );
    Ok(())
}

fn target_not_empty(used: i64) -> String {
    format!(
        "target Blombooru-rs tables already contain rows ({used} total); use --merge to add missing tags/media to an existing library, or run against an empty target schema"
    )
}

const TARGET_ROW_COUNT_SQL: &str = "SELECT \
    COALESCE((SELECT count(*) FROM users), 0) \
  + COALESCE((SELECT count(*) FROM media), 0) \
  + COALESCE((SELECT count(*) FROM tags), 0) \
  + COALESCE((SELECT count(*) FROM media_tags), 0) \
  + COALESCE((SELECT count(*) FROM tag_aliases), 0) \
  + COALESCE((SELECT count(*) FROM tag_implications), 0) \
  + COALESCE((SELECT count(*) FROM implication_targets), 0) \
  + COALESCE((SELECT count(*) FROM implication_implied), 0) \
  + COALESCE((SELECT count(*) FROM albums), 0) \
  + COALESCE((SELECT count(*) FROM album_media), 0) \
  + COALESCE((SELECT count(*) FROM album_hierarchy), 0) \
  + COALESCE((SELECT count(*) FROM api_keys), 0) \
  + COALESCE((SELECT count(*) FROM upload_sessions), 0) \
  + COALESCE((SELECT count(*) FROM upload_items), 0)";

async fn missing_source_tables(source: &PgPool) -> ImportResult<String> {
    let query = "SELECT string_agg(n, ', ' ORDER BY n) FROM (VALUES \
        ('blombooru_media'), ('blombooru_tags'), ('blombooru_media_tags'), \
        ('blombooru_tag_aliases'), ('blombooru_tag_implications'), \
        ('blombooru_implication_targets'), ('blombooru_implication_implied'), \
        ('blombooru_albums'), ('blombooru_album_media'), ('blombooru_album_hierarchy'), \
        ('blombooru_users'), ('blombooru_api_keys') \
    ) AS t(n) WHERE to_regclass(n) IS NULL";
    let missing: Option<String> = sqlx::query_scalar(query)
        .fetch_one(source)
        .await
        .map_err(|error| format!("could not inspect source database: {error}"))?;
    Ok(missing.unwrap_or_default())
}

async fn target_schema_present(target: &PgPool) -> ImportResult<bool> {
    sqlx::query_scalar(
        "SELECT to_regclass('_sqlx_migrations') IS NOT NULL \
            AND to_regclass('media') IS NOT NULL \
            AND to_regclass('users') IS NOT NULL",
    )
    .fetch_one(target)
    .await
    .map_err(|error| format!("could not inspect target database: {error}"))
}

async fn target_row_count(target: &PgPool) -> ImportResult<i64> {
    sqlx::query_scalar(TARGET_ROW_COUNT_SQL)
        .fetch_one(target)
        .await
        .map_err(|error| format!("could not inspect target tables: {error}"))
}

fn normalize_legacy_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.as_bytes().get(1) == Some(&b':')
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    let normalized = trimmed.replace('\\', "/");
    for part in normalized.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            value => parts.push(value),
        }
    }
    if parts.first() == Some(&"media") {
        parts.remove(0);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn normalize_optional_path(raw: Option<&str>) -> ImportResult<Option<String>> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => normalize_legacy_path(value)
            .map(Some)
            .ok_or_else(|| format!("invalid legacy media path: {value:?}")),
        None => Ok(None),
    }
}

fn resolve_media_file(media_root: &Path, relative: &str) -> Result<PathBuf, String> {
    let candidate = media_root.join(relative);
    let canonical = std::fs::canonicalize(&candidate).map_err(|error| error.to_string())?;
    if !canonical.starts_with(media_root) {
        return Err("path escapes the media directory".into());
    }
    if !canonical.is_file() {
        return Err("not a regular file".into());
    }
    Ok(canonical)
}

fn target_file_type(value: &str) -> ImportResult<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "image" => Ok("image"),
        "gif" => Ok("gif"),
        "video" => Ok("video"),
        other => Err(format!("unsupported media file_type: {other:?}")),
    }
}

fn target_rating(value: Option<&str>) -> ImportResult<&'static str> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("safe") => Ok("safe"),
        Some("questionable") => Ok("questionable"),
        Some("explicit") => Ok("explicit"),
        Some(other) => Err(format!("unsupported rating: {other:?}")),
    }
}

fn target_category(value: Option<&str>) -> ImportResult<&'static str> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("general") => Ok("general"),
        Some("artist") => Ok("artist"),
        Some("character") => Ok("character"),
        Some("copyright") => Ok("copyright"),
        Some("meta") => Ok("meta"),
        Some(other) => Err(format!("unsupported tag category: {other:?}")),
    }
}

fn target_permission(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "write" => "write",
        "admin" => "admin",
        _ => "read",
    }
}

#[derive(sqlx::FromRow)]
struct SourceUser {
    id: i64,
    username: String,
    password_hash: String,
    created_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct SourceTag {
    id: i64,
    name: String,
    category: Option<String>,
    rating: Option<String>,
    created_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct SourceMedia {
    id: i64,
    filename: String,
    path: String,
    transcoded_path: Option<String>,
    thumbnail_path: Option<String>,
    legacy_hash: Option<String>,
    phash: Option<String>,
    file_type: String,
    mime_type: Option<String>,
    file_size: Option<i64>,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<f64>,
    rating: Option<String>,
    uploaded_at: Option<DateTime<Utc>>,
    custom_date: Option<DateTime<Utc>>,
    is_shared: Option<bool>,
    share_uuid: Option<String>,
    share_ai_metadata: Option<bool>,
    share_language: Option<String>,
    source: Option<String>,
    description: Option<String>,
    parent_id: Option<i64>,
    parent_sort_position: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct SourceMediaTag {
    media_id: i64,
    tag_id: i64,
    implied: bool,
    implied_by: Option<serde_json::Value>,
}

#[derive(sqlx::FromRow)]
struct SourceTagAlias {
    id: i64,
    alias_name: String,
    target_tag_id: i64,
}

#[derive(sqlx::FromRow)]
struct SourceImplication {
    id: i64,
    target_tag_patterns: Option<serde_json::Value>,
    created_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct SourcePair {
    implication_id: i64,
    tag_id: i64,
}

#[derive(sqlx::FromRow)]
struct SourceAlbum {
    id: i64,
    name: String,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    last_modified: Option<DateTime<Utc>>,
    cached_rating: Option<String>,
    cached_media_count: Option<i32>,
    cached_direct_media_count: Option<i32>,
    sort_position: Option<i32>,
    default_sort: Option<String>,
    default_order: Option<String>,
}

#[derive(sqlx::FromRow)]
struct SourceAlbumMedia {
    album_id: i64,
    media_id: i64,
    added_at: Option<DateTime<Utc>>,
    sort_position: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct SourceAlbumHierarchy {
    parent_album_id: i64,
    child_album_id: i64,
    sort_position: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct SourceApiKey {
    id: i64,
    key_hash: String,
    key_prefix: String,
    name: Option<String>,
    user_id: i64,
    created_at: Option<DateTime<Utc>>,
    last_used_at: Option<DateTime<Utc>>,
    is_active: Option<bool>,
    permission: String,
}

#[derive(sqlx::FromRow)]
struct SourceBooruConfig {
    domain: String,
    username: Option<String>,
    api_key: Option<String>,
}

struct PreparedMedia {
    source: SourceMedia,
    normalized_path: String,
    normalized_thumbnail_path: Option<String>,
    normalized_transcoded_path: Option<String>,
    target_hash: String,
    file_size: i64,
    rating: &'static str,
    file_type: &'static str,
}

struct SourceData {
    users: Vec<SourceUser>,
    tags: Vec<SourceTag>,
    media: Vec<PreparedMedia>,
    media_tags: Vec<SourceMediaTag>,
    tag_aliases: Vec<SourceTagAlias>,
    implications: Vec<SourceImplication>,
    implication_targets: Vec<SourcePair>,
    implication_implied: Vec<SourcePair>,
    albums: Vec<SourceAlbum>,
    album_media: Vec<SourceAlbumMedia>,
    album_hierarchy: Vec<SourceAlbumHierarchy>,
    api_keys: Vec<SourceApiKey>,
    booru_configs: Vec<SourceBooruConfig>,
    hashes_converted: usize,
    hashes_unchanged: usize,
}

struct PendingHash {
    relative: String,
    path: PathBuf,
    size: u64,
    mtime: i64,
}

async fn load_and_prepare(
    source: &PgPool,
    media_root: &Path,
    data_dir: Option<&Path>,
    dry_run: bool,
) -> ImportResult<SourceData> {
    let users: Vec<SourceUser> = sqlx::query_as(
        "SELECT id::bigint AS id, username, password_hash, created_at \
         FROM blombooru_users ORDER BY id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_users: {error}"))?;

    let tags: Vec<SourceTag> = sqlx::query_as(
        "SELECT id::bigint AS id, name, category::text AS category, rating::text AS rating, created_at \
         FROM blombooru_tags ORDER BY id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_tags: {error}"))?;
    for tag in &tags {
        target_category(tag.category.as_deref())?;
        if tag.rating.is_some() {
            target_rating(tag.rating.as_deref())?;
        }
    }

    let raw_media: Vec<SourceMedia> = sqlx::query_as(
        "SELECT id::bigint AS id, filename, path, transcoded_path, thumbnail_path, \
                hash AS legacy_hash, phash, file_type::text AS file_type, mime_type, \
                file_size, width, height, duration, rating::text AS rating, uploaded_at, \
                custom_date, is_shared, share_uuid, share_ai_metadata, share_language, \
                source, description, parent_id::bigint AS parent_id, parent_sort_position \
         FROM blombooru_media ORDER BY id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_media: {error}"))?;

    let media_tags: Vec<SourceMediaTag> = sqlx::query_as(
        "SELECT media_id::bigint AS media_id, tag_id::bigint AS tag_id, implied, implied_by \
         FROM blombooru_media_tags ORDER BY media_id, tag_id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_media_tags: {error}"))?;

    let tag_aliases: Vec<SourceTagAlias> = sqlx::query_as(
        "SELECT id::bigint AS id, alias_name, target_tag_id::bigint AS target_tag_id \
         FROM blombooru_tag_aliases ORDER BY id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_tag_aliases: {error}"))?;

    let implications: Vec<SourceImplication> = sqlx::query_as(
        "SELECT id::bigint AS id, target_tag_patterns, created_at \
         FROM blombooru_tag_implications ORDER BY id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_tag_implications: {error}"))?;

    let implication_targets: Vec<SourcePair> = sqlx::query_as(
        "SELECT implication_id::bigint AS implication_id, tag_id::bigint AS tag_id \
         FROM blombooru_implication_targets ORDER BY implication_id, tag_id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_implication_targets: {error}"))?;

    let implication_implied: Vec<SourcePair> = sqlx::query_as(
        "SELECT implication_id::bigint AS implication_id, tag_id::bigint AS tag_id \
         FROM blombooru_implication_implied ORDER BY implication_id, tag_id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_implication_implied: {error}"))?;

    let albums: Vec<SourceAlbum> = sqlx::query_as(
        "SELECT id::bigint AS id, name, created_at, updated_at, last_modified, \
                cached_rating::text AS cached_rating, cached_media_count, \
                cached_direct_media_count, sort_position, default_sort, default_order \
         FROM blombooru_albums ORDER BY id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_albums: {error}"))?;

    let album_media: Vec<SourceAlbumMedia> = sqlx::query_as(
        "SELECT album_id::bigint AS album_id, media_id::bigint AS media_id, added_at, sort_position \
         FROM blombooru_album_media ORDER BY album_id, media_id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_album_media: {error}"))?;

    let album_hierarchy: Vec<SourceAlbumHierarchy> = sqlx::query_as(
        "SELECT parent_album_id::bigint AS parent_album_id, \
                child_album_id::bigint AS child_album_id, sort_position \
         FROM blombooru_album_hierarchy ORDER BY parent_album_id, child_album_id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_album_hierarchy: {error}"))?;

    let api_keys: Vec<SourceApiKey> = sqlx::query_as(
        "SELECT id::bigint AS id, key_hash, key_prefix, name, user_id::bigint AS user_id, \
                created_at, last_used_at, is_active, permission \
         FROM blombooru_api_keys ORDER BY id",
    )
    .fetch_all(source)
    .await
    .map_err(|error| format!("failed to read classic blombooru_api_keys: {error}"))?;

    let has_booru_config: bool =
        sqlx::query_scalar("SELECT to_regclass('blombooru_booru_config') IS NOT NULL")
            .fetch_one(source)
            .await
            .map_err(|error| format!("could not inspect classic booru config table: {error}"))?;
    let booru_configs = if has_booru_config {
        sqlx::query_as(
            "SELECT domain, username, api_key FROM blombooru_booru_config ORDER BY domain",
        )
        .fetch_all(source)
        .await
        .map_err(|error| format!("failed to read classic blombooru_booru_config: {error}"))?
    } else {
        Vec::new()
    };

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut prepared_base: Vec<PreparedMedia> = Vec::with_capacity(raw_media.len());
    let mut resolved_files: Vec<PathBuf> = Vec::with_capacity(raw_media.len());
    let mut file_errors: Vec<String> = Vec::new();

    for media in raw_media {
        let file_type = target_file_type(&media.file_type)
            .map_err(|error| format!("media id {}: {error}", media.id))?;
        let rating = target_rating(media.rating.as_deref())
            .map_err(|error| format!("media id {}: {error}", media.id))?;
        let normalized_path = normalize_legacy_path(&media.path)
            .ok_or_else(|| format!("media id {} has invalid path {:?}", media.id, media.path))?;
        if !seen_paths.insert(normalized_path.clone()) {
            return Err(format!(
                "multiple media rows normalize to the same path: {normalized_path}"
            ));
        }
        let normalized_thumbnail_path = normalize_optional_path(media.thumbnail_path.as_deref())
            .map_err(|error| format!("media id {} thumbnail_path: {error}", media.id))?;
        let normalized_transcoded_path = normalize_optional_path(media.transcoded_path.as_deref())
            .map_err(|error| format!("media id {} transcoded_path: {error}", media.id))?;

        match resolve_media_file(media_root, &normalized_path) {
            Ok(path) => {
                let file_size = std::fs::metadata(&path)
                    .map(|metadata| metadata.len() as i64)
                    .unwrap_or(0);
                let file_size = media
                    .file_size
                    .filter(|value| *value >= 0)
                    .unwrap_or(file_size);
                prepared_base.push(PreparedMedia {
                    source: media,
                    normalized_path,
                    normalized_thumbnail_path,
                    normalized_transcoded_path,
                    target_hash: String::new(),
                    file_size,
                    rating,
                    file_type,
                });
                resolved_files.push(path);
            }
            Err(error) => {
                file_errors.push(format!("id={} {}: {error}", media.id, normalized_path));
            }
        }
    }
    if !file_errors.is_empty() {
        let shown = file_errors
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n  ");
        let more = file_errors.len().saturating_sub(20);
        return Err(format!(
            "{} media original file(s) could not be resolved under {}:\n  {}{}",
            file_errors.len(),
            media_root.display(),
            shown,
            if more > 0 {
                format!("\n  ... and {more} more")
            } else {
                String::new()
            }
        ));
    }

    let cache_dir = data_dir.filter(|dir| dir.is_dir());
    let mut hash_index = cache_dir.map(crate::hash_index::HashIndex::load);
    let mut hashes: HashMap<String, String> = HashMap::new();
    let mut pending: Vec<PendingHash> = Vec::new();
    for (prepared, file_path) in prepared_base.iter().zip(resolved_files.iter()) {
        let (size, mtime) = crate::hash_index::file_stamp(file_path).ok_or_else(|| {
            format!(
                "could not stat original for hashing: {}",
                prepared.normalized_path
            )
        })?;
        if let Some(hash) = hash_index
            .as_ref()
            .and_then(|index| index.lookup(&prepared.normalized_path, size, mtime))
        {
            hashes.insert(prepared.normalized_path.clone(), hash.to_owned());
        } else {
            pending.push(PendingHash {
                relative: prepared.normalized_path.clone(),
                path: file_path.clone(),
                size,
                mtime,
            });
        }
    }

    const HASH_CHUNK: usize = 512;
    for chunk in pending.chunks(HASH_CHUNK) {
        let items = chunk
            .iter()
            .map(|pending| (pending.relative.clone(), pending.path.clone()))
            .collect::<Vec<_>>();
        let results = crate::hash_index::sha256_many(items).await;
        let mut chunk_hashes: HashMap<String, String> = results.into_iter().collect();
        for pending in chunk {
            let Some(hash) = chunk_hashes.remove(&pending.relative) else {
                return Err(format!(
                    "failed to read original for hashing: {}",
                    pending.relative
                ));
            };
            if let Some(index) = hash_index.as_mut() {
                index.insert(
                    pending.relative.clone(),
                    pending.size,
                    pending.mtime,
                    hash.clone(),
                );
            }
            hashes.insert(pending.relative.clone(), hash);
        }
        if !dry_run {
            if let (Some(index), Some(dir)) = (hash_index.as_ref(), cache_dir) {
                index.save(dir);
            }
        }
    }

    let mut seen_hashes: HashMap<String, String> = HashMap::new();
    let mut media: Vec<PreparedMedia> = Vec::with_capacity(prepared_base.len());
    let mut hashes_converted = 0usize;
    let mut hashes_unchanged = 0usize;
    for mut prepared in prepared_base {
        let target_hash = hashes
            .remove(&prepared.normalized_path)
            .ok_or_else(|| format!("missing computed hash for {}", prepared.normalized_path))?;
        if let Some(other) =
            seen_hashes.insert(target_hash.clone(), prepared.normalized_path.clone())
        {
            return Err(format!(
                "media {} and {} have the same SHA-256 content hash",
                prepared.source.id, other
            ));
        }
        let legacy = prepared
            .source
            .legacy_hash
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase();
        if legacy == target_hash {
            hashes_unchanged += 1;
        } else {
            hashes_converted += 1;
        }
        prepared.target_hash = target_hash;
        media.push(prepared);
    }

    Ok(SourceData {
        users,
        tags,
        media,
        media_tags,
        tag_aliases,
        implications,
        implication_targets,
        implication_implied,
        albums,
        album_media,
        album_hierarchy,
        api_keys,
        booru_configs,
        hashes_converted,
        hashes_unchanged,
    })
}

#[derive(Debug, Clone, Copy, Default)]
struct MergeStats {
    media_existing: usize,
    media_added: usize,
    tags_existing: usize,
    tags_added: usize,
    tag_links_added: usize,
    tag_links_existing: usize,
}

fn merge_plan_line(stats: &MergeStats) -> String {
    format!(
        "Merge: media_existing={} media_added={} tags_existing={} tags_added={} tag_links_added={} tag_links_existing={}",
        stats.media_existing,
        stats.media_added,
        stats.tags_existing,
        stats.tags_added,
        stats.tag_links_added,
        stats.tag_links_existing
    )
}

struct ExistingTarget {
    media_by_path: HashMap<String, i64>,
    media_by_hash: HashMap<String, i64>,
    tags_by_name: HashMap<String, i64>,
}

fn tag_key(name: &str) -> String {
    name.trim().to_lowercase()
}

async fn load_existing_target(conn: &mut PgConnection) -> ImportResult<ExistingTarget> {
    let media_rows = sqlx::query("SELECT id, path, hash FROM media ORDER BY id")
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| format!("reading existing target media: {error}"))?;
    let mut media_by_path = HashMap::new();
    let mut media_by_hash = HashMap::new();
    for row in media_rows {
        use sqlx::Row;
        let id: i64 = row.get("id");
        let path: String = row.get("path");
        let hash: String = row.get("hash");
        media_by_path.entry(path).or_insert(id);
        media_by_hash
            .entry(hash.trim().to_ascii_lowercase())
            .or_insert(id);
    }
    let tag_rows = sqlx::query("SELECT id, name FROM tags ORDER BY id")
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| format!("reading existing target tags: {error}"))?;
    let mut tags_by_name = HashMap::new();
    for row in tag_rows {
        use sqlx::Row;
        let id: i64 = row.get("id");
        let name: String = row.get("name");
        tags_by_name.entry(tag_key(&name)).or_insert(id);
    }
    Ok(ExistingTarget {
        media_by_path,
        media_by_hash,
        tags_by_name,
    })
}

async fn load_existing_link_keys(
    conn: &mut PgConnection,
    media_ids: &[i64],
) -> ImportResult<HashSet<(i64, String)>> {
    let mut links = HashSet::new();
    if media_ids.is_empty() {
        return Ok(links);
    }
    let rows = sqlx::query(
        "SELECT mt.media_id, t.name FROM media_tags mt \
         JOIN tags t ON t.id = mt.tag_id WHERE mt.media_id = ANY($1)",
    )
    .bind(media_ids.to_vec())
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| format!("reading existing target media tags: {error}"))?;
    for row in rows {
        use sqlx::Row;
        let media_id: i64 = row.get("media_id");
        let name: String = row.get("name");
        links.insert((media_id, tag_key(&name)));
    }
    Ok(links)
}

#[derive(Hash, PartialEq, Eq)]
enum MergeMediaRef {
    Existing(i64),
    New(i64),
}

async fn plan_merge(target: &PgPool, data: &SourceData) -> ImportResult<MergeStats> {
    let mut conn = target
        .acquire()
        .await
        .map_err(|error| format!("could not acquire target connection: {error}"))?;
    let existing = load_existing_target(&mut conn).await?;
    let mut stats = MergeStats::default();

    let mut source_tag_key: HashMap<i64, String> = HashMap::new();
    let mut planned_new_tags: HashSet<String> = HashSet::new();
    for tag in &data.tags {
        let key = tag_key(&tag.name);
        source_tag_key.insert(tag.id, key.clone());
        if existing.tags_by_name.contains_key(&key) {
            stats.tags_existing += 1;
        } else if planned_new_tags.insert(key) {
            stats.tags_added += 1;
        }
    }

    let mut media_refs: HashMap<i64, MergeMediaRef> = HashMap::new();
    let mut existing_media_ids = Vec::new();
    for media in &data.media {
        let matched = existing
            .media_by_path
            .get(&media.normalized_path)
            .copied()
            .or_else(|| existing.media_by_hash.get(&media.target_hash).copied());
        if let Some(id) = matched {
            stats.media_existing += 1;
            existing_media_ids.push(id);
            media_refs.insert(media.source.id, MergeMediaRef::Existing(id));
        } else {
            stats.media_added += 1;
            media_refs.insert(media.source.id, MergeMediaRef::New(media.source.id));
        }
    }

    let existing_links = load_existing_link_keys(&mut conn, &existing_media_ids).await?;
    let mut added_keys: HashSet<(MergeMediaRef, String)> = HashSet::new();
    for link in &data.media_tags {
        let Some(media_ref) = media_refs.get(&link.media_id) else {
            continue;
        };
        let Some(tag_key) = source_tag_key.get(&link.tag_id) else {
            continue;
        };
        if let MergeMediaRef::Existing(id) = media_ref {
            if existing_links.contains(&(*id, tag_key.clone())) {
                stats.tag_links_existing += 1;
                continue;
            }
        }
        let dedupe_ref = match media_ref {
            MergeMediaRef::Existing(id) => MergeMediaRef::Existing(*id),
            MergeMediaRef::New(source_id) => MergeMediaRef::New(*source_id),
        };
        if added_keys.insert((dedupe_ref, tag_key.clone())) {
            stats.tag_links_added += 1;
        }
    }
    Ok(stats)
}

async fn merge_into_target(target: &PgPool, data: &SourceData) -> ImportResult<MergeStats> {
    let mut tx = target
        .begin()
        .await
        .map_err(|error| format!("could not start target transaction: {error}"))?;
    let stats = merge_conn(&mut tx, data).await?;
    tx.commit()
        .await
        .map_err(|error| format!("could not commit merged data: {error}"))?;
    Ok(stats)
}

async fn merge_conn(conn: &mut PgConnection, data: &SourceData) -> ImportResult<MergeStats> {
    let now = Utc::now();
    let existing = load_existing_target(conn).await?;
    let mut stats = MergeStats::default();

    let mut tag_ids_by_key = existing.tags_by_name;
    let mut source_tag_target: HashMap<i64, i64> = HashMap::new();
    for tag in &data.tags {
        let key = tag_key(&tag.name);
        if let Some(&target_id) = tag_ids_by_key.get(&key) {
            source_tag_target.insert(tag.id, target_id);
            stats.tags_existing += 1;
            continue;
        }
        let category = target_category(tag.category.as_deref())?;
        let rating = if tag.rating.is_some() {
            Some(target_rating(tag.rating.as_deref())?)
        } else {
            None
        };
        let target_id: i64 = sqlx::query_scalar(
            "INSERT INTO tags (name, category, rating, post_count, created_at) \
             VALUES ($1, $2::text::tag_category_enum, $3::text::rating_enum, 0, $4) RETURNING id",
        )
        .bind(&tag.name)
        .bind(category)
        .bind(rating)
        .bind(tag.created_at.unwrap_or(now))
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| format!("inserting new tag {:?}: {error}", tag.name))?;
        tag_ids_by_key.insert(key, target_id);
        source_tag_target.insert(tag.id, target_id);
        stats.tags_added += 1;
    }

    let mut source_media_target: HashMap<i64, i64> = HashMap::new();
    let mut new_media_parents: Vec<(i64, Option<i64>)> = Vec::new();
    for media in &data.media {
        let matched = existing
            .media_by_path
            .get(&media.normalized_path)
            .copied()
            .or_else(|| existing.media_by_hash.get(&media.target_hash).copied());
        if let Some(target_id) = matched {
            source_media_target.insert(media.source.id, target_id);
            stats.media_existing += 1;
            continue;
        }
        let new_id = insert_generated_media(conn, media, now).await?;
        source_media_target.insert(media.source.id, new_id);
        new_media_parents.push((new_id, media.source.parent_id));
        stats.media_added += 1;
    }

    for (new_id, parent_source_id) in new_media_parents {
        if let Some(parent_target_id) =
            parent_source_id.and_then(|source_id| source_media_target.get(&source_id).copied())
        {
            sqlx::query("UPDATE media SET parent_id = $1 WHERE id = $2")
                .bind(parent_target_id)
                .bind(new_id)
                .execute(&mut *conn)
                .await
                .map_err(|error| format!("linking parent for merged media {new_id}: {error}"))?;
        }
    }

    for link in &data.media_tags {
        let Some(&media_id) = source_media_target.get(&link.media_id) else {
            continue;
        };
        let Some(&tag_id) = source_tag_target.get(&link.tag_id) else {
            continue;
        };
        let result = sqlx::query(
            "INSERT INTO media_tags (media_id, tag_id, implied, implied_by) \
             VALUES ($1, $2, $3, $4) ON CONFLICT (media_id, tag_id) DO NOTHING",
        )
        .bind(media_id)
        .bind(tag_id)
        .bind(link.implied)
        .bind(link.implied_by.clone())
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("merging tag link ({media_id}, {tag_id}): {error}"))?;
        if result.rows_affected() > 0 {
            stats.tag_links_added += 1;
        } else {
            stats.tag_links_existing += 1;
        }
    }

    sqlx::query(
        "UPDATE tags t SET post_count = COALESCE(counts.n, 0) \
         FROM (SELECT t2.id, count(mt.media_id)::integer AS n FROM tags t2 \
               LEFT JOIN media_tags mt ON mt.tag_id = t2.id GROUP BY t2.id) counts \
         WHERE counts.id = t.id AND t.post_count <> COALESCE(counts.n, 0)",
    )
    .execute(&mut *conn)
    .await
    .map_err(|error| format!("recomputing tag post counts: {error}"))?;

    for sql in [
        "SELECT setval(pg_get_serial_sequence('media', 'id'), COALESCE((SELECT max(id) FROM media), 0) + 1, false)",
        "SELECT setval(pg_get_serial_sequence('tags', 'id'), COALESCE((SELECT max(id) FROM tags), 0) + 1, false)",
    ] {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(&mut *conn)
            .await
            .map_err(|error| format!("resetting id sequence: {error}"))?;
    }

    sqlx::query(
        "INSERT INTO catalog_revision (id, rev) VALUES (1, 1) \
         ON CONFLICT (id) DO UPDATE SET rev = catalog_revision.rev + 1",
    )
    .execute(&mut *conn)
    .await
    .map_err(|error| format!("bumping catalog revision: {error}"))?;

    Ok(stats)
}

async fn insert_generated_media(
    conn: &mut PgConnection,
    media: &PreparedMedia,
    now: DateTime<Utc>,
) -> ImportResult<i64> {
    let uploaded_at = media.source.uploaded_at.unwrap_or(now);
    let custom_date = media.source.custom_date.unwrap_or(uploaded_at);
    let share_uuid = media
        .source
        .share_uuid
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| Uuid::parse_str(value).ok());
    let mime_type = media
        .source
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("application/octet-stream");
    sqlx::query_scalar(
        "INSERT INTO media (filename, path, transcoded_path, thumbnail_path, hash, phash, \
            file_type, mime_type, file_size, width, height, duration, rating, uploaded_at, \
            custom_date, is_shared, share_uuid, share_ai_metadata, share_language, source, \
            description, parent_sort_position) \
         VALUES ($1, $2, $3, $4, $5, $6, $7::text::media_type_enum, $8, $9, $10, $11, $12, \
            $13::text::rating_enum, $14, $15, $16, $17, $18, $19, $20, $21, $22) RETURNING id",
    )
    .bind(&media.source.filename)
    .bind(&media.normalized_path)
    .bind(&media.normalized_transcoded_path)
    .bind(&media.normalized_thumbnail_path)
    .bind(&media.target_hash)
    .bind(&media.source.phash)
    .bind(media.file_type)
    .bind(mime_type)
    .bind(media.file_size)
    .bind(media.source.width)
    .bind(media.source.height)
    .bind(media.source.duration)
    .bind(media.rating)
    .bind(uploaded_at)
    .bind(custom_date)
    .bind(media.source.is_shared.unwrap_or(false))
    .bind(share_uuid)
    .bind(media.source.share_ai_metadata.unwrap_or(false))
    .bind(&media.source.share_language)
    .bind(&media.source.source)
    .bind(&media.source.description)
    .bind(media.source.parent_sort_position)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| format!("inserting merged media {}: {error}", media.normalized_path))
}

fn counts_line(data: &SourceData) -> String {
    format!(
        "media={} tags={} media_tags={} tag_aliases={} tag_implications={} implication_targets={} implication_implied={} albums={} album_media={} album_hierarchy={} users={} api_keys={} booru_configs={}",
        data.media.len(),
        data.tags.len(),
        data.media_tags.len(),
        data.tag_aliases.len(),
        data.implications.len(),
        data.implication_targets.len(),
        data.implication_implied.len(),
        data.albums.len(),
        data.album_media.len(),
        data.album_hierarchy.len(),
        data.users.len(),
        data.api_keys.len(),
        data.booru_configs.len(),
    )
}

async fn insert_all(conn: &mut PgConnection, data: &SourceData) -> ImportResult<()> {
    let now = Utc::now();

    for user in &data.users {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(user.id)
        .bind(&user.username)
        .bind(&user.password_hash)
        .bind(user.created_at.unwrap_or(now))
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting user id {}: {error}", user.id))?;
    }

    for tag in &data.tags {
        let category = target_category(tag.category.as_deref())?;
        let rating = if tag.rating.is_some() {
            Some(target_rating(tag.rating.as_deref())?)
        } else {
            None
        };
        sqlx::query(
            "INSERT INTO tags (id, name, category, rating, post_count, created_at) \
             VALUES ($1, $2, $3::text::tag_category_enum, $4::text::rating_enum, 0, $5)",
        )
        .bind(tag.id)
        .bind(&tag.name)
        .bind(category)
        .bind(rating)
        .bind(tag.created_at.unwrap_or(now))
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting tag id {}: {error}", tag.id))?;
    }

    for media in &data.media {
        let uploaded_at = media.source.uploaded_at.unwrap_or(now);
        let custom_date = media.source.custom_date.unwrap_or(uploaded_at);
        let share_uuid = media
            .source
            .share_uuid
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .and_then(|value| Uuid::parse_str(value).ok());
        let mime_type = media
            .source
            .mime_type
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("application/octet-stream");
        sqlx::query(
            "INSERT INTO media (id, filename, path, transcoded_path, thumbnail_path, hash, phash, \
                file_type, mime_type, file_size, width, height, duration, rating, uploaded_at, \
                custom_date, is_shared, share_uuid, share_ai_metadata, share_language, source, \
                description, parent_sort_position) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8::text::media_type_enum, $9, $10, $11, $12, \
                $13, $14::text::rating_enum, $15, $16, $17, $18, $19, $20, $21, $22, $23)",
        )
        .bind(media.source.id)
        .bind(&media.source.filename)
        .bind(&media.normalized_path)
        .bind(&media.normalized_transcoded_path)
        .bind(&media.normalized_thumbnail_path)
        .bind(&media.target_hash)
        .bind(&media.source.phash)
        .bind(media.file_type)
        .bind(mime_type)
        .bind(media.file_size)
        .bind(media.source.width)
        .bind(media.source.height)
        .bind(media.source.duration)
        .bind(media.rating)
        .bind(uploaded_at)
        .bind(custom_date)
        .bind(media.source.is_shared.unwrap_or(false))
        .bind(share_uuid)
        .bind(media.source.share_ai_metadata.unwrap_or(false))
        .bind(&media.source.share_language)
        .bind(&media.source.source)
        .bind(&media.source.description)
        .bind(media.source.parent_sort_position)
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting media id {}: {error}", media.source.id))?;
    }

    for media in &data.media {
        if let Some(parent_id) = media.source.parent_id {
            sqlx::query("UPDATE media SET parent_id = $1 WHERE id = $2")
                .bind(parent_id)
                .bind(media.source.id)
                .execute(&mut *conn)
                .await
                .map_err(|error| {
                    format!("linking parent for media id {}: {error}", media.source.id)
                })?;
        }
    }

    for media_tag in &data.media_tags {
        sqlx::query(
            "INSERT INTO media_tags (media_id, tag_id, implied, implied_by) VALUES ($1, $2, $3, $4)",
        )
        .bind(media_tag.media_id)
        .bind(media_tag.tag_id)
        .bind(media_tag.implied)
        .bind(media_tag.implied_by.clone())
        .execute(&mut *conn)
        .await
        .map_err(|error| {
            format!(
                "inserting media_tags ({}, {}): {error}",
                media_tag.media_id, media_tag.tag_id
            )
        })?;
    }

    for alias in &data.tag_aliases {
        sqlx::query("INSERT INTO tag_aliases (id, alias_name, target_tag_id) VALUES ($1, $2, $3)")
            .bind(alias.id)
            .bind(&alias.alias_name)
            .bind(alias.target_tag_id)
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("inserting tag alias id {}: {error}", alias.id))?;
    }

    for implication in &data.implications {
        sqlx::query(
            "INSERT INTO tag_implications (id, target_tag_patterns, created_at) VALUES ($1, $2, $3)",
        )
        .bind(implication.id)
        .bind(implication.target_tag_patterns.clone())
        .bind(implication.created_at.unwrap_or(now))
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting tag implication id {}: {error}", implication.id))?;
    }

    for pair in &data.implication_targets {
        sqlx::query("INSERT INTO implication_targets (implication_id, tag_id) VALUES ($1, $2)")
            .bind(pair.implication_id)
            .bind(pair.tag_id)
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("inserting implication target: {error}"))?;
    }

    for pair in &data.implication_implied {
        sqlx::query("INSERT INTO implication_implied (implication_id, tag_id) VALUES ($1, $2)")
            .bind(pair.implication_id)
            .bind(pair.tag_id)
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("inserting implied tag: {error}"))?;
    }

    for album in &data.albums {
        let cached_rating = target_rating(album.cached_rating.as_deref())?;
        let created_at = album.created_at.unwrap_or(now);
        let updated_at = album.updated_at.unwrap_or(created_at);
        let last_modified = album.last_modified.unwrap_or(updated_at);
        sqlx::query(
            "INSERT INTO albums (id, name, created_at, updated_at, last_modified, cached_rating, \
                cached_media_count, cached_direct_media_count, sort_position, default_sort, default_order) \
             VALUES ($1, $2, $3, $4, $5, $6::text::rating_enum, $7, $8, $9, $10, $11)",
        )
        .bind(album.id)
        .bind(&album.name)
        .bind(created_at)
        .bind(updated_at)
        .bind(last_modified)
        .bind(cached_rating)
        .bind(album.cached_media_count.unwrap_or(0))
        .bind(album.cached_direct_media_count.unwrap_or(0))
        .bind(album.sort_position)
        .bind(&album.default_sort)
        .bind(&album.default_order)
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting album id {}: {error}", album.id))?;
    }

    for link in &data.album_media {
        sqlx::query(
            "INSERT INTO album_media (album_id, media_id, added_at, sort_position) VALUES ($1, $2, $3, $4)",
        )
        .bind(link.album_id)
        .bind(link.media_id)
        .bind(link.added_at.unwrap_or(now))
        .bind(link.sort_position)
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting album media link: {error}"))?;
    }

    for link in &data.album_hierarchy {
        sqlx::query(
            "INSERT INTO album_hierarchy (parent_album_id, child_album_id, sort_position) VALUES ($1, $2, $3)",
        )
        .bind(link.parent_album_id)
        .bind(link.child_album_id)
        .bind(link.sort_position)
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting album hierarchy link: {error}"))?;
    }

    for key in &data.api_keys {
        sqlx::query(
            "INSERT INTO api_keys (id, key_hash, key_prefix, name, user_id, created_at, last_used_at, is_active, permission) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(key.id)
        .bind(key.key_hash.trim())
        .bind(&key.key_prefix)
        .bind(&key.name)
        .bind(key.user_id)
        .bind(key.created_at.unwrap_or(now))
        .bind(key.last_used_at)
        .bind(key.is_active.unwrap_or(true))
        .bind(target_permission(&key.permission))
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("inserting API key id {}: {error}", key.id))?;
    }

    let existing_settings: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT data FROM app_settings WHERE id = 1")
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| format!("reading target settings: {error}"))?;
    let mut settings: crate::settings::Settings = existing_settings
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    settings.require_auth = true;
    let configs = data
        .booru_configs
        .iter()
        .map(|config| {
            let api_key = config.api_key.clone();
            let has_api_key = api_key.as_deref().is_some_and(|value| !value.is_empty());
            serde_json::json!({
                "domain": config.domain,
                "username": config.username.clone().unwrap_or_default(),
                "api_key": api_key,
                "has_api_key": has_api_key,
            })
        })
        .collect::<Vec<_>>();
    settings
        .extra
        .insert("booru_configs".into(), serde_json::json!(configs));
    let settings_json = serde_json::to_value(&settings)
        .map_err(|error| format!("serializing settings: {error}"))?;
    sqlx::query(
        "INSERT INTO app_settings (id, data, updated_at) VALUES (1, $1, now()) \
         ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data, updated_at = now()",
    )
    .bind(settings_json)
    .execute(&mut *conn)
    .await
    .map_err(|error| format!("saving imported settings: {error}"))?;

    sqlx::query(
        "UPDATE tags t SET post_count = COALESCE(counts.n, 0) \
         FROM (SELECT t2.id, count(mt.media_id)::integer AS n FROM tags t2 \
               LEFT JOIN media_tags mt ON mt.tag_id = t2.id GROUP BY t2.id) counts \
         WHERE counts.id = t.id AND t.post_count <> COALESCE(counts.n, 0)",
    )
    .execute(&mut *conn)
    .await
    .map_err(|error| format!("recomputing tag post counts: {error}"))?;

    for sql in [
        "SELECT setval(pg_get_serial_sequence('users', 'id'), COALESCE((SELECT max(id) FROM users), 0) + 1, false)",
        "SELECT setval(pg_get_serial_sequence('media', 'id'), COALESCE((SELECT max(id) FROM media), 0) + 1, false)",
        "SELECT setval(pg_get_serial_sequence('tags', 'id'), COALESCE((SELECT max(id) FROM tags), 0) + 1, false)",
        "SELECT setval(pg_get_serial_sequence('tag_aliases', 'id'), COALESCE((SELECT max(id) FROM tag_aliases), 0) + 1, false)",
        "SELECT setval(pg_get_serial_sequence('tag_implications', 'id'), COALESCE((SELECT max(id) FROM tag_implications), 0) + 1, false)",
        "SELECT setval(pg_get_serial_sequence('albums', 'id'), COALESCE((SELECT max(id) FROM albums), 0) + 1, false)",
        "SELECT setval(pg_get_serial_sequence('api_keys', 'id'), COALESCE((SELECT max(id) FROM api_keys), 0) + 1, false)",
    ] {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(&mut *conn)
            .await
            .map_err(|error| format!("resetting id sequence: {error}"))?;
    }

    sqlx::query(
        "INSERT INTO catalog_revision (id, rev) VALUES (1, 1) \
         ON CONFLICT (id) DO UPDATE SET rev = catalog_revision.rev + 1",
    )
    .execute(&mut *conn)
    .await
    .map_err(|error| format!("bumping catalog revision: {error}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_classic_media_paths() {
        assert_eq!(
            normalize_legacy_path("media/original/Images/foo.jpg").as_deref(),
            Some("original/Images/foo.jpg")
        );
        assert_eq!(
            normalize_legacy_path("./media\\original\\Video\\clip.mp4").as_deref(),
            Some("original/Video/clip.mp4")
        );
        assert_eq!(
            normalize_legacy_path("original/already-normalized.png").as_deref(),
            Some("original/already-normalized.png")
        );
        assert_eq!(normalize_legacy_path("media/"), None);
        assert_eq!(normalize_legacy_path("/app/media/original/a.png"), None);
        assert_eq!(normalize_legacy_path("media/original/../secret.png"), None);
        assert_eq!(normalize_legacy_path("../media/original/a.png"), None);
    }
}
