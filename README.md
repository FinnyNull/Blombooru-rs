<p align="center">
  <img src=".github/images/Blombooru_Banner.webp" alt="Blombooru" width="70%"/>
</p>

<h1 align="center">Blombooru Rust</h1>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"/></a>
  <img src="https://img.shields.io/badge/rust-1.92%2B-orange.svg" alt="Rust 1.92+"/>
  <img src="https://img.shields.io/badge/backend-Axum-6f42c1.svg" alt="Axum"/>
  <img src="https://img.shields.io/badge/database-PostgreSQL-336791.svg" alt="PostgreSQL"/>
  <img src="https://img.shields.io/badge/built%20with-AI%20assistance-8b5cf6.svg" alt="Built with AI assistance"/>
  <a href="https://github.com/FinnyNull/Blombooru-rs/actions/workflows/ci.yml"><img src="https://github.com/FinnyNull/Blombooru-rs/actions/workflows/ci.yml/badge.svg" alt="CI"/></a>
  <a href="https://github.com/FinnyNull/Blombooru-rs/actions/workflows/gitleaks.yml"><img src="https://github.com/FinnyNull/Blombooru-rs/actions/workflows/gitleaks.yml/badge.svg" alt="Gitleaks"/></a>
</p>

> **Unofficial community port.** This is a from-scratch reimplementation of
> [Blombooru](https://github.com/mrblomblo/blombooru) in Rust. It is not
> affiliated with, endorsed by, or supported by the original Blombooru author.
> "Blombooru" is used only to describe what this project is a port *of*.

> **Built with AI assistance.** Most of the Rust code, SQL and documentation
> were produced by AI coding agents under human direction. Read
> [How this was built](#how-this-was-built) before deploying it with data you
> care about.

**Blombooru Rust** is a complete rewrite of the Blombooru personal media booru
backend in Rust. The Python/FastAPI stack is gone: HTTP routing, database
access, authentication, uploads, search, media processing and AI tagging all run
in one multi-threaded process built on [Axum](https://github.com/tokio-rs/axum),
[SQLx](https://github.com/launchbadge/sqlx), [Tokio](https://tokio.rs) and
PostgreSQL.

The browser UI — HTML templates, CSS themes, JavaScript and translations — is
reused from the original project, so an existing Blombooru instance looks and
feels the same. Everything behind it is new.

## Performance

Measured against the original application on the same host, database and
dataset (300 media, 1,200 tags, 8 concurrent clients). Full method and caveats:
[bench/README.md](bench/README.md) and [bench/RESULTS.md](bench/RESULTS.md).

| | Original (Python) | This port (Rust) |
| --- | ---: | ---: |
| p95, media list | 71.9 ms | **2.7 ms** |
| p95, tag search | 76.7 ms | **2.7 ms** |
| Requests/s, tag search | 116.7 | **4,503.8** |
| Memory under load | ~155 MB | **~45 MB** |
| Container image | 5.36 GB | **649 MB** |

```bash
bash bench/run.sh   # reproduce locally with podman
```

## Features

**Library**

- PostgreSQL schema with automatic migrations on startup
- First-run onboarding protected by a one-time setup token
- Argon2 password hashing, JWT sessions, hashed API keys and an admin-mode
  safety toggle
- Direct uploads and a staged upload → review → commit workflow
- SHA-256 duplicate detection and perceptual PDQ near-duplicate search
- Albums and nested albums with bulk selection actions
- EXIF, XMP, PNG text and JSON sidecar metadata parsing
- ZIP/tar.gz archive imports and external booru/URL imports with SSRF protection
- Streamed full-backup export and restore

**Search and tagging**

- Danbooru-style queries: qualifiers, sorts, wildcards, exclusions and ranges
- Tag autocomplete, aliases, implications and category-aware ordering
- Five-star ratings with half-step values and hover controls
- Hierarchy-aware bulk tag and rating editing

**Media**

- Lossy WebP thumbnails and gallery preview variants, 1600 px media viewer
  previews, and an "Add Preview Cache" maintenance action
- FFmpeg video probing, thumbnails and transcoding
- JPEG XL, AVIF, WebP, TIFF, GIF and BMP support
- Editing, deletion, share links and related-media relations
- Bulk custom date/source metadata editing and batch date scanning

**AI tagging**

- In-process ONNX Runtime inference (PixAI v1.0) — no Python sidecar
- Model download from Hugging Face, single and batch prediction
- Streaming progress and optional CUDA execution provider
- External AI processing via Blombooru Tagger API, Danbooru Autotagger or
  generic HTTP endpoints, with optional local fallback
- Custom ONNX model upload with label files, per-model inference settings and
  a Test Model diagnostics view
- Persistent background tagging jobs with cancel/resume, review banner and
  bulk-tagger review mode
- Multi-frame tagging for videos and animated GIFs with consistency aggregation

**Interface**

- 20 bundled color themes (Catppuccin, Nord, Gruvbox, Dracula, Everforest,
  Rosé Pine and more) and custom CSS themes
- Standalone custom background image upload with fit, blur, opacity and
  position controls
- Blombooru Toolkit: infinite scroll, gallery zoom, sticky sidebar, prefetch,
  ZIP download, metadata-only import and copy tools
- PWA install support and four UI languages (English, Russian, Swedish, Chinese)

**Not implemented yet**

- Redis response caching (the original uses Redis; this port caches in process)
- Shared tag databases

## Screenshots

Screenshots use public-domain artwork from Wikimedia Commons.

<p align="center">
  <img src=".github/images/Gallery.webp" alt="Gallery" width="49%"/>
  <img src=".github/images/Media.webp" alt="Media viewer" width="49%"/>
</p>
<p align="center">
  <img src=".github/images/Tags_Gallery.webp" alt="Tags gallery" width="49%"/>
  <img src=".github/images/Admin_Panel_System.webp" alt="Admin panel" width="49%"/>
</p>

More in [docs/Gallery.md](docs/Gallery.md).

## Quick start

### Podman / Docker Compose (recommended)

```bash
git clone https://github.com/FinnyNull/Blombooru-rs.git
cd blombooru-rs
cp .env.example .env
# Optional on Linux: set PUID/PGID in .env to $(id -u)/$(id -g).
# Set POSTGRES_PASSWORD and SECRET_KEY (openssl rand -hex 32);
# set DATABASE_URL in .env only to use an external PostgreSQL.
# Existing .env files must add DB_HOST=db and DB_PORT=5432 (the bundled
# db service address) - compose no longer hard-codes db:5432.
podman compose up -d --build
```

Compose defaults the web container to `1000:1000` when `PUID`/`PGID` are
unset, so it works on Linux, macOS and Windows/Docker Desktop without
host-specific edits. On a Linux host, set `PUID` and `PGID` in `.env` to
`id -u` / `id -g` (or pass them in the environment when running Compose) and
rebuild with `--build`; Compose passes them to the image build so the
data/media directories and named volumes are initialized with that ownership.

Open <http://localhost:8080>. On first visit, paste the onboarding token printed
in the logs or stored in `data/setup_token`.

For CUDA AI tagging — including older Pascal cards such as the GTX 1070 —
layer the GPU override, which builds the self-contained CUDA image and
passes the host GPU through:

```bash
podman compose -f compose.yaml -f compose.gpu.yaml up -d --build
# Docker Compose (Linux, or Windows with WSL2) uses the same two files:
# docker compose -f compose.yaml -f compose.gpu.yaml up -d --build
```

If you previously ran a Compose install whose data/media volumes were created
with different ownership (for example by the old `10001:10001` image, or before
changing `PUID`/`PGID`), chown them once — existing volumes do not pick up the
image's ownership automatically:
`docker run --rm -v <project>_data:/data alpine chown -R 1000:1000 /data`
(using your `PUID:PGID` — `1000:1000` if unset — and the same for the media
volume), or recreate the
volumes. Setting `SECRET_KEY` in `.env` also avoids the `secret.key` file
entirely.

### Rootless Podman with Quadlet

```bash
bash deploy-quadlet.sh
```

The wrapper prepares the source tree, builds the image, installs the Quadlet
units and starts the user service. See
[docs/INSTALL_LINUX_PODMAN.md](docs/INSTALL_LINUX_PODMAN.md) for the manual
walkthrough.

### From source

```bash
cp .env.example .env
# Set POSTGRES_PASSWORD and SECRET_KEY
cargo run --release
```

Requirements: Rust 1.92+, PostgreSQL 17. FFmpeg is optional (video) and ONNX
Runtime 1.21+ is optional (AI tagging; set `ORT_DYLIB_PATH` if it is not in the
loader path).

### Database-free local gallery

Unset `DATABASE_URL` (or set `DEMO_MODE=true`) and the same binary runs as a
local gallery with no database and no account:

```bash
# Linux/macOS
PORT=8080 DEMO_MODE=true cargo run
```

```powershell
# Windows
$env:PORT = "8080"; $env:DEMO_MODE = "true"; cargo run
```

Drop images into `data/media/original` (or set `MEDIA_DIR`) and open
<http://localhost:8080>. Settings and tags are stored as JSON under `data/`.

## Migrating from Python Blombooru

Already have an upstream Python Blombooru PostgreSQL database and media
library? Reuse its `media/` directory as this app's `MEDIA_DIR`, make the old
`blombooru_*` tables available in the same PostgreSQL database (reuse the old
`pgdata` volume or restore a `pg_dump`), start Blombooru-rs once so it applies
its own migrations, stop the web app, then run:

```bash
sh deploy/migrate-from-python.sh --dry-run   # from a source checkout
sh deploy/migrate-from-python.sh             # copies rows and normalizes paths
```

The script copies media rows, tags/AI tags, aliases, implications, albums,
users and API keys without touching the legacy `blombooru_*` tables. Pass
`--media-dir /path/to/old/media` when the legacy database uses classic
32-character MD5 media hashes (normal Blombooru databases); the script hashes
the originals to SHA-256 for the Rust schema. Restart the app and log in with
the old username/password; legacy PBKDF2 hashes are upgraded to Argon2 on first
login. On a fresh install, the onboarding page's **Import Backup** panel can
also restore a classic full backup ZIP. See
`deploy/IMPORT_FROM_BLOMBOORU.md` (or `IMPORT_FROM_BLOMBOORU.md` in release
packages) for the complete user walkthrough, and `deploy/README-LINUX.md` for
connection options and details.

## Configuration

Everything is environment-based. [`.env.example`](.env.example) documents every
option; the most common ones:

| Variable | Purpose |
| --- | --- |
| `DATABASE_URL` | PostgreSQL connection string; unset enables local gallery mode |
| `SECRET_KEY` | JWT signing key, 32+ characters (generated and persisted if empty) |
| `POSTGRES_PASSWORD` | Database password for the Compose stack |
| `PUID` / `PGID` | UID/GID the Compose container runs as (default `1000`; set `id -u` / `id -g` on Linux; rebuild after changing) |
| `APP_PORT` / `PORT` | Published / listen port (default `8080`) |
| `HOST` | Bind address; demo mode is forced to loopback |
| `DATA_DIR`, `MEDIA_DIR` | Persistent data and media roots |
| `FRONTEND_DIR` | Template and static asset root |
| `DEMO_MODE` | Force the database-free gallery |
| `BLOMBOORU_SETUP_TOKEN` | Fixed onboarding token instead of a generated one |
| `COOKIE_SECURE` | Mark cookies `Secure` when serving over HTTPS |
| `MAX_UPLOAD_MB` | Upload limit (default `512`) |
| `CORS_ORIGINS` | Allowed cross-origin API origins |
| `BLOMBOORU_TRUSTED_PROXIES` | Proxy CIDRs whose `X-Forwarded-For` is trusted |
| `DB_MAX_CONNECTIONS` | PostgreSQL pool size |
| `BLOMBOORU_WD_TAGGER_DEVICE` | `auto`, `cuda` or `cpu` |
| `BLOMBOORU_AI_TAGGER_IDLE_TIMEOUT` | Model unload timeout in seconds (`0` = keep loaded) |

## AI tagging

Open **Admin → Content → AI Tag Predictor**, download `pixai-tagger-v1.0`
(about 937 MiB, cached under `models/`), then use **Predict Tags** on a media
page or the bulk action in the gallery.

Inference runs inside the Rust process through ONNX Runtime. The model is
downloaded from Hugging Face at runtime rather than bundled; it is Apache-2.0,
so check its license before commercial use. CUDA needs the GPU image and an
NVIDIA GPU exposed to the container.

The AI Tag Predictor panel also supports:

- **External AI Processing** — offload inference over HTTP to the Blombooru
  Tagger API, a Danbooru Autotagger instance, or a generic multipart/base64
  JSON endpoint. Includes connection testing, API-key masking and optional
  fallback to the local model.
- **Custom ONNX models** — upload one `.onnx` model, one label file
  (`.csv`, `.json`, or `.txt`) and optional `config.json`/external weights.
  Per-model preprocessing and inference parameters can be adjusted in the
  Advanced panel, and **Test Model** previews tags without leaving the admin
  panel.
- **Background Tagging Jobs** — long bulk runs can continue in the background
  with persistent progress, cancel/resume, a completion banner and a review
  view that applies predicted tags.
- **Multi-Frame Tagging** — sample multiple frames from videos and animated
  images, with configurable maximum frames and minimum frame consistency.

Open **Admin → System** to upload or create custom CSS themes and upload a
standalone background image without creating a post first.

## Project layout

```text
src/            Rust crate: routes/, ai_tagger/, db, auth, search, media, …
frontend/       HTML templates, CSS themes, JavaScript and translations
migrations/     SQLx migrations
docs/           Installation guide, API reference, search syntax, gallery
deploy/         Quadlet units, container files and install scripts
bench/          Benchmark harness and measured results
scripts/        Build, packaging, smoke-test and endpoint helpers
tests/          Test fixtures
```

## Development

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

The suite has 157 tests (`cargo test`): 148 run by default, including a
PostgreSQL integration test that exercises the migrations and queries against
a real database. The 9 ignored tests are documented property-test
counterexamples plus one benchmark.

See [CHANGELOG.md](CHANGELOG.md) for release notes.

Windows helpers in `scripts/`: `build-linux.ps1` cross-compiles a ready-to-copy
Linux folder with Zig, `package-linux.ps1` assembles the release package,
`smoke-test.ps1` boots demo mode and exercises pages and APIs, and
`verify-endpoints.ps1` checks that every frontend endpoint maps to a Rust route.

See [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

## How this was built

This port was written with substantial **AI assistance**. AI coding agents
produced most of the Rust implementation, migration SQL, tests and
documentation under human direction, review and iteration. The UI assets and
the original design are human work from the Blombooru project.

What that means for you:

- The code is formatted, linted (`clippy -D warnings`), tested and smoke-tested,
  but it has had far less human review than a hand-written project. Review it
  before trusting it with data you care about.
- AI-assisted code may not be eligible for copyright protection in some
  jurisdictions. The MIT license covers the project as a whole and its
  human-authored parts; no warranty is made about the copyrightability of any
  individual file.
- Contributions you submit are licensed under MIT, like the rest of the
  project.

## License and attribution

This project is licensed under the **MIT License** — see [LICENSE](LICENSE).

It is a reimplementation of Blombooru by **Blomblo**, and the UI assets
(templates, CSS, JavaScript, themes, translations) are reused from that project
under the MIT License:

```text
Copyright (c) 2025 Blomblo
Copyright (c) 2026 blombooru-rs contributors
```

Third-party crates, bundled frontend assets, color themes and the test fixture
are listed with their licenses in [ACKNOWLEDGEMENTS.md](ACKNOWLEDGEMENTS.md).
Runtime dependencies installed separately include FFmpeg (LGPL/GPL depending on
build), ONNX Runtime (MIT) and PostgreSQL (PostgreSQL License); container images
install FFmpeg from the distribution, where its source is available. The AI
model is Apache-2.0 and is downloaded, not redistributed. The JPEG XL test
fixture is CC BY 4.0 (see [tests/fixtures/README.md](tests/fixtures/README.md)).

## Disclaimer

This software is provided "as is", without warranty of any kind. You are solely
responsible for the media you host, for complying with copyright and privacy
law, and for securing your instance. See [DISCLAIMER.md](DISCLAIMER.md) and
[SECURITY.md](SECURITY.md).
