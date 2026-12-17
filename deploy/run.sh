#!/bin/sh
set -eu

APP_DIR="$(cd "$(dirname "$0")" && pwd)"
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"
cd "$APP_DIR"

if [ -f .env ]; then
    set -a
    . ./.env
    set +a
fi

APP_DIR="${APP_DIR:-$(cd "$(dirname "$0")" && pwd)}"
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"
APP_PORT="${APP_PORT:-8080}"
APP_NAME="${APP_NAME:-Blombooru}"

mkdir -p "$PERSISTENT_ROOT/data" \
    "$PERSISTENT_ROOT/media/original" \
    "$PERSISTENT_ROOT/media/cache" \
    "$PERSISTENT_ROOT/media/thumbnails" \
    "$PERSISTENT_ROOT/media/transcoded"

HOST_UID="$(id -u)"
HOST_GID="$(id -g)"
podman build --build-arg "PUID=$HOST_UID" --build-arg "PGID=$HOST_GID" \
    -t localhost/blombooru-rs:latest .

podman rm -f blombooru >/dev/null 2>&1 || true

podman run -d \
    --name blombooru \
    --restart unless-stopped \
    --userns keep-id \
    --pull never \
    --security-opt label=disable \
    --user "$HOST_UID:$HOST_GID" \
    -p "${APP_PORT}:8080" \
    -v "$PERSISTENT_ROOT/data:/data" \
    -v "$PERSISTENT_ROOT/media:/media" \
    -e DEMO_MODE=true \
    -e APP_NAME="$APP_NAME" \
    -e DATA_DIR=/data \
    -e MEDIA_DIR=/media \
    -e FRONTEND_DIR=/app/frontend \
    -e BLOMBOORU_AI_TAGGER_IDLE_TIMEOUT="${BLOMBOORU_AI_TAGGER_IDLE_TIMEOUT:-60}" \
    localhost/blombooru-rs:latest

printf '\nBlombooru started on http://localhost:%s\n' "$APP_PORT"
printf 'Logs: podman logs -f blombooru\n'
