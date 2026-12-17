#!/bin/sh
# One-command rootless Podman + Quadlet deployment for the Rust build.
# Run this from the copied source folder on the Linux host.
set -eu

APP_DIR="$(cd "$(dirname "$0")" && pwd)"
ASSET_DIR="$APP_DIR"
# In a source checkout the Quadlet assets live in deploy/; in a release
# package they are flattened next to this script.
if [ ! -f "$ASSET_DIR/install-quadlet.sh" ] && [ -f "$APP_DIR/deploy/install-quadlet.sh" ]; then
    ASSET_DIR="$APP_DIR/deploy"
fi
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"

for required in Containerfile frontend migrations; do
    if [ ! -e "$APP_DIR/$required" ]; then
        printf 'Missing required build input: %s\n' "$APP_DIR/$required" >&2
        exit 1
    fi
done
for required in install-quadlet.sh blombooru.build blombooru.container; do
    if [ ! -e "$ASSET_DIR/$required" ]; then
        printf 'Missing deployment asset: %s\n' "$ASSET_DIR/$required" >&2
        exit 1
    fi
done
# Release packages ship a prebuilt binary; a source checkout builds from Cargo.
if [ ! -f "$APP_DIR/blombooru-rs" ] && [ ! -f "$APP_DIR/Cargo.toml" ]; then
    printf 'Missing blombooru-rs binary (and no Cargo.toml for a source build) in %s\n' "$APP_DIR" >&2
    exit 1
fi

if [ ! -f "$APP_DIR/.env" ]; then
    cat > "$APP_DIR/.env" <<EOF
PORT=8080
APP_PORT=8080
DEMO_MODE=true
APP_NAME=Blombooru
APP_DIR=$APP_DIR
PERSISTENT_ROOT=$PERSISTENT_ROOT
DATA_DIR=$PERSISTENT_ROOT/data
MEDIA_DIR=$PERSISTENT_ROOT/media
FRONTEND_DIR=$APP_DIR/frontend
BLOMBOORU_AI_TAGGER_IDLE_TIMEOUT=60
EOF
    printf 'Created %s/.env\n' "$APP_DIR"
fi

mkdir -p "$PERSISTENT_ROOT/data" \
    "$PERSISTENT_ROOT/media/original" \
    "$PERSISTENT_ROOT/media/cache" \
    "$PERSISTENT_ROOT/media/thumbnails" \
    "$PERSISTENT_ROOT/media/transcoded"
for dir in "$PERSISTENT_ROOT/data" "$PERSISTENT_ROOT/media"; do
    if [ ! -w "$dir" ]; then
        printf 'Persistent directory is not writable by %s: %s\n' "$(id -un)" "$dir" >&2
        printf 'Fix its ownership/permissions or choose another PERSISTENT_ROOT.\n' >&2
        exit 1
    fi
done

cd "$APP_DIR"
APP_DIR="$APP_DIR" ASSET_DIR="$ASSET_DIR" PERSISTENT_ROOT="$PERSISTENT_ROOT" \
    sh "$ASSET_DIR/install-quadlet.sh"

if [ "$(id -u)" -eq 0 ]; then
    loginctl enable-linger "$(whoami)" >/dev/null 2>&1 || true
elif [ "$(loginctl show-user "$(whoami)" -p Linger --value 2>/dev/null || true)" != "yes" ] \
    && command -v sudo >/dev/null 2>&1 && [ -t 0 ]; then
    sudo loginctl enable-linger "$(whoami)" >/dev/null 2>&1 || true
fi

printf '\nDeployment started.\n'
printf '  status: systemctl --user status blombooru.service\n'
printf '  logs:   journalctl --user -u blombooru.service -f\n'
printf '  url:    http://localhost:%s\n' "${APP_PORT:-8080}"
