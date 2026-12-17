#!/bin/sh
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="${APP_DIR:-$SCRIPT_DIR}"
# Allow running from deploy/ in a source checkout: the app tree is one level up.
if [ ! -d "$APP_DIR/frontend" ] && [ -d "$SCRIPT_DIR/../frontend" ]; then
    APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
fi
ASSET_DIR="${ASSET_DIR:-$SCRIPT_DIR}"
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/containers/systemd"

if [ -f "$APP_DIR/.env" ]; then
    set -a
    . "$APP_DIR/.env"
    set +a
fi

APP_DIR="${APP_DIR:-$(cd "$(dirname "$0")" && pwd)}"
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"
HOST_UID="$(id -u)"
HOST_GID="$(id -g)"

mkdir -p "$PERSISTENT_ROOT/data" \
    "$PERSISTENT_ROOT/media/original" \
    "$PERSISTENT_ROOT/media/cache" \
    "$PERSISTENT_ROOT/media/thumbnails" \
    "$PERSISTENT_ROOT/media/transcoded"

systemctl --user stop blombooru.service >/dev/null 2>&1 || true
if podman container exists blombooru 2>/dev/null; then
    if ! podman rm -f blombooru; then
        printf '\nCould not remove the existing blombooru container.\n' >&2
        printf 'Run "podman rm -f blombooru" manually and inspect the error before retrying.\n' >&2
        exit 1
    fi
fi

mkdir -p "$UNIT_DIR"
for unit in blombooru.build blombooru.container; do
    if [ ! -f "$ASSET_DIR/$unit" ]; then
        printf 'Missing Quadlet unit: %s\n' "$ASSET_DIR/$unit" >&2
        exit 1
    fi
    cp "$ASSET_DIR/$unit" "$UNIT_DIR/$unit"
done

# Keep the build context in app/ and persistent files in the sibling data/
# and media/ directories, regardless of where this package was copied.
sed -i \
    -e "s|^SetWorkingDirectory=.*|SetWorkingDirectory=$APP_DIR|" \
    -e "s|__PUID__|$HOST_UID|g" \
    -e "s|__PGID__|$HOST_GID|g" \
    "$UNIT_DIR/blombooru.build"
sed -i \
    -e "s|^Volume=/srv/blombooru/data:.*|Volume=$PERSISTENT_ROOT/data:/data|" \
    -e "s|^Volume=/srv/blombooru/media:.*|Volume=$PERSISTENT_ROOT/media:/media|" \
    -e "s|^PublishPort=.*|PublishPort=${APP_PORT:-8080}:8080|" \
    "$UNIT_DIR/blombooru.container"

# The [Install] section in blombooru.container enables the generated service
# during Quadlet generation; generated services cannot be enabled directly.
systemctl --user daemon-reload
systemctl --user reset-failed blombooru-build.service blombooru.service \
    >/dev/null 2>&1 || true
if ! systemctl --user restart blombooru-build.service; then
    journalctl --user -u blombooru-build.service -b -n 100 --no-pager >&2
    exit 1
fi

if ! podman image exists localhost/blombooru-rs:latest; then
    printf '\nThe image was not found after the Quadlet build.\n' >&2
    journalctl --user -u blombooru-build.service -b -n 100 --no-pager >&2
    exit 1
fi

systemctl --user start blombooru.service

printf '\nBlombooru is starting. Check status with:\n'
printf '  systemctl --user status blombooru.service\n'
printf '  journalctl --user -u blombooru.service -f\n'
printf '\nTo start it after reboot without an active login session, run:\n'
printf '  sudo loginctl enable-linger %s\n' "$(whoami)"
printf '\nApplication files: %s\n' "$APP_DIR"
printf 'Persistent data:    %s\n' "$PERSISTENT_ROOT/data"
printf 'Media files:        %s\n' "$PERSISTENT_ROOT/media"
