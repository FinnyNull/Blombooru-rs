# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- JWT signing and verification no longer panic with `jsonwebtoken` 12: the
  crate now enables its `rust_crypto` provider. Login and session cookies in
  the `v0.1.31` image were affected; `v0.1.32` supersedes it.
- Media pages no longer prefetch the full-size previous/next images on load;
  the toolkit prefetches only after hovering or focusing a navigation button.
- Previous/next navigation now follows the gallery's filters, sort order,
  parent-only view and album order instead of raw media IDs.

### Security

- Updated `serde_json` past RUSTSEC-2026-0649 and RUSTSEC-2026-0650.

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
