# Contributing

Thanks for your interest in Blombooru Rust. This repository is a Rust/Axum port
of Blombooru; the frontend templates and static assets are shared with the
original project.

## Prerequisites

- Rust 1.92 or newer (see `rust-version` in `Cargo.toml`)
- PostgreSQL 17 (optional; without `DATABASE_URL` the server runs in the
  database-free local gallery mode)
- FFmpeg (optional; video probing and thumbnails)
- ONNX Runtime 1.21 or newer (optional; AI tagging)

## Getting started

```bash
# Clone your fork of the repository, then:
cd blombooru-rs
cp .env.example .env
# Edit .env: set POSTGRES_PASSWORD and SECRET_KEY for database mode.
cargo run
```

See `README.md` for local-gallery, PostgreSQL, Podman, and AI-tagging setup.

## Before opening a pull request

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```

- Keep changes focused and explain the behavior being changed.
- New API endpoints should be registered in the route table and documented under
  `docs/internal-api/`.
- Database changes belong in `migrations/` as new timestamped SQL files. Do not
  edit migrations that have already shipped.
- The frontend is plain HTML/JS/CSS under `frontend/`; there is no Node build
  step. Tailwind source lives in `tailwind/input.css`; rebuild the generated CSS
  with the Tailwind CLI if you change it.
- Do not commit `.env`, `data/`, `media/`, `target/`, or `dist/`.

## License

By contributing, you agree that your contributions are licensed under the MIT
License (see `LICENSE`).
