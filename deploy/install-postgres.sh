#!/bin/sh
# Install the PostgreSQL-backed Quadlet stack (network + postgres + web).
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="${APP_DIR:-$SCRIPT_DIR}"
# Allow running from deploy/ in a source checkout: the app tree is one level up.
if [ ! -f "$APP_DIR/Containerfile" ] && [ -f "$SCRIPT_DIR/../Containerfile" ]; then
    APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
fi
ASSET_DIR="${ASSET_DIR:-$SCRIPT_DIR}"
PERSISTENT_ROOT="${PERSISTENT_ROOT:-$(dirname "$APP_DIR")}"
HOST_UID="$(id -u)"
HOST_GID="$(id -g)"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/containers/systemd"
ENV_FILE="$APP_DIR/.env"

if [ ! -f "$APP_DIR/Containerfile" ] || { [ ! -f "$APP_DIR/blombooru-rs" ] && [ ! -f "$APP_DIR/Cargo.toml" ]; }; then
    printf 'Missing Containerfile and either blombooru-rs or Cargo.toml in %s\n' "$APP_DIR" >&2
    printf 'Copy the whole package or clone the repository first.\n' >&2
    exit 1
fi

random_hex() {
    if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex 24
    elif [ -r /dev/urandom ] && command -v od >/dev/null 2>&1; then
        head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'
    else
        date +%s%N | sha256sum | cut -c1-48
    fi
}

enable_linger() {
    if [ "$(id -u)" -eq 0 ]; then
        loginctl enable-linger "$(whoami)" >/dev/null 2>&1 || true
    elif [ "$(loginctl show-user "$(whoami)" -p Linger --value 2>/dev/null || true)" != "yes" ] \
        && command -v sudo >/dev/null 2>&1 && [ -t 0 ]; then
        sudo loginctl enable-linger "$(whoami)" >/dev/null 2>&1 || true
    fi
}

if [ ! -f "$ENV_FILE" ]; then
    cat > "$ENV_FILE" <<EOF
APP_PORT=8080
DEMO_MODE=false
APP_NAME=Blombooru
POSTGRES_USER=postgres
POSTGRES_PASSWORD=$(random_hex)
POSTGRES_DB=blombooru
SECRET_KEY=$(random_hex)
COOKIE_SECURE=false
MAX_UPLOAD_MB=512
BLOMBOORU_AI_TAGGER_IDLE_TIMEOUT=60
EOF
    printf 'Created %s with generated credentials.\n' "$ENV_FILE"
fi

set -a
. "$ENV_FILE"
set +a

if [ -z "${POSTGRES_PASSWORD:-}" ]; then
    POSTGRES_PASSWORD="$(random_hex)"
    printf 'POSTGRES_PASSWORD=%s\n' "$POSTGRES_PASSWORD" >> "$ENV_FILE"
fi
if [ -z "${SECRET_KEY:-}" ]; then
    SECRET_KEY="$(random_hex)"
    printf 'SECRET_KEY=%s\n' "$SECRET_KEY" >> "$ENV_FILE"
fi
POSTGRES_USER="${POSTGRES_USER:-postgres}"
POSTGRES_DB="${POSTGRES_DB:-blombooru}"

mkdir -p "$PERSISTENT_ROOT/data" \
    "$PERSISTENT_ROOT/media/original" \
    "$PERSISTENT_ROOT/media/cache" \
    "$PERSISTENT_ROOT/media/thumbnails" \
    "$PERSISTENT_ROOT/media/transcoded" \
    "$PERSISTENT_ROOT/pgdata"
for dir in "$PERSISTENT_ROOT/data" "$PERSISTENT_ROOT/media" "$PERSISTENT_ROOT/pgdata"; do
    if [ ! -w "$dir" ]; then
        printf 'Persistent directory is not writable by %s: %s\n' "$(id -un)" "$dir" >&2
        printf 'Fix its ownership/permissions or choose another PERSISTENT_ROOT.\n' >&2
        exit 1
    fi
done

systemctl --user stop blombooru.service >/dev/null 2>&1 || true
systemctl --user stop blombooru-postgres.service >/dev/null 2>&1 || true
systemctl --user stop blombooru-build.service >/dev/null 2>&1 || true
for container in blombooru blombooru-postgres; do
    if podman container exists "$container" 2>/dev/null; then
        podman rm -f "$container" >/dev/null 2>&1 || true
    fi
done

mkdir -p "$UNIT_DIR"
cp "$ASSET_DIR/blombooru.build" "$UNIT_DIR/blombooru.build"
cp "$ASSET_DIR/blombooru.network" "$UNIT_DIR/blombooru.network"
cp "$ASSET_DIR/blombooru-postgres.container" "$UNIT_DIR/blombooru-postgres.container"
cp "$ASSET_DIR/blombooru-db.container" "$UNIT_DIR/blombooru.container"

escaped_password=$(printf '%s' "$POSTGRES_PASSWORD" | sed -e 's/[\\&|]/\\&/g')
for unit in blombooru.container blombooru-postgres.container; do
    sed -i \
        -e "s|__POSTGRES_PASSWORD__|$escaped_password|g" \
        -e "s|^Volume=/srv/blombooru/data:.*|Volume=$PERSISTENT_ROOT/data:/data:Z|" \
        -e "s|^Volume=/srv/blombooru/media:.*|Volume=$PERSISTENT_ROOT/media:/media:Z|" \
        -e "s|^Volume=/srv/blombooru/pgdata:.*|Volume=$PERSISTENT_ROOT/pgdata:/var/lib/postgresql/data:Z|" \
        "$UNIT_DIR/$unit"
done
sed -i \
    -e "s|^SetWorkingDirectory=.*|SetWorkingDirectory=$APP_DIR|" \
    -e "s|__PUID__|$HOST_UID|g" \
    -e "s|__PGID__|$HOST_GID|g" \
    "$UNIT_DIR/blombooru.build"

systemctl --user daemon-reload
systemctl --user reset-failed blombooru-build.service blombooru-postgres.service blombooru.service >/dev/null 2>&1 || true

if ! systemctl --user restart blombooru-build.service; then
    journalctl --user -u blombooru-build.service -b -n 100 --no-pager >&2
    exit 1
fi
if ! podman image exists localhost/blombooru-rs:latest; then
    printf 'The image was not found after the build.\n' >&2
    journalctl --user -u blombooru-build.service -b -n 100 --no-pager >&2
    exit 1
fi

systemctl --user start blombooru-postgres.service

# Make sure the password in .env matches the one stored in an existing pgdata
# volume (older installs generated a password but did not persist it).
sql_password=$(printf '%s' "$POSTGRES_PASSWORD" | sed "s/'/''/g")
for attempt in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    if podman exec blombooru-postgres pg_isready -U postgres -q >/dev/null 2>&1; then
        break
    fi
    sleep 1
done
podman exec -u postgres blombooru-postgres \
    psql -v ON_ERROR_STOP=1 -c "ALTER USER postgres WITH PASSWORD '$sql_password';" >/dev/null 2>&1 || true

systemctl --user start blombooru.service
enable_linger

printf '\nPostgreSQL-backed deployment started.\n'
printf '  app:      systemctl --user status blombooru.service\n'
printf '  database: systemctl --user status blombooru-postgres.service\n'
printf '  logs:     journalctl --user -u blombooru.service -f\n'
printf '  url:      http://localhost:%s\n' "${APP_PORT:-8080}"
printf '\nOpen the URL above and complete the one-time admin onboarding.\n'
