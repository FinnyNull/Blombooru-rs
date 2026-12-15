# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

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

### Added

- "Add Preview Cache" maintenance action, which pre-renders the 1600 px WebP
  previews used by the media page. Existing previews are skipped.
- AI tagger v2.1.0 features: external AI tagger providers, custom ONNX model
  upload with per-model inference settings and Test Model diagnostics,
  persistent background tagging jobs with a resume/review banner, and
  multi-frame tagging for videos and animated images.
- Standalone custom background image uploads with validation, sanitization,
  hardened serving, and backup/restore support.

### Fixed

- JWT signing and verification no longer panic with `jsonwebtoken` 12; the
  `rust_crypto` provider is now enabled. Login and session cookies on
  `main`/0.1.31 were affected.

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
