#!/bin/sh
set -eu

APP_DIR="$(cd "$(dirname "$0")" && pwd)"
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"
cd "$APP_DIR"

if [ -f "$APP_DIR/.env" ]; then
    set -a
    . "$APP_DIR/.env"
    set +a
fi

APP_DIR="${APP_DIR:-$(cd "$(dirname "$0")" && pwd)}"
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"

export PORT="${PORT:-8080}"
export DEMO_MODE="${DEMO_MODE:-true}"
export DATA_DIR="${DATA_DIR:-$PERSISTENT_ROOT/data}"
export MEDIA_DIR="${MEDIA_DIR:-$PERSISTENT_ROOT/media}"
export FRONTEND_DIR="${FRONTEND_DIR:-$APP_DIR/frontend}"

mkdir -p "$DATA_DIR" "$MEDIA_DIR/original" "$MEDIA_DIR/cache" \
    "$MEDIA_DIR/thumbnails" "$MEDIA_DIR/transcoded"

exec "$APP_DIR/blombooru-rs"
