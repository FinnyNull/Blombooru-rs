# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `migrate-from-python.sh` (in `deploy/`, included in release packages)
  migrates an upstream Python Blombooru PostgreSQL database into the Rust
  schema, preserving media rows, tags and AI tags, aliases, implications,
  albums, users and API keys while normalizing legacy `media/...` paths and
  converting classic MD5 media hashes to SHA-256 from the original files.
  Supports `--dry-run` and an original-file existence check.
- Login accepts legacy Python PBKDF2-SHA256 password hashes and transparently
  upgrades them to Argon2 after the first successful login.
- Added `deploy/IMPORT_FROM_BLOMBOORU.md`, a step-by-step guide for importing
  a classic Blombooru library, settings, themes, background and booru
  credentials into Blombooru-rs (also shipped in release packages).
- Full backup import now restores classic/Rust media rows (SHA-256 hashes,
  paths, metadata, tags and implied tags), parent/child links, albums and
  hierarchy, tag implications, booru configurations and custom theme metadata,
  and the onboarding page can restore a full backup ZIP directly.

### Changed

- "Generate missing thumbnails", "Regenerate all thumbnails", and demo-mode
  thumbnail jobs now use 4 parallel workers instead of a single core. Jobs
  reuse cached 1600 px previews when present, avoid RGBA conversion for RGB
  WebP encoding, and stream non-JXL image decoding without buffering the full
  compressed file.

### Fixed

- Custom theme export now produces a classic-compatible `.blombooru-theme` ZIP
  bundle (`theme.css` + `theme.json`) with the real `is_dark` value.
- Tag implication list/expand/backfill endpoints no longer fail with a 503
  JSON/TEXT decode mismatch when implications exist.

## [0.1.34] - 2026-12-17

### Changed

- GPU release packages now ship a prebuilt-binary `Containerfile.gpu` matching
  the CPU package, so `install-postgres-gpu.sh` no longer tries to build from
  missing Cargo sources.
- Container images create the runtime user after the heavy apt/CUDA/ONNX
  layers, so changing `PUID`/`PGID` only rebuilds a small layer.
- All CPU images now listen on container port 8080 (matching prebuilt and GPU
  images), and Quadlet installers honor `APP_PORT` when publishing the port.
- Compose falls back to `PUID`/`PGID` `1000:1000` when unset for portable
  cross-platform startup; Linux users can still set host IDs in `.env` or the
  environment.
- Release workflow publishes both CPU and GPU GHCR images and generates release
  notes from all commits since the previous tag, including direct-to-main
  commits.
- Untracked-media scans now use batched requests, persist progress for resume
  after reload, and abort the scan request when cancelled.

### Fixed

- Quadlet installers verify PostgreSQL readiness, password synchronization,
  service state and `/api/health` before reporting success.
- CPU and GPU Quadlet templates consistently disable SELinux labeling without
  `:Z` bind mounts, and `run.sh` matches, so shared ACL-owned volumes work.
- Deleting an individual untracked upload item removes its preview thumbnail.

## [0.1.33] - 2026-12-17

### Changed

- Untracked media scanning and missing-media relinking now cover files directly
  in `media/original` as well as nested subfolders.
- Container images created by the installers, `run.sh`, and Compose use the
  installing user's UID/GID for `appuser` instead of a hardcoded `1000:1000`.
  Quadlet build units, Compose, and `run.sh` pass `PUID`/`PGID` to the image
  build; Compose reads them from `.env` (`id -u` / `id -g`). Existing volumes
  created by older images need a one-time `chown` after upgrading if ownership
  changed.

### Fixed

- Quadlet PostgreSQL installers can now be run directly from a source checkout
  (`sh deploy/install-postgres*.sh`) and accept source trees alongside prebuilt
  packages. They create and check persistent directories as the current user
  instead of running `sudo chown -R` on `PERSISTENT_ROOT`, and the GPU installer
  no longer adds SELinux `:Z` relabeling to the `data` and `media` mounts of the
  `SecurityLabelDisable=true` GPU container.
- Cancelling or leaving an upload session while scanned untracked media is
  still being added no longer deletes the original files under `media/original`;
  session cleanup only removes files staged inside the upload session directory.

## [0.1.32] - 2026-12-15

### Changed

- Image thumbnails are now lossy WebP (quality 85) instead of AVIF. The
  server can decode WebP with the `image` crate, and the existing "Regenerate
  thumbnails" maintenance job converts old AVIF thumbnails.
- Gallery preview variants for large/high-DPI tiles are now WebP too, and the
  broken-thumbnail fallback no longer renders a JPEG. WebP is the only
  thumbnail format the gallery requests.
- AVIF is no longer accepted as a thumbnail format, and the toolkit save-as
  download now produces a maximum-quality JPEG (q100) instead of AVIF.
- JPEG XL originals are now displayed as WebP (q90) instead of JPEG,
  and size-only thumbnail requests default to WebP.
- The media viewer paints the cached 400 px WebP thumbnail immediately,
  swaps in a 1600 px WebP rendition, and only fetches the full-size image for
  fullscreen/download. Prefetch targets the 1600 px variant and waits for the
  current image.
- Updated `serde` / `serde_json` to 1.0.230 / 1.0.157 and `ecdsa` to 0.17.1 to
  address RustSec advisories; `cargo audit` now reports no vulnerabilities.
- Updated dependencies: `base64` 0.23.1, `argon2` 0.6.0, `sqlx` 0.9.1,
  `walkdir` 3.1.0, `chrono` 0.4.46, `tokio` 1.54.2, and
  `docker/login-action` v4.

### Added

- "Add Preview Cache" maintenance action, which pre-renders the 1600 px WebP
  previews used by the media page. Existing previews are skipped.
- AI tagger v2.1.0 features: external AI tagger providers, custom ONNX model
  upload with per-model inference settings and Test Model diagnostics,
  persistent background tagging jobs with a resume/review banner, and
  multi-frame tagging for videos and animated images.
- Standalone custom background image uploads with validation, sanitization,
  hardened serving, and backup/restore support.
- Bulk custom date/source metadata editing and batch date scanning, plus
  related-media family deduplication and an unsaved-changes leave guard in
  the admin UI.

### Security

- Hardened onboarding and login rate limiting, added per-request CSP nonces,
  restricted URL-import proxying to verified media types, fixed booru-config
  DOM XSS, expanded SSRF blocking, enforced explicit authorization in compat
  fallback handlers, bounded backup imports, revoked JWTs on logout, masked
  and redacted API keys, and hardened theme IDs/settings validation.

### Fixed

- JWT signing and verification no longer panic with `jsonwebtoken` 12; the
  `rust_crypto` provider is now enabled. Login and session cookies on
  `main`/0.1.31 were affected.
- Deployment fixes: build the GPU image from source, add the compose GPU
  override and environment-driven DB host/port, tolerate unwritable data and
  media directories and SELinux volume labels at startup, pre-create both
  data path layouts for uid 10001, and pin ONNX Runtime 1.22.0/cuDNN 9.10.2.

## [0.1.31] - 2026-12-07

### Changed

- Updated dependencies: `http` 1.6, `infer` 0.22, `jsonwebtoken` 12 (adapting
  to the fallible `from_secret`), `sha2` 0.11 and `tower-http` 0.7.
- Updated GitHub Actions to their current major versions.

### Added

- PostgreSQL integration test that runs the migrations and queries against a
  real database in CI.
- Container image build check on every push or pull request.
- Release workflow that publishes the image to GHCR on `v*` tags.
- Dependabot updates for Cargo and GitHub Actions.
- `cargo audit` security workflow on dependency changes and weekly.

### Fixed

- Upgraded `zip` from 2.x to 9.x, addressing RUSTSEC-2026-0367,
  RUSTSEC-2026-0368, RUSTSEC-2026-0369, RUSTSEC-2026-0429, RUSTSEC-2026-0545
  and RUSTSEC-2026-0548 in archive extraction.
- ONNX Runtime is now genuinely optional: a missing library reports AI tagging
  as unavailable instead of panicking while building application state.

## [0.1.30] - 2026-12-06

First published snapshot of the Rust port.

### Added

- Rust/Axum backend with SQLx migrations and PostgreSQL storage.
- Authentication (Argon2, JWT sessions, API keys, admin-mode toggle) and
  one-time setup-token onboarding.
- Media uploads (direct and staged), SHA-256 deduplication, PDQ near-duplicate
  search, archive and URL imports with SSRF protection.
- Danbooru-style search, tag autocomplete/implications/aliases, albums and
  five-star ratings.
- Thumbnails, AVIF variants, FFmpeg video handling, JPEG XL/AVIF/WebP/TIFF
  support and share links.
- In-process ONNX Runtime AI tagging with optional CUDA.
- Backup export/restore, 20 themes, PWA support and four UI languages.
- Database-free local gallery mode.
- Reproducible benchmark harness comparing this port with the original
  application (see `bench/RESULTS.md`).
- CI (fmt, clippy, tests), gitleaks secret scanning and a container build.

[Unreleased]: https://github.com/FinnyNull/Blombooru-rs/compare/v0.1.31...HEAD
[0.1.31]: https://github.com/FinnyNull/Blombooru-rs/releases/tag/v0.1.31
[0.1.30]: https://github.com/FinnyNull/Blombooru-rs/releases/tag/v0.1.30
