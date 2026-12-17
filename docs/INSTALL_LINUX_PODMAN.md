# Install Blombooru on Linux with rootless Podman + PostgreSQL

This tutorial is for your host `user@host` and the current package in
`dist\blombooru`. It installs the **PostgreSQL-backed** mode with Quadlet
(systemd-managed rootless containers). The prebuilt Linux binary is already in
the package, so the image build on the host only installs runtime packages — no
Rust compilation happens on Linux.

All commands below are run as the normal user `user`, except where `sudo` is
shown. Do **not** use `sudo podman`.

---

## 0. Prerequisites

On the Linux host:

```bash
# Debian/Ubuntu
sudo apt install podman uidmap slirp4netns curl

# Fedora/RHEL
sudo dnf install podman

# Arch
sudo pacman -S podman uidmap slirp4netns
```

Check rootless Podman and subordinate UID/GID ranges:

```bash
podman info --format '{{.Host.Security.Rootless}}'   # must print true
grep "^$(whoami):" /etc/subuid /etc/subgid
podman run --rm docker.io/library/alpine echo ok
```

If the subuid/subgid lines are missing:

```bash
sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 "$(whoami)"
```

Log out and back in, then enable lingering so containers survive without an
active login session:

```bash
sudo loginctl enable-linger user
```

Make sure port **8080** is free.

---

## 1. Target layout

```text
/srv/blombooru/
├── app/       # copied package: binary, Containerfile, Quadlet units, scripts
├── data/      # settings, secret.key, setup_token, themes, AI models
├── media/     # original files and generated derivatives
│   ├── original/
│   ├── cache/
│   ├── thumbnails/
│   └── transcoded/
└── pgdata/    # PostgreSQL 17 data
```

Only `app/` is replaced on upgrades. `data/`, `media/` and `pgdata/` are
persistent.

---

## 2. Copy the package to the host

From your Windows PC (PowerShell), copy the **contents** of
`blombooru-rs - Copy\dist\blombooru`:

```powershell
scp -r .\dist\blombooru\. user@host:/tmp/blombooru-app/
```

On the host, create the directories and install the files:

```bash
sudo mkdir -p /srv/blombooru/app \
  /srv/blombooru/data \
  /srv/blombooru/media/original \
  /srv/blombooru/media/cache \
  /srv/blombooru/media/thumbnails \
  /srv/blombooru/media/transcoded
sudo chown -R "$USER":"$USER" /srv/blombooru

cp -a /tmp/blombooru-app/. /srv/blombooru/app/
```

Check that you do **not** have a nested `app/blombooru/` directory:

```bash
ls /srv/blombooru/app/Containerfile
ls /srv/blombooru/app/blombooru-rs
```

---

## 3. Install the PostgreSQL stack

```bash
cd /srv/blombooru/app
sh install-postgres.sh
```

The installer:

- generates `app/.env` with a random `POSTGRES_PASSWORD` and `SECRET_KEY` (if absent),
- creates `pgdata/` and the persistent media directories,
- installs Quadlet units into `~/.config/containers/systemd/`:
  - `blombooru.network`
  - `blombooru-postgres.container` (PostgreSQL 17)
  - `blombooru.container` (from `blombooru-db.container`)
  - `blombooru.build` (builds `localhost/blombooru-rs:latest` from the package `Containerfile`, passing your host UID/GID as `PUID`/`PGID`)
- force-syncs the PostgreSQL password so an existing `pgdata/` works with a regenerated `.env`,
- runs the database migrations automatically at app startup,
- starts the services, enables lingering, and waits for the web container
  `/api/health` check before reporting success.

---

## 4. Verify

```bash
systemctl --user status blombooru.service blombooru-postgres.service --no-pager
journalctl --user -u blombooru.service -f
journalctl --user -u blombooru-postgres.service -n 50 --no-pager
podman ps --format '{{.Names}} {{.Status}} {{.Ports}}'
curl -fsS http://localhost:8080/api/health
```

Open `http://host:8080` (or `http://localhost:8080` over SSH).

If the app service hits `start-limit-hit`:

```bash
systemctl --user reset-failed blombooru.service blombooru-build.service blombooru-postgres.service
systemctl --user restart blombooru-build.service
systemctl --user restart blombooru-postgres.service
systemctl --user restart blombooru.service
journalctl --user -u blombooru-build.service -b -n 100 --no-pager
```

---

## 5. First-run onboarding (one-time setup token)

The hardened build requires a one-time token before the first admin account can
be created. On first startup the server prints it to the log and writes it to:

```bash
cat /srv/blombooru/data/setup_token
# or
journalctl --user -u blombooru.service -b | grep -i 'setup token'
```

In the browser onboarding page:

1. Enter the app name.
2. Enter the admin username.
3. Enter a password of **8–128 characters**.
4. Enter the one-time setup token from above.
5. Complete setup.

After onboarding, **login is required by default** (the audit-recommended
posture). Sign in with the account you just created. You can opt back into
public reads later in Admin → Settings if this is a trusted LAN-only instance.

Existing tokens are invalidated when the password changes or via
`POST /api/admin/logout-everywhere`.

---

## 6. Add media

Put images/videos in:

```bash
/srv/blombooru/media/original
```

Subfolders are scanned recursively; `cache/`, `thumbnails/` and `transcoded/`
are output directories and are not scanned. Supported formats include JPG, PNG,
WebP, GIF, BMP, TIFF, JXL, HEIC/HEIF, MP4, WebM, MOV, M4V, MKV and AVI.

Then use **Admin → Content → Scan Media** in the UI, then
**Generate Missing Thumbnails**. Maintenance jobs now run in the background;
the UI shows live progress.

In PostgreSQL mode, tags and tag assignments are stored in the database and
survive app-directory replacements. In database-free local gallery mode they
are persisted to `/srv/blombooru/data/media_tags.json` keyed by
content hash, so they also survive restarts, rescans and package replacements.

---

## 7. Optional hardening / deployment settings

The Quadlet unit is regenerated by the installer, so use a systemd drop-in for
extra environment variables (it survives reinstalls):

```bash
systemctl --user edit blombooru.service
```

Add a `[Service]` section with the settings you need, for example:

```ini
[Service]
Environment=CORS_ORIGINS=https://blombooru.example.com
Environment=BLOMBOORU_TRUSTED_PROXIES=127.0.0.1,10.0.0.0/8
Environment=BLOMBOORU_TEST_HOSTS=blombooru-postgres
Environment=DB_MAX_CONNECTIONS=20
```

Then:

```bash
systemctl --user daemon-reload
systemctl --user restart blombooru.service
```

Meaning of the variables:

| Variable | Purpose |
|---|---|
| `CORS_ORIGINS` | Comma-separated origins allowed to call the API cross-origin. Empty = same-origin only. |
| `BLOMBOORU_TRUSTED_PROXIES` | Proxy IPs/CIDRs whose `X-Forwarded-For` header is trusted by the login rate limiter. |
| `BLOMBOORU_TEST_HOSTS` | Hosts the Admin connection-test buttons may probe. Empty = those tests are disabled. |
| `DB_MAX_CONNECTIONS` | PostgreSQL pool size (default 20). |
| `DB_ACQUIRE_TIMEOUT_SECONDS` | Pool acquire timeout (default 10). |

If you serve the UI over HTTPS through a reverse proxy, forward
`X-Forwarded-Proto: https`; the app will then set `Secure` on session cookies
automatically. Otherwise set `COOKIE_SECURE=true` explicitly.

Firewall (only if the host firewall is enabled):

```bash
sudo firewall-cmd --add-port=8080/tcp --permanent && sudo firewall-cmd --reload   # Fedora/RHEL
sudo ufw allow 8080/tcp                                                            # Ubuntu
```

---

## 8. Using the NVIDIA GPU for AI tagging (optional)

The default image uses ONNX Runtime's CPU provider. A separate GPU image is
provided for your RTX 4060. It contains the official ONNX Runtime **GPU** build
(CUDA execution provider) and the CUDA/cuDNN runtime libraries; the NVIDIA
driver comes from the host through CDI.

### 8.1 Host prerequisites

Install the NVIDIA driver (already present if `nvidia-smi` works), then install
the NVIDIA Container Toolkit and generate a CDI spec for rootless Podman:

```bash
# Fedora/RHEL
curl -s -L https://nvidia.github.io/libnvidia-container/stable/rpm/nvidia-container-toolkit.repo \
  | sudo tee /etc/yum.repos.d/nvidia-container-toolkit.repo
sudo dnf install -y nvidia-container-toolkit

# Debian/Ubuntu
curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey \
  | sudo gpg --dearmor -o /usr/share/keyrings/nvidia-container-toolkit-keyring.gpg
curl -s -L https://nvidia.github.io/libnvidia-container/stable/deb/nvidia-container-toolkit.list \
  | sed 's#deb https://#deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit-keyring.gpg] https://#' \
  | sudo tee /etc/apt/sources.list.d/nvidia-container-toolkit.list
sudo apt update && sudo apt install -y nvidia-container-toolkit
```

Generate the CDI spec and verify that rootless Podman can see the GPU:

```bash
sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml
sudo chmod a+r /etc/cdi/nvidia.yaml
nvidia-ctk cdi list          # should list nvidia.com/gpu=all

podman run --rm --device nvidia.com/gpu=all --security-opt=label=disable \
  nvidia/cuda:12.6.3-base-ubuntu22.04 nvidia-smi -L
```

If that last command prints your RTX 4060, CDI is working. On SELinux systems
also run `sudo setsebool -P container_use_devices on`.

> **Podman 6.2.0 + `keep-id`:** that combination is affected by a known CDI
> regression (`crun: mount_setattr ... nvidia-cuda-mps-control: Operation not
> permitted`), fixed in Podman 6.2.1/6.3. The GPU Quadlet in this package does
> **not** use `UserNS=keep-id` for that reason; its default rootless user namespace
> maps container root to your host user, so the `data/` and `media/` mounts stay
> writable. If you already upgraded from an earlier GPU package, remove these
> lines from `~/.config/containers/systemd/blombooru.container` and reload:
>
> ```bash
> sed -i '/^UserNS=keep-id$/d; /^User=%U$/d; /^Group=%G$/d' \
>   ~/.config/containers/systemd/blombooru.container
> systemctl --user daemon-reload
> systemctl --user restart blombooru.service
> ```
>
> Upgrading Podman to 6.2.1 or newer is also recommended.

### 8.2 Install the GPU stack

This uses the same PostgreSQL database and persistent directories, but replaces
the web container/image with the GPU variant:

```bash
cd /srv/blombooru/app
sh install-postgres-gpu.sh
```

From a source checkout, run `sh deploy/install-postgres-gpu.sh` instead; it
builds `Containerfile.gpu` from the repo root.

The script builds `localhost/blombooru-rs-gpu:latest` from `Containerfile.gpu`
(source checkouts build from Cargo; release packages ship a matching prebuilt
GPU Containerfile) using your host UID/GID as `PUID`/`PGID`, verifies
PostgreSQL and `/api/health` before reporting success, and installs
`blombooru-gpu.build` plus a `blombooru.container` unit containing:

```ini
AddDevice=nvidia.com/gpu=all
GroupAdd=keep-groups
SecurityLabelDisable=true
User=0
Group=0
Environment=BLOMBOORU_WD_TAGGER_DEVICE=cuda
Environment=ORT_DYLIB_PATH=/opt/onnxruntime/lib/libonnxruntime.so.1
```

To go back to CPU tagging, run `sh install-postgres.sh` again.

### 8.3 Verify

```bash
systemctl --user status blombooru.service --no-pager
journalctl --user -u blombooru.service -f
podman exec blombooru nvidia-smi -L
curl -fsS http://localhost:8080/api/ai-tagger/status
```

The status response includes:

```json
"device": { "requested": "cuda", "cuda_available": true, "active": "cuda" }
```

When the model is first loaded, the log should show:
`AI tagger using CUDA execution provider on device 0`.

### 8.4 Device settings

| Variable | Meaning |
|---|---|
| `BLOMBOORU_WD_TAGGER_DEVICE` | `auto` (use CUDA if present), `cuda` (require it, fail otherwise), or `cpu`. |
| `BLOMBOORU_WD_TAGGER_DEVICE_ID` | GPU index, default `0`. |
| `BLOMBOORU_WD_TAGGER_CUDA_MEM_MB` | Optional ONNX Runtime CUDA arena size limit in MiB. |

With `auto` on the CPU image, inference falls back silently to CPU exactly as
upstream does. `cuda` on the CPU image returns a clear error telling you to use
the GPU image.

> Note: CPU and GPU images both expose the same API; only the ONNX Runtime
> build and container device mapping differ. I could not run a GPU here, so
> the CUDA path is verified by compilation and unit tests only — please check
> the status endpoint and log line on your host after deployment.

## 9. Migrating from the Python Blombooru database

For a complete user walkthrough see `IMPORT_FROM_BLOMBOORU.md` in the app
package (or `deploy/IMPORT_FROM_BLOMBOORU.md` in a source checkout).

Run `migrate-from-python.sh` from the app directory to copy an existing Python
Blombooru PostgreSQL database into the Rust schema without rescanning or
re-running AI tagging. The script is also included in release packages. The
legacy database should be at the upstream Python 2.1.0 schema; start the Python
app once against an older database so its own column migrations run first.

1. Keep a backup of the old Python `pgdata`/database and `media/` directory.
   Point the new PostgreSQL service at a copy of the old `pgdata/` (or restore
   the old `pg_dump` into the new database), and use the old `media/` directory
   as `/srv/blombooru/media`; it already has the expected `original/`,
   `thumbnails/` and `transcoded/` layout.
2. Start the new stack once so Blombooru-rs migrations create the target
   tables alongside the legacy `blombooru_*` tables, then stop the web app:

   ```bash
   cd /srv/blombooru/app
   sh install-postgres-gpu.sh          # or install-postgres.sh
   systemctl --user stop blombooru.service
   ```

3. Dry-run and then run the migration (it auto-detects the
   `blombooru-postgres` Podman container; `PG_CONTAINER=NAME` and
   `DATABASE_URL=...` are also supported). The `--media-dir` argument is
   required for normal classic databases so their 32-character MD5 media
   hashes can be converted to SHA-256 from the original files:

   ```bash
   sh migrate-from-python.sh --dry-run --media-dir /srv/blombooru/media
   sh migrate-from-python.sh --media-dir /srv/blombooru/media
   ```

4. Restart the app and log in with the old admin credentials:

   ```bash
   systemctl --user start blombooru.service
   ```

Legacy PBKDF2 password hashes upgrade to Argon2 on first login. The script
copies media rows, tags/AI tags, aliases, implications, albums, users, API keys
and booru configurations, normalizes `media/...` paths, converts MD5 media
hashes to SHA-256, and leaves the old tables untouched. Run **Generate Missing
Thumbnails** afterwards if old thumbnails were not carried over. On a fresh
instance you can also restore a classic full backup ZIP from the onboarding
page's **Import Backup** panel. See `deploy/README-LINUX.md` for full details
and Docker Compose examples.

## 10. Updating to a new package

Do not delete `data/`, `media/` or `pgdata/`.

```bash
systemctl --user stop blombooru.service
systemctl --user stop blombooru-build.service

cp /srv/blombooru/app/.env \
   /srv/blombooru/blombooru.env.backup

find /srv/blombooru/app/ -mindepth 1 -delete
cp -a /tmp/blombooru-app-new/. /srv/blombooru/app/
cp /srv/blombooru/blombooru.env.backup \
   /srv/blombooru/app/.env

cd /srv/blombooru/app
sh install-postgres.sh
```

New migrations run automatically on startup. Your media, settings, themes and
database are preserved.

To return to the database-free local gallery mode instead:

```bash
cd /srv/blombooru/app
sh install-quadlet.sh
```

(`pgdata/` is left in place, not deleted.)

---

## 11. Quick reference

```bash
# status / logs
systemctl --user status blombooru.service blombooru-postgres.service --no-pager
journalctl --user -u blombooru.service -f
journalctl --user -u blombooru-build.service -b -n 100 --no-pager

# restart everything
systemctl --user restart blombooru-build.service
systemctl --user restart blombooru-postgres.service
systemctl --user restart blombooru.service

# containers / image
podman ps --format '{{.Names}} {{.Status}} {{.Ports}}'
podman image ls localhost/blombooru-rs:latest

# setup token
cat /srv/blombooru/data/setup_token

# paths
/srv/blombooru/app/.env
/srv/blombooru/data/settings.json
/srv/blombooru/media/original
/srv/blombooru/pgdata
```

---

## Notes

- The image is built from the package `Containerfile` (`Containerfile.prebuilt`):
  it contains the already-compiled x86_64 glibc binary plus FFmpeg,
  `libheif-examples` (provides `heif-convert` for HEIC/HEIF) and ONNX Runtime.
  `Pull=never` means no registry is contacted.
- On SELinux systems (Fedora/RHEL) the bind mounts use the `:Z` suffix; on
  filesystems without SELinux support, remove `:Z` from the Quadlet units.
- This tutorial covers the PostgreSQL-backed deployment. The alternative
  database-free mode uses `sh install-quadlet.sh` and has no accounts or setup
  token.
