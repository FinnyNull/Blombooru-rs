#!/bin/sh
# Migrate an upstream Python Blombooru PostgreSQL database into the
# Blombooru-rs schema in place, preserving media rows, AI tags, albums and users.
# Run against a fresh target database after Blombooru-rs has applied its
# migrations once and while the web app is stopped.
set -eu

HASH_UPDATE_FILE=""
cleanup_tmp() {
    if [ -n "$HASH_UPDATE_FILE" ]; then
        rm -f "$HASH_UPDATE_FILE"
    fi
}
trap cleanup_tmp EXIT

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="${APP_DIR:-$SCRIPT_DIR}"
if [ ! -f "$APP_DIR/Containerfile" ] && [ -f "$SCRIPT_DIR/../Containerfile" ]; then
    APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
fi
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"
ENV_FILE="${ENV_FILE:-$APP_DIR/.env}"
if [ -f "$ENV_FILE" ]; then
    set -a
    . "$ENV_FILE"
    set +a
fi

usage() {
    cat <<'USAGE'
Usage: migrate-from-python.sh [--dry-run] [--media-dir DIR]

Copies upstream Python Blombooru tables (blombooru_*) into the Blombooru-rs
tables (media, tags, media_tags, albums, users, api_keys, ...), normalizes
stored paths from "media/original/..." to "original/...", converts classic
32-character MD5 media hashes to SHA-256 from the original files, and preserves
all existing tags so AI tagging does not have to be repeated.

The legacy tables must be present in the same PostgreSQL database as the Rust
schema (reuse the old pgdata volume or restore a pg_dump into a fresh database).
Start Blombooru-rs once so its migrations create the target tables, stop the web
app, then run this script.

Options:
  --dry-run, -n      Check the source and target and print row/file counts only
  --media-dir DIR    Directory containing original/, thumbnails/, transcoded/.
                     Required when legacy media rows use classic 32-character
                     MD5 hashes (normal Blombooru databases) so SHA-256 hashes
                     can be computed from the original files; also verifies that
                     every original exists. Default: $MEDIA_DIR or the sibling
                     media/ directory of the app.
  -h, --help         Show this help

Connection selection (first match wins):
  PG_CONTAINER=NAME  Run psql inside a Podman/Docker container (CONTAINER_RUNTIME
                     overrides auto-detection)
  DATABASE_URL=URL   Connect with a host psql client
  Auto-detected blombooru-postgres Podman container, then a Compose db
  container, then a host psql using PGHOST/PGPORT/PGUSER/PGDATABASE or the
  .env DB_*/POSTGRES_* values.

Environment overrides: POSTGRES_USER, POSTGRES_DB, CONTAINER_RUNTIME, ENV_FILE.
USAGE
}

DRY_RUN=0
CHECK_MEDIA_DIR="${MEDIA_DIR:-}"
if [ -z "$CHECK_MEDIA_DIR" ] && [ -d "$PERSISTENT_ROOT/media/original" ]; then
    CHECK_MEDIA_DIR="$PERSISTENT_ROOT/media"
fi

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run|-n)
            DRY_RUN=1
            ;;
        --media-dir)
            if [ $# -lt 2 ]; then
                printf 'Missing value for --media-dir\n' >&2
                exit 2
            fi
            CHECK_MEDIA_DIR="$2"
            shift
            ;;
        --media-dir=*)
            CHECK_MEDIA_DIR="${1#*=}"
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            printf 'Unknown option: %s\n\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

hash_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -- "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 -- "$1" | awk '{print $1}'
    else
        return 1
    fi
}

prepare_hash_updates() {
    md5_rows="$(query "SELECT count(*) FROM blombooru_media WHERE btrim(hash) ~ '^[0-9a-fA-F]{32}$';")"
    if [ "$md5_rows" = "0" ]; then
        return 0
    fi
    if [ -z "$CHECK_MEDIA_DIR" ]; then
        fail "$md5_rows legacy media row(s) use classic 32-character MD5 hashes. Pass --media-dir /path/to/classic/media (or set MEDIA_DIR) so SHA-256 hashes can be computed from the original files."
    fi
    if [ ! -d "$CHECK_MEDIA_DIR" ]; then
        fail "media directory not found for MD5 to SHA-256 conversion: $CHECK_MEDIA_DIR"
    fi
    if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
        fail "sha256sum or shasum is required to convert classic MD5 media hashes to SHA-256"
    fi
    list_file="$(mktemp "${TMPDIR:-/tmp}/blombooru-md5-rows.XXXXXX")"
    HASH_UPDATE_FILE="$(mktemp "${TMPDIR:-/tmp}/blombooru-hash-updates.XXXXXX")"
    : > "$HASH_UPDATE_FILE"
    query "SELECT id || E'\t' || regexp_replace(replace(btrim(path), chr(92), '/'), '^(\\./)?media/', '') FROM blombooru_media WHERE btrim(hash) ~ '^[0-9a-fA-F]{32}$' ORDER BY id;" > "$list_file"
    checked=0
    missing=0
    tab="$(printf '\t')"
    while IFS="$tab" read -r media_id rel || [ -n "$media_id" ]; do
        [ -n "$media_id" ] || continue
        checked=$((checked + 1))
        source_file="$CHECK_MEDIA_DIR/$rel"
        if [ ! -f "$source_file" ]; then
            missing=$((missing + 1))
            if [ "$missing" -le 5 ]; then
                printf 'missing original for hash conversion: %s\n' "$rel" >&2
            fi
            continue
        fi
        sha="$(hash_file "$source_file" || true)"
        if [ "${#sha}" -ne 64 ] || printf '%s' "$sha" | grep -q '[^0-9a-f]'; then
            rm -f "$list_file"
            fail "could not compute SHA-256 for $rel"
        fi
        printf "UPDATE media SET hash = '%s' WHERE id = %s;\n" "$sha" "$media_id" >> "$HASH_UPDATE_FILE"
    done < "$list_file"
    rm -f "$list_file"
    if [ "$missing" -gt 0 ]; then
        rm -f "$HASH_UPDATE_FILE"
        HASH_UPDATE_FILE=""
        fail "$missing original file(s) are missing under $CHECK_MEDIA_DIR; cannot compute SHA-256 hashes for Blombooru-rs"
    fi
    printf 'Classic MD5 hashes: converted %s media file(s) to SHA-256\n' "$checked"
}

PSQL_USER="${POSTGRES_USER:-postgres}"
PSQL_DB="${POSTGRES_DB:-blombooru}"
RUNTIME=""
CONN_MODE=""

if [ -n "${PG_CONTAINER:-}" ]; then
    RUNTIME="${CONTAINER_RUNTIME:-}"
    if [ -z "$RUNTIME" ]; then
        if command -v podman >/dev/null 2>&1; then
            RUNTIME=podman
        elif command -v docker >/dev/null 2>&1; then
            RUNTIME=docker
        fi
    fi
    [ -n "$RUNTIME" ] || fail "PG_CONTAINER is set but neither podman nor docker was found"
    CONN_MODE=container
elif [ -n "${DATABASE_URL:-}" ]; then
    command -v psql >/dev/null 2>&1 || fail "psql was not found; install the PostgreSQL client or use PG_CONTAINER"
    CONN_MODE=url
elif command -v podman >/dev/null 2>&1 && podman container exists blombooru-postgres >/dev/null 2>&1; then
    PG_CONTAINER=blombooru-postgres
    RUNTIME=podman
    CONN_MODE=container
elif command -v docker >/dev/null 2>&1; then
    if ! docker_ps_output="$(docker ps --format '{{.Names}}|{{.Image}}' 2>&1)"; then
        if command -v psql >/dev/null 2>&1; then
            CONN_MODE=host
        else
            fail "docker is installed but cannot list containers: $(printf '%s' "$docker_ps_output" | head -n 1). Check that the Docker daemon is running and your user can access it, or set PG_CONTAINER/CONTAINER_RUNTIME or DATABASE_URL."
        fi
    else
        detected="$(printf '%s\n' "$docker_ps_output" | cut -d'|' -f1 | grep -E '(^|[-_])db[-_]1$|blombooru.*(postgres|db)' | head -n 1 || true)"
        if [ -n "$detected" ]; then
            PG_CONTAINER="$detected"
            RUNTIME=docker
            CONN_MODE=container
        else
            pg_candidates="$(printf '%s\n' "$docker_ps_output" | awk -F'|' 'tolower($1) ~ /postgres/ || tolower($2) ~ /postgres/ {print $1}')"
            pg_count="$(printf '%s\n' "$pg_candidates" | grep -c . || true)"
            if [ "$pg_count" = "1" ]; then
                PG_CONTAINER="$pg_candidates"
                RUNTIME=docker
                CONN_MODE=container
            elif [ "$pg_count" -gt 1 ]; then
                fail "multiple PostgreSQL containers are running: $(printf '%s' "$pg_candidates" | tr '\n' ' '). Set PG_CONTAINER to the container holding the old Blombooru database and CONTAINER_RUNTIME=docker."
            elif command -v psql >/dev/null 2>&1; then
                CONN_MODE=host
            else
                running_names="$(printf '%s\n' "$docker_ps_output" | cut -d'|' -f1 | grep . | tr '\n' ' ' || true)"
                fail "no PostgreSQL container or psql client found (running containers: ${running_names:-none}). Set PG_CONTAINER=NAME CONTAINER_RUNTIME=docker, or set DATABASE_URL=postgres://..."
            fi
        fi
    fi
elif command -v psql >/dev/null 2>&1; then
    CONN_MODE=host
else
    fail "no PostgreSQL container or psql client found; set PG_CONTAINER or DATABASE_URL"
fi

if [ "$CONN_MODE" = "host" ]; then
    export PGHOST="${PGHOST:-${DB_HOST:-localhost}}"
    export PGPORT="${PGPORT:-${DB_PORT:-5432}}"
    export PGUSER="${PGUSER:-$PSQL_USER}"
    export PGDATABASE="${PGDATABASE:-$PSQL_DB}"
    if [ -z "${PGPASSWORD:-}" ] && [ -n "${POSTGRES_PASSWORD:-}" ]; then
        export PGPASSWORD="$POSTGRES_PASSWORD"
    fi
fi

run_psql() {
    case "$CONN_MODE" in
        container)
            if [ "$RUNTIME" = "podman" ]; then
                podman exec -i "$PG_CONTAINER" psql -X -q -v ON_ERROR_STOP=1 \
                    -U "$PSQL_USER" -d "$PSQL_DB" "$@"
            else
                docker exec -i "$PG_CONTAINER" psql -X -q -v ON_ERROR_STOP=1 \
                    -U "$PSQL_USER" -d "$PSQL_DB" "$@"
            fi
            ;;
        url)
            psql -X -q -v ON_ERROR_STOP=1 "$DATABASE_URL" "$@"
            ;;
        host)
            psql -X -q -v ON_ERROR_STOP=1 "$@"
            ;;
    esac
}

query() {
    run_psql -At -c "$1"
}

missing_source="$(query "SELECT string_agg(n, ', ' ORDER BY n) FROM (VALUES
    ('blombooru_media'), ('blombooru_tags'), ('blombooru_media_tags'),
    ('blombooru_tag_aliases'), ('blombooru_tag_implications'),
    ('blombooru_implication_targets'), ('blombooru_implication_implied'),
    ('blombooru_albums'), ('blombooru_album_media'), ('blombooru_album_hierarchy'),
    ('blombooru_users'), ('blombooru_api_keys'), ('blombooru_booru_config')
) AS t(n) WHERE to_regclass(n) IS NULL;")"
if [ -n "$missing_source" ]; then
    fail "legacy Blombooru tables not found in database $PSQL_DB: $missing_source. Reuse the old pgdata volume or restore the old pg_dump into this database first."
fi

missing_target="$(query "SELECT string_agg(n, ', ' ORDER BY n) FROM (VALUES
    ('_sqlx_migrations'), ('users'), ('app_settings'), ('media'), ('tags'),
    ('media_tags'), ('tag_aliases'), ('tag_implications'), ('implication_targets'),
    ('implication_implied'), ('albums'), ('album_media'), ('album_hierarchy'),
    ('api_keys'), ('catalog_revision')
) AS t(n) WHERE to_regclass(n) IS NULL;")"
if [ -n "$missing_target" ]; then
    fail "Blombooru-rs schema not found in database $PSQL_DB: $missing_target. Start Blombooru-rs once against this database so its migrations run, stop the web app, then re-run this script."
fi

target_rows="$(query "SELECT
    (SELECT count(*) FROM users)
  + (SELECT count(*) FROM media)
  + (SELECT count(*) FROM tags)
  + (SELECT count(*) FROM media_tags)
  + (SELECT count(*) FROM albums)
  + (SELECT count(*) FROM album_media)
  + (SELECT count(*) FROM album_hierarchy)
  + (SELECT count(*) FROM tag_aliases)
  + (SELECT count(*) FROM tag_implications)
  + (SELECT count(*) FROM implication_targets)
  + (SELECT count(*) FROM implication_implied)
  + (SELECT count(*) FROM api_keys);")"
if [ "$target_rows" != "0" ]; then
    fail "target Blombooru-rs tables already contain rows ($target_rows total). Run this migration against a fresh database before onboarding or importing media."
fi

invalid_hashes="$(query "SELECT count(*) FROM blombooru_media WHERE hash IS NULL OR (btrim(hash) !~ '^[0-9a-fA-F]{32}$' AND btrim(hash) !~ '^[0-9a-fA-F]{64}$');")"
if [ "$invalid_hashes" != "0" ]; then
    fail "$invalid_hashes legacy media row(s) have a missing or invalid hash; expected classic 32-character MD5 or 64-character SHA-256."
fi
md5_rows="$(query "SELECT count(*) FROM blombooru_media WHERE btrim(hash) ~ '^[0-9a-fA-F]{32}$';")"
if [ "$md5_rows" != "0" ] && [ -z "$CHECK_MEDIA_DIR" ]; then
    fail "$md5_rows legacy media row(s) use classic MD5 hashes. Pass --media-dir /path/to/classic/media (or set MEDIA_DIR) so SHA-256 hashes can be computed from the original files."
fi

duplicate_paths="$(query "SELECT count(*) FROM (
    SELECT regexp_replace(replace(btrim(path), chr(92), '/'), '^(\./)?media/', '') AS p
    FROM blombooru_media GROUP BY 1 HAVING count(*) > 1
) d;")"
if [ "$duplicate_paths" != "0" ]; then
    fail "$duplicate_paths normalized media path(s) collide after removing the legacy 'media/' prefix; resolve duplicates before migrating."
fi

counts_json="$(query "SELECT json_build_object(
    'media', (SELECT count(*) FROM blombooru_media),
    'tags', (SELECT count(*) FROM blombooru_tags),
    'media_tags', (SELECT count(*) FROM blombooru_media_tags),
    'albums', (SELECT count(*) FROM blombooru_albums),
    'users', (SELECT count(*) FROM blombooru_users),
    'api_keys', (SELECT count(*) FROM blombooru_api_keys)
);")"
printf 'Legacy rows: %s\n' "$counts_json"

check_legacy_files() {
    if [ -z "$CHECK_MEDIA_DIR" ]; then
        printf 'Media files: check skipped (pass --media-dir to verify originals exist)\n'
        return 0
    fi
    if [ ! -d "$CHECK_MEDIA_DIR" ]; then
        printf 'warning: media directory not found: %s\n' "$CHECK_MEDIA_DIR" >&2
        return 0
    fi
    tmp="$(mktemp "${TMPDIR:-/tmp}/blombooru-paths.XXXXXX")"
    if ! query "SELECT regexp_replace(replace(btrim(path), chr(92), '/'), '^(\./)?media/', '') FROM blombooru_media;" > "$tmp"; then
        rm -f "$tmp"
        return 1
    fi
    total=0
    missing=0
    while IFS= read -r rel || [ -n "$rel" ]; do
        [ -n "$rel" ] || continue
        total=$((total + 1))
        if [ ! -f "$CHECK_MEDIA_DIR/$rel" ]; then
            missing=$((missing + 1))
            if [ "$missing" -le 5 ]; then
                printf 'missing original: %s\n' "$rel" >&2
            fi
        fi
    done < "$tmp"
    rm -f "$tmp"
    printf 'Media files: %s checked under %s, %s missing\n' "$total" "$CHECK_MEDIA_DIR" "$missing"
    if [ "$missing" -gt 0 ]; then
        printf 'warning: some originals are not under %s; point MEDIA_DIR at the old Python media/ directory or fix paths before serving them.\n' "$CHECK_MEDIA_DIR" >&2
    fi
}

check_legacy_files

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$md5_rows" != "0" ]; then
        printf 'Classic MD5 hashes: %s row(s) will be converted to SHA-256 during the real run\n' "$md5_rows"
    fi
    printf 'Dry run complete; no changes made.\n'
    exit 0
fi

prepare_hash_updates

{
cat <<'SQL'
BEGIN;

INSERT INTO users (id, username, password_hash, created_at, token_version)
SELECT id, username, password_hash, COALESCE(created_at, now()), 0
FROM blombooru_users;

INSERT INTO tags (id, name, category, rating, post_count, created_at)
SELECT
    id,
    name,
    CASE lower(COALESCE(category::text, 'general'))
        WHEN 'artist' THEN 'artist'::tag_category_enum
        WHEN 'character' THEN 'character'::tag_category_enum
        WHEN 'copyright' THEN 'copyright'::tag_category_enum
        WHEN 'meta' THEN 'meta'::tag_category_enum
        ELSE 'general'::tag_category_enum
    END,
    CASE lower(rating::text)
        WHEN 'questionable' THEN 'questionable'::rating_enum
        WHEN 'explicit' THEN 'explicit'::rating_enum
        WHEN 'safe' THEN 'safe'::rating_enum
        ELSE NULL
    END,
    0,
    COALESCE(created_at, now())
FROM blombooru_tags;

INSERT INTO media (
    id, filename, path, transcoded_path, thumbnail_path, hash, phash,
    file_type, mime_type, file_size, width, height, duration, rating,
    uploaded_at, custom_date, is_shared, share_uuid, share_ai_metadata,
    share_language, source, description, parent_id, parent_sort_position
)
SELECT
    id,
    filename,
    regexp_replace(replace(btrim(path), chr(92), '/'), '^(\./)?media/', ''),
    NULLIF(regexp_replace(replace(btrim(transcoded_path), chr(92), '/'), '^(\./)?media/', ''), ''),
    NULLIF(regexp_replace(replace(btrim(thumbnail_path), chr(92), '/'), '^(\./)?media/', ''), ''),
    lower(btrim(hash)),
    phash,
    CASE lower(file_type::text)
        WHEN 'gif' THEN 'gif'::media_type_enum
        WHEN 'video' THEN 'video'::media_type_enum
        ELSE 'image'::media_type_enum
    END,
    COALESCE(NULLIF(mime_type, ''), 'application/octet-stream'),
    COALESCE(file_size, 0),
    width,
    height,
    duration,
    CASE lower(COALESCE(rating::text, 'safe'))
        WHEN 'questionable' THEN 'questionable'::rating_enum
        WHEN 'explicit' THEN 'explicit'::rating_enum
        ELSE 'safe'::rating_enum
    END,
    COALESCE(uploaded_at, now()),
    COALESCE(custom_date, uploaded_at, now()),
    COALESCE(is_shared, false),
    CASE
        WHEN COALESCE(share_uuid, '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
        THEN share_uuid::uuid
        ELSE NULL
    END,
    COALESCE(share_ai_metadata, false),
    share_language,
    source,
    description,
    parent_id,
    parent_sort_position
FROM blombooru_media;

SQL
if [ -n "$HASH_UPDATE_FILE" ]; then
    cat "$HASH_UPDATE_FILE"
fi
cat <<'SQL'
INSERT INTO media_tags (media_id, tag_id, implied, implied_by)
SELECT media_id, tag_id, COALESCE(implied, false), implied_by
FROM blombooru_media_tags;

INSERT INTO tag_aliases (id, alias_name, target_tag_id)
SELECT id, alias_name, target_tag_id
FROM blombooru_tag_aliases;

INSERT INTO tag_implications (id, target_tag_patterns, created_at)
SELECT id, target_tag_patterns, COALESCE(created_at, now())
FROM blombooru_tag_implications;

INSERT INTO implication_targets (implication_id, tag_id)
SELECT implication_id, tag_id
FROM blombooru_implication_targets;

INSERT INTO implication_implied (implication_id, tag_id)
SELECT implication_id, tag_id
FROM blombooru_implication_implied;

INSERT INTO albums (
    id, name, created_at, updated_at, last_modified, cached_rating,
    cached_media_count, cached_direct_media_count, sort_position,
    default_sort, default_order
)
SELECT
    id,
    name,
    COALESCE(created_at, now()),
    COALESCE(updated_at, created_at, now()),
    COALESCE(last_modified, updated_at, created_at, now()),
    CASE lower(COALESCE(cached_rating::text, 'safe'))
        WHEN 'questionable' THEN 'questionable'::rating_enum
        WHEN 'explicit' THEN 'explicit'::rating_enum
        ELSE 'safe'::rating_enum
    END,
    COALESCE(cached_media_count, 0),
    COALESCE(cached_direct_media_count, 0),
    sort_position,
    default_sort,
    default_order
FROM blombooru_albums;

INSERT INTO album_media (album_id, media_id, added_at, sort_position)
SELECT album_id, media_id, COALESCE(added_at, now()), sort_position
FROM blombooru_album_media;

INSERT INTO album_hierarchy (parent_album_id, child_album_id, sort_position)
SELECT parent_album_id, child_album_id, sort_position
FROM blombooru_album_hierarchy;

INSERT INTO api_keys (
    id, key_hash, key_prefix, name, user_id, created_at, last_used_at,
    is_active, permission
)
SELECT
    id,
    key_hash,
    key_prefix,
    name,
    user_id,
    COALESCE(created_at, now()),
    last_used_at,
    COALESCE(is_active, true),
    CASE WHEN permission IN ('read', 'write', 'admin') THEN permission ELSE 'read' END
FROM blombooru_api_keys;

DO $$
DECLARE
    tbl text;
BEGIN
    FOREACH tbl IN ARRAY ARRAY[
        'users', 'media', 'tags', 'tag_aliases', 'tag_implications', 'albums', 'api_keys'
    ] LOOP
        EXECUTE format(
            'SELECT setval(pg_get_serial_sequence(%L, ''id''), COALESCE((SELECT max(id) FROM %I), 0) + 1, false)',
            tbl, tbl
        );
    END LOOP;
END $$;

UPDATE tags t
SET post_count = COALESCE(counts.n, 0)
FROM (
    SELECT t2.id, count(mt.media_id)::integer AS n
    FROM tags t2
    LEFT JOIN media_tags mt ON mt.tag_id = t2.id
    GROUP BY t2.id
) counts
WHERE counts.id = t.id
  AND t.post_count <> COALESCE(counts.n, 0);

INSERT INTO app_settings (id, data, updated_at)
VALUES (
    1,
    jsonb_build_object(
        'require_auth', true,
        'booru_configs', COALESCE((
            SELECT jsonb_agg(jsonb_build_object(
                'domain', domain,
                'username', COALESCE(username, ''),
                'api_key', api_key,
                'has_api_key', COALESCE(api_key, '') <> ''
            ) ORDER BY domain)
            FROM blombooru_booru_config
        ), '[]'::jsonb)
    ),
    now()
)
ON CONFLICT (id) DO UPDATE SET
    data = jsonb_set(
        jsonb_set(app_settings.data, '{require_auth}', 'true'::jsonb, true),
        '{booru_configs}',
        COALESCE((
            SELECT jsonb_agg(jsonb_build_object(
                'domain', domain,
                'username', COALESCE(username, ''),
                'api_key', api_key,
                'has_api_key', COALESCE(api_key, '') <> ''
            ) ORDER BY domain)
            FROM blombooru_booru_config
        ), '[]'::jsonb),
        true
    ),
    updated_at = now();

UPDATE catalog_revision SET rev = rev + 1 WHERE id = 1;

COMMIT;
SQL
} | run_psql

printf 'Migration complete. Target rows: %s\n' "$(query "SELECT json_build_object(
    'media', (SELECT count(*) FROM media),
    'tags', (SELECT count(*) FROM tags),
    'media_tags', (SELECT count(*) FROM media_tags),
    'albums', (SELECT count(*) FROM albums),
    'users', (SELECT count(*) FROM users),
    'api_keys', (SELECT count(*) FROM api_keys)
);")"
printf 'Legacy blombooru_* tables were left untouched.\n'
printf 'Restart Blombooru-rs, then log in with the old admin username/password; the password hash upgrades to Argon2 on first login.\n'
printf 'If thumbnails are missing, run "Generate Missing Thumbnails" from the admin maintenance panel.\n'
