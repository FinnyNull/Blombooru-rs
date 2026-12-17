# syntax=docker/dockerfile:1

FROM docker.io/lukemathwalker/cargo-chef:0.1.78-rust-1-bookworm AS chef
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# Compile dependencies against the recipe skeleton; this layer is reused as
# long as Cargo.toml/Cargo.lock/Rust toolchain stay unchanged.
RUN cargo chef cook --release --locked --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations
COPY frontend ./frontend
RUN cargo build --release --locked --bin blombooru-rs

FROM docker.io/library/debian:trixie-slim AS runtime
# Default to UID/GID 1000 for standalone builds. The installers and run.sh
# pass the installing user's UID/GID; override with
# --build-arg PUID=<uid> --build-arg PGID=<gid>.
ARG PUID=1000
ARG PGID=1000
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl ffmpeg libheif-examples libonnxruntime1.21 \
    && rt_lib="$(find /usr/lib -name 'libonnxruntime.so*' -print -quit)" \
    && test -n "$rt_lib" \
    && ln -s "$rt_lib" /usr/local/lib/libonnxruntime.so.1 \
    && ldconfig \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid "${PGID}" appuser \
    && useradd --create-home --uid "${PUID}" --gid appuser appuser \
    && mkdir -p /app/data /app/media/original /app/media/cache /app/media/thumbnails /app/media/transcoded \
        /data /media/original /media/cache /media/thumbnails /media/transcoded \
    && chown -R appuser:appuser /app /data /media

COPY --from=builder /app/target/release/blombooru-rs /usr/local/bin/blombooru-rs
COPY --chown=appuser:appuser frontend /app/frontend
COPY --chown=appuser:appuser migrations /app/migrations

USER appuser
WORKDIR /app
ENV RUST_LOG=info \
    DATA_DIR=/app/data \
    MEDIA_DIR=/app/media \
    FRONTEND_DIR=/app/frontend \
    ORT_DYLIB_PATH=/usr/local/lib/libonnxruntime.so.1 \
    PORT=8000
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --fail --silent http://127.0.0.1:8000/api/health || exit 1
CMD ["blombooru-rs"]
