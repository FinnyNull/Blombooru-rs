# Blombooru Rust — Linux Drop-in Package

> For the full PostgreSQL-backed Podman/Quadlet installation walkthrough,
> see `INSTALL_LINUX_PODMAN.md` in this package.

This folder is the application/build package. Copy the whole folder to:

```text
/srv/blombooru/app/
```

Keep application files separate from persistent data and media.

## Target layout

```text
/srv/blombooru/
├── app/        # binary, Containerfile, frontend, scripts, Quadlet files
│   ├── blombooru-rs
│   ├── Containerfile
│   ├── frontend/
│   ├── install-quadlet.sh
│   └── .env
├── data/       # settings.json, secret.key, and other config
└── media/      # images and videos
    ├── original/   # source images/videos, recursively scanned
    ├── cache/      # application cache
    ├── thumbnails/ # generated or reused thumbnails
    └── transcoded/ # transcoded media
```

## Quick start

> This package ships a prebuilt Linux binary. The `Containerfile` only installs
> runtime dependencies, so no Rust source or Cargo files are needed on the host.
> Copy this whole folder into the app directory and run `sh deploy-quadlet.sh`
> (or one of the `install-postgres*.sh` scripts) from there.

After copying this folder to `/srv/blombooru/app/`:

```bash
sudo mkdir -p /srv/blombooru/app \
  /srv/blombooru/data \
  /srv/blombooru/media/original \
  /srv/blombooru/media/cache \
  /srv/blombooru/media/thumbnails \
  /srv/blombooru/media/transcoded
sudo chown -R "$USER":"$USER" /srv/blombooru

cd /srv/blombooru/app
cp .env.example .env
chmod +x blombooru-rs
sh start.sh
```

Open:

```text
http://localhost:8080
```

The start script reads `.env` from `app/` and keeps config in the sibling
`data/` directory and images/videos in the sibling `media/` directory.

## Add images and videos

Put files in:

```text
/srv/blombooru/media/original
```

Subfolders are scanned recursively. The scanner only reads `media/original`;
`cache`, `thumbnails`, and `transcoded` are treated as output directories.

Then restart the application, or use **Admin Panel → Content → Scan Media**.

Supported local gallery formats: JPG, PNG, WebP, GIF, BMP, TIFF, JXL, MP4,
WebM, MOV, M4V, MKV, and AVI. JXL decoding is native Rust; video probing and
thumbnail generation use FFmpeg.

The **Generate Missing Thumbnails** and **Re-generate All Thumbnails** admin
actions work in local gallery mode.

## AI tagging

The container includes ONNX Runtime. Open **Admin → Content → AI Tag Predictor**
to download `pixai-tagger-v1.0` (about 937 MiB) into the persistent `data/models/`
directory. After the download completes, use **Predict Tags** on a media page or
the bulk WD-tagger action in the gallery. Inference runs in the Rust process on
the CPU; no Python worker is required.

If you run `blombooru-rs` directly instead of through the container, install
ONNX Runtime 1.21 or newer and set `ORT_DYLIB_PATH` when necessary. FFmpeg is
used to extract a frame from videos before prediction.

The GPU image (`Containerfile.gpu`) pins ONNX Runtime 1.22.0 and cuDNN
9.10.2.21: that combination still runs the CUDA tagger on Pascal cards
(GTX 10-series, compute capability 6.x), while newer cuDNN releases drop
Pascal kernels. The host needs a driver new enough for the CUDA 12.6
runtime libraries (560+).

## Video support

The binary invokes `ffmpeg` for video probing and thumbnails. Install it with:

```bash
# Debian / Ubuntu
sudo apt install ffmpeg

# Fedora
sudo dnf install ffmpeg

# Arch
sudo pacman -S ffmpeg
```

The current database-free gallery mode is image-focused; full video metadata workflows require the database-backed mode.

## Settings

Settings are saved to:

```text
/srv/blombooru/data/settings.json
```

Open `/settings` or `/admin?tab=system` to change appearance and gallery options.

## Rootless Podman setup

Install Podman as your normal user. Quadlet is included with Podman; Compose
is optional and is not needed for the recommended setup.

```bash
# Fedora / RHEL
sudo dnf install podman

# Debian / Ubuntu
sudo apt install podman uidmap slirp4netns

# Arch
sudo pacman -S podman uidmap slirp4netns
```

Ensure subordinate UID/GID ranges exist:

```bash
grep "^$(whoami):" /etc/subuid /etc/subgid
```

If missing:

```bash
sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 "$(whoami)"
```

Log out and back in, then verify:

```bash
podman info --format '{{.Host.Security.Rootless}}'
podman run --rm docker.io/library/alpine echo ok
```

The first command should print `true`. Do **not** use `sudo podman`.

For containers to start after a reboot without an active login session:

```bash
loginctl enable-linger "$(whoami)"
```

## Quadlet (recommended for rootless Podman)

Quadlet gives you systemd startup, logs, restart policy, and boot persistence
without Compose.

```bash
sudo chown -R "$USER":"$USER" /srv/blombooru
cd /srv/blombooru/app
sh install-quadlet.sh
```

The installer starts and enables `blombooru.service`. To also allow it to start
after reboot without an active login session:

```bash
sudo loginctl enable-linger "$(whoami)"
```

Useful commands:

```bash
systemctl --user status blombooru.service
systemctl --user restart blombooru.service
journalctl --user -u blombooru.service -f
```

The installer configures `blombooru.build` to use the directory containing
`install-quadlet.sh` as the build context and passes your host UID/GID as
`PUID`/`PGID` build arguments, checks that the persistent directories are
writable, starts the generated build and container services, and verifies
`/api/health` before reporting success. `blombooru.container` runs as your host UID/GID with the `data` and
`media` bind mounts under `/srv/blombooru`. The container uses `UserNS=keep-id`
so your host UID/GID remain unchanged inside the container and can write to
those mounts. It also uses `Pull=never`, so it only runs the locally built image
and never tries to contact a registry for it.

If the installer reports that an existing `blombooru` container could not be
removed, run `podman rm -f blombooru` manually and resolve that error before
retrying. Quadlet cannot repair a broken container entry.

If startup fails, inspect the build service first:

```bash
systemctl --user status blombooru-build.service --no-pager
journalctl --user -u blombooru-build.service -b -n 100 --no-pager
```

## PostgreSQL-backed mode (persistent accounts and metadata)

The default Quadlet setup uses `DEMO_MODE=true`, which keeps all metadata in
memory. To use PostgreSQL instead:

```bash
cd /srv/blombooru/app
sh install-postgres.sh
```

From a source checkout, run the script from `deploy/` instead
(`sh deploy/install-postgres.sh`); the script locates the repo root and builds
from source.

On first run this generates a random `POSTGRES_PASSWORD` and `SECRET_KEY` in
`app/.env`, creates a sibling `pgdata/` directory, installs a private Podman
network plus `blombooru-postgres.service`, and rewrites `blombooru.service` to
run with `DEMO_MODE=false` and `DATABASE_URL` pointing at the database.

Open `http://localhost:8080` and complete the one-time admin onboarding.
Existing files under `media/original` can then be imported with
**Admin → Content → Scan Media** (`POST /api/admin/scan-media`).

Useful commands:

```bash
systemctl --user status blombooru.service
systemctl --user status blombooru-postgres.service
journalctl --user -u blombooru.service -f
journalctl --user -u blombooru-postgres.service -f
```

To go back to the database-free gallery, run `sh install-quadlet.sh` again.

## Migrating from the Python Blombooru database

For a complete step-by-step walkthrough (full backup ZIP restore, database
migration, settings/themes/background and troubleshooting) see
[`IMPORT_FROM_BLOMBOORU.md`](IMPORT_FROM_BLOMBOORU.md).

`migrate-from-python.sh` copies an existing upstream Python Blombooru
PostgreSQL database into the Blombooru-rs schema. It preserves media rows,
tags and AI tags, tag aliases and implications, albums, users, API keys and
external booru configurations, and rewrites stored `media/original/...`,
`media/thumbnails/...` and `media/transcoded/...` paths to the Rust layout.

What it does **not** do: scan or re-tag your images, delete the old
`blombooru_*` tables, or copy files from the old `data/` directory (custom
themes, backgrounds, models). The old Python `media/` directory already has the
layout this app expects (`original/`, `thumbnails/`, `transcoded/`), so reuse it
or copy its contents into `/srv/blombooru/media` before starting. The legacy
database should be at the upstream Python 2.1.0 schema; if it is older, start
the Python app once against it so its own column migrations run first.

### Before running

1. Stop the old Python stack (keep a backup of its `pgdata`/database and
   `media`). You need the old `blombooru_*` tables in the same PostgreSQL
   database the Rust app will use:
   - **Reuse old data:** point the new PostgreSQL service at a copy of the old
     `pgdata/` volume (do not run two PostgreSQL versions on it at once), or
   - **Restore a dump:** create the Rust database and restore the old dump into
     it, e.g. `pg_restore`/`psql` from your old `pg_dump`.

   Blombooru-rs migrations create their own unprefixed tables alongside the
   old `blombooru_*` tables, so there is no conflict.
2. Start the Blombooru-rs PostgreSQL stack once so its migrations initialize
   the new schema, then stop only the web app while leaving PostgreSQL running:

   ```bash
   systemctl --user stop blombooru.service
   # Docker Compose equivalent: docker compose stop web
   ```

3. Make sure the legacy container is gone (the Rust PostgreSQL container should
   be the one named `blombooru-postgres`; the script auto-detects it).

### Run the migration

From the package directory (`/srv/blombooru/app`):

```bash
cd /srv/blombooru/app
sh migrate-from-python.sh --dry-run --media-dir /srv/blombooru/media
sh migrate-from-python.sh           --media-dir /srv/blombooru/media
```

From a source checkout use `sh deploy/migrate-from-python.sh` instead. Plain
Blombooru databases store 32-character MD5 media hashes, while Blombooru-rs
uses SHA-256; the script therefore needs `--media-dir` for these databases and
hashes every original file (missing originals abort the migration). The same
directory is also checked for all normalized paths. `--dry-run` prints row and
file counts without hashing or changing anything. The script refuses to write
into non-empty Rust tables and wraps the copy in one transaction, so a failed
run leaves the target untouched.

Connection selection, first match wins:

| Setting | Use |
| --- | --- |
| `PG_CONTAINER=NAME` | Run `psql` inside a Podman/Docker container (`CONTAINER_RUNTIME=podman\|docker` overrides auto-detection) |
| `DATABASE_URL=postgres://...` | Use a host `psql` client (requires `psql` installed) |
| *(auto)* | Podman container `blombooru-postgres`, then a Compose `db` container, then host `psql` with `.env` values |

For Docker Compose where the container name is not auto-detected:

```bash
PG_CONTAINER=blombooru-db-1 CONTAINER_RUNTIME=docker sh migrate-from-python.sh
```

### After migrating

```bash
systemctl --user start blombooru.service
# Docker Compose equivalent: docker compose start web
journalctl --user -u blombooru.service -f   # check for errors
```

Log in with the existing admin username and password. Legacy PBKDF2-SHA256
password hashes are accepted and upgraded to Argon2 on the first successful
login. The script enables `require_auth` (the Rust default for authenticated
installs); you can relax it later in Admin -> Settings if your old instance was
public. Existing thumbnails/transcoded files are reused when present; if any
are missing, run **Generate Missing Thumbnails** in the admin maintenance panel.
Media originals are never re-scanned or re-tagged.

The legacy `blombooru_*` tables are left in the database for rollback; once
you have verified the library and want to reclaim space you can drop them or
recreate the database. The old Python `data/settings.json` appearance settings
are not imported (defaults apply; the external booru configurations are
imported). Copy `data/custom_themes`, `data/custom_backgrounds` or model files
manually if needed. On a fresh instance you can alternatively use the
**Import Backup** panel on the onboarding page to restore a classic full
backup ZIP; the database copy script above is still recommended for large
libraries because the HTTP importer keeps the archive in memory.

## Podman without Compose

Create the host directories first:

```bash
sudo mkdir -p /srv/blombooru/data \
  /srv/blombooru/media/original \
  /srv/blombooru/media/cache \
  /srv/blombooru/media/thumbnails \
  /srv/blombooru/media/transcoded
```

For rootless Podman, make sure your user can write to them:

```bash
sudo chown -R "$USER":"$USER" /srv/blombooru
```

Then run without a Compose provider:

```bash
cd /srv/blombooru/app
cp .env.example .env
sh run.sh
```

`run.sh` builds the image with your host UID/GID and starts the container using
plain Podman commands.

If you prefer `podman compose`, install a provider first:

```bash
# Fedora / RHEL
sudo dnf install podman-compose

# Debian / Ubuntu
sudo apt install podman-compose

# Arch
sudo pacman -S podman-compose
```

Then start it:

```bash
cd /srv/blombooru/app
PUID=$(id -u) PGID=$(id -g) podman compose up -d --build
```

Compose defaults to `1000:1000` when `PUID`/`PGID` are unset, so it works on
hosts where host UID mapping is not meaningful. Passing `PUID=$(id -u)
PGID=$(id -g)` as above (or setting them in `.env`) runs the web container as
your host user, so the named `data` and `media` volumes are initialized with
matching ownership. It uses `label=disable` so SELinux hosts do not block
volume access; remove that option if your setup requires labeling.

The Compose stack stores its data in named volumes (`<project>_data`,
`<project>_media`) rather than the `/srv/blombooru` bind mounts used by
`run.sh` and the Quadlet units. `run.sh` and the Quadlet templates use
`label=disable` instead of `:Z` relabeling, so SELinux hosts and shared or
ACL-owned volumes work without relabeling; remove that option if your setup
requires labeling.

Both use the database-free local gallery mode. Config stays in `data`, while
images and videos stay in `media`.

## Updating the app directory

To replace old application/build files without touching persistent data or
media, follow [`UPDATE.md`](UPDATE.md). It includes the safe cleanup command:

```bash
find /srv/blombooru/app/ -mindepth 1 -delete
```

Back up `app/.env` outside `app/` before running that command.

## Image size

The container uses Debian Linux and includes FFmpeg for video probing,
thumbnails, and transcoded playback, plus ONNX Runtime for AI tagging. These
native libraries account for most of the image size; the Rust binary and UI are
only about 16 MB combined.

Check the built size with:

```bash
podman image ls localhost/blombooru-rs:latest
```

If video support is not needed, a separate image without FFmpeg can be made
much smaller, but video scanning and thumbnails will be disabled.

## Architecture

This binary is for **x86_64 glibc Linux**. Use the included Podman image for the
simplest deployment. An ARM64 build requires a separate cross-compilation target.
