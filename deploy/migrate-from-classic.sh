#!/bin/sh
# Production wrapper for importing a classic Python Blombooru database into
# Blombooru-rs. Dry-run by default; --apply backs up the database, stops the
# app service, runs the merge import and restarts the service.
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="${APP_DIR:-$SCRIPT_DIR}"
if [ ! -f "$APP_DIR/Containerfile" ] && [ -f "$SCRIPT_DIR/../Containerfile" ]; then
    APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
fi

RUNTIME="${CONTAINER_RUNTIME:-podman}"
APP_CONTAINER="${APP_CONTAINER:-blombooru}"
DB_CONTAINER="${DB_CONTAINER:-blombooru-postgres}"
SERVICE_UNIT="${SERVICE_UNIT:-blombooru.service}"
APP_PORT="${APP_PORT:-8080}"
APP_IMAGE="${APP_IMAGE:-}"
BACKUP_DIR="${BACKUP_DIR:-}"
NETWORK="${NETWORK:-}"
SOURCE_URL="${SOURCE_DATABASE_URL:-}"
TARGET_URL="${TARGET_DATABASE_URL:-}"
MEDIA_HOST="${MEDIA_DIR:-}"
APPLY=0

usage() {
    cat <<'USAGE'
Usage: sh migrate-from-classic.sh --source-db <URL> [OPTIONS]

Safely import a classic Python Blombooru PostgreSQL database into the
production Blombooru-rs instance. Runs a dry-run first; nothing is changed
until --apply is passed.

Options:
  --source-db <URL>    Classic Blombooru PostgreSQL URL (required; or
                       SOURCE_DATABASE_URL)
  --target-db <URL>    Blombooru-rs PostgreSQL URL (default: DATABASE_URL from
                       the running app container)
  --media-dir <PATH>   Host directory containing original/ (default: the /media
                       host mount of the app container)
  --apply              Back up the target database, stop Blombooru-rs, run the
                       merge import, restart and verify /api/health
  --help, -h           Show this help

Behaviour: existing media matched by normalized path or SHA-256 are left
untouched and only missing tags/links are added; absent classic media are added
with their metadata and tags. Uses --merge, never copies image files.

Environment overrides: APP_CONTAINER (blombooru), DB_CONTAINER
(blombooru-postgres), SERVICE_UNIT (blombooru.service), APP_PORT (8080),
APP_IMAGE, NETWORK, BACKUP_DIR, CONTAINER_RUNTIME (podman), TMPDIR.

The target image must already contain `blombooru-rs migrate-classic` (rebuild
or update the Blombooru-rs package/image first). The source database must be
reachable from the app container network.
USAGE
}

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
        --source-db)
            [ $# -ge 2 ] || fail "--source-db requires a value"
            SOURCE_URL="$2"
            shift
            ;;
        --source-db=*)
            SOURCE_URL="${1#*=}"
            ;;
        --target-db)
            [ $# -ge 2 ] || fail "--target-db requires a value"
            TARGET_URL="$2"
            shift
            ;;
        --target-db=*)
            TARGET_URL="${1#*=}"
            ;;
        --media-dir)
            [ $# -ge 2 ] || fail "--media-dir requires a value"
            MEDIA_HOST="$2"
            shift
            ;;
        --media-dir=*)
            MEDIA_HOST="${1#*=}"
            ;;
        --apply)
            APPLY=1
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

[ -n "$SOURCE_URL" ] || fail "--source-db <URL> (or SOURCE_DATABASE_URL) is required"
command -v "$RUNTIME" >/dev/null 2>&1 || fail "container runtime '$RUNTIME' not found"

container_exists() {
    "$RUNTIME" container exists "$1" >/dev/null 2>&1
}

if container_exists "$APP_CONTAINER"; then
    if [ -z "$APP_IMAGE" ]; then
        APP_IMAGE="$("$RUNTIME" inspect "$APP_CONTAINER" --format '{{.ImageName}}' 2>/dev/null || true)"
    fi
    if [ -z "$NETWORK" ]; then
        NETWORK="$("$RUNTIME" inspect "$APP_CONTAINER" --format '{{range $name, $_ := .NetworkSettings.Networks}}{{println $name}}{{end}}' 2>/dev/null | head -n 1 || true)"
    fi
    if [ -z "$TARGET_URL" ]; then
        TARGET_URL="$("$RUNTIME" inspect "$APP_CONTAINER" --format '{{range .Config.Env}}{{println .}}{{end}}' 2>/dev/null | sed -n 's/^DATABASE_URL=//p' | head -n 1 || true)"
    fi
    MOUNTS="$("$RUNTIME" inspect "$APP_CONTAINER" --format '{{range .Mounts}}{{println .Destination "|" .Source}}{{end}}' 2>/dev/null || true)"
    if [ -z "$MEDIA_HOST" ]; then
        MEDIA_HOST="$(printf '%s\n' "$MOUNTS" | sed -n 's#^/media|##p' | head -n 1 || true)"
    fi
    if [ -z "$BACKUP_DIR" ]; then
        DATA_HOST="$(printf '%s\n' "$MOUNTS" | sed -n 's#^/data|##p' | head -n 1 || true)"
        if [ -n "$DATA_HOST" ]; then
            BACKUP_DIR="$(dirname "$DATA_HOST")/backups"
        fi
    fi
fi

APP_IMAGE="${APP_IMAGE:-localhost/blombooru-rs:latest}"
NETWORK="${NETWORK:-blombooru}"
[ -n "$TARGET_URL" ] || fail "could not read the target DATABASE_URL from container '$APP_CONTAINER'; pass --target-db <URL>"
[ -n "$MEDIA_HOST" ] || fail "could not detect the media directory; pass --media-dir <PATH>"
[ -d "$MEDIA_HOST" ] || fail "media directory does not exist: $MEDIA_HOST"
MEDIA_HOST="$(cd "$MEDIA_HOST" && pwd)"
[ -n "$BACKUP_DIR" ] || BACKUP_DIR="$APP_DIR/backups"
"$RUNTIME" image exists "$APP_IMAGE" >/dev/null 2>&1 || fail "app image not found: $APP_IMAGE"

IMPORTER_NAME="blombooru-classic-import-$$"
PROBE_NAME="blombooru-classic-probe-$$"
IMPORT_ENV_FILE=""
STOP_MODE=""

wait_health() {
    i=0
    until curl -fsS -o /dev/null "http://127.0.0.1:${APP_PORT}/api/health" 2>/dev/null; do
        i=$((i + 1))
        [ "$i" -lt 60 ] || return 1
        sleep 1
    done
}

restart_app() {
    if [ "$STOP_MODE" = "systemd" ]; then
        systemctl --user start "$SERVICE_UNIT" >/dev/null 2>&1 || true
    elif [ "$STOP_MODE" = "container" ]; then
        "$RUNTIME" start "$APP_CONTAINER" >/dev/null 2>&1 || true
    fi
    STOP_MODE=""
}

cleanup() {
    status=$?
    if [ -n "$IMPORT_ENV_FILE" ]; then
        rm -f "$IMPORT_ENV_FILE"
        IMPORT_ENV_FILE=""
    fi
    "$RUNTIME" rm -f "$IMPORTER_NAME" >/dev/null 2>&1 || true
    "$RUNTIME" rm -f "$PROBE_NAME" >/dev/null 2>&1 || true
    if [ -n "$STOP_MODE" ]; then
        printf 'Restoring Blombooru-rs...\n' >&2
        restart_app
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if command -v timeout >/dev/null 2>&1; then
    if ! timeout 10 "$RUNTIME" run --rm --name "$PROBE_NAME" --network none \
        --security-opt label=disable --entrypoint /app/blombooru-rs \
        "$APP_IMAGE" migrate-classic --help >/dev/null 2>&1; then
        "$RUNTIME" rm -f "$PROBE_NAME" >/dev/null 2>&1 || true
        fail "image '$APP_IMAGE' does not contain 'migrate-classic'; rebuild/update the Blombooru-rs image first"
    fi
fi

run_importer() {
    IMPORT_ENV_FILE="$(mktemp "${TMPDIR:-/tmp}/blombooru-import-env.XXXXXX")"
    chmod 600 "$IMPORT_ENV_FILE"
    umask 077
    printf 'DATABASE_URL=%s\nSOURCE_DATABASE_URL=%s\n' "$TARGET_URL" "$SOURCE_URL" > "$IMPORT_ENV_FILE"
    "$RUNTIME" rm -f "$IMPORTER_NAME" >/dev/null 2>&1 || true
    rc=0
    "$RUNTIME" run --rm --name "$IMPORTER_NAME" --network "$NETWORK" \
        --security-opt label=disable --user 0 \
        --env-file "$IMPORT_ENV_FILE" \
        -v "$MEDIA_HOST:/import-media:ro" \
        --entrypoint /app/blombooru-rs \
        "$APP_IMAGE" migrate-classic --media-dir /import-media --merge "$@" || rc=$?
    rm -f "$IMPORT_ENV_FILE"
    IMPORT_ENV_FILE=""
    return "$rc"
}

printf '== Dry-run (no changes) ==\n'
run_importer --dry-run || fail "dry-run failed; nothing was changed"

if [ "$APPLY" -ne 1 ]; then
    printf '\nDry-run complete. Re-run with --apply to back up, stop Blombooru-rs, import and restart.\n'
    exit 0
fi

stop_app() {
    if command -v systemctl >/dev/null 2>&1 && systemctl --user is-active --quiet "$SERVICE_UNIT" 2>/dev/null; then
        systemctl --user stop "$SERVICE_UNIT"
        STOP_MODE="systemd"
    elif "$RUNTIME" ps --format '{{.Names}}' | grep -qx "$APP_CONTAINER"; then
        "$RUNTIME" stop "$APP_CONTAINER" >/dev/null
        STOP_MODE="container"
    else
        fail "Blombooru-rs is not running ($SERVICE_UNIT / $APP_CONTAINER)"
    fi
}

DB_USER="$(printf '%s' "$TARGET_URL" | sed -E 's#^[^:]+://([^:/@]+).*#\1#')"
DB_NAME="$(printf '%s' "$TARGET_URL" | sed -E 's#^[^/]+://[^/]+/([^?]+).*#\1#')"
case "$DB_USER" in ''|*://*) DB_USER=postgres ;; esac
case "$DB_NAME" in ''|*://*) DB_NAME=blombooru ;; esac

printf '\n== Stopping Blombooru-rs ==\n'
stop_app

mkdir -p "$BACKUP_DIR"
BACKUP_FILE="$BACKUP_DIR/pre-classic-import-$(date +%Y%m%d-%H%M%S).dump"
printf '== Backing up database to %s ==\n' "$BACKUP_FILE"
if ! "$RUNTIME" exec "$DB_CONTAINER" pg_dump -U "$DB_USER" -d "$DB_NAME" -Fc > "$BACKUP_FILE"; then
    rm -f "$BACKUP_FILE"
    fail "database backup failed; aborting before import"
fi
[ -s "$BACKUP_FILE" ] || {
    rm -f "$BACKUP_FILE"
    fail "database backup is empty; aborting before import"
}

printf '\n== Applying classic Blombooru import ==\n'
if ! run_importer; then
    fail "import failed; the service will be restarted and the database backup is at $BACKUP_FILE"
fi

printf '\n== Restarting Blombooru-rs ==\n'
restart_app
if ! wait_health; then
    fail "Blombooru-rs did not pass /api/health on port $APP_PORT; check: journalctl --user -u $SERVICE_UNIT"
fi

printf '\nImport complete. Database backup: %s\n' "$BACKUP_FILE"
printf 'Rollback if needed: stop Blombooru-rs, then restore the dump with pg_restore -U %s -d %s --clean --if-exists inside the PostgreSQL container.\n' "$DB_USER" "$DB_NAME"
