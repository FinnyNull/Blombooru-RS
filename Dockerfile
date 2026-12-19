# syntax=docker/dockerfile:1

# --- Source build (default `docker build .`) -------------------------------
FROM rust:1-bookworm AS builder
WORKDIR /build
# dav1d-sys (image/avif-native): bookworm libdav1d-dev is older than required,
# so build dav1d statically from source (meson+ninja+nasm).
RUN apt-get update \
 && apt-get install -y --no-install-recommends meson ninja-build \
 && if [ "$(dpkg --print-architecture)" = "amd64" ]; then apt-get install -y --no-install-recommends nasm; fi \
 && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
COPY migrations ./migrations
ENV SYSTEM_DEPS_DAV1D_BUILD_INTERNAL=always
RUN cargo build --release && cp target/release/blombooru-rs /blombooru-rs

# Used by the release workflow to compile once and share the binary with the
# three image jobs.
FROM scratch AS binary-export
COPY --from=builder /blombooru-rs /blombooru-rs

# --- Prebuilt release targets ----------------------------------------------
# release.yml downloads the compiled binary to dist/blombooru-rs before
# building these targets. The CUDA targets start from the runtime base images
# published by .github/workflows/cuda-base.yml so the multi-GB NVIDIA wheels
# are not reinstalled on every release.
FROM debian:bookworm-slim AS runtime-base
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg ca-certificates \
 && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1000 appuser \
 && mkdir -p /app/media/original /app/media/thumbnails /app/media/transcoded \
      /app/media/cache/stripped /app/data /app/data/models \
      /app/data/custom_models /app/data/ai_tagger_jobs \
      /app/data/custom_backgrounds /app/data/custom_themes \
 && chown -R appuser:appuser /app
WORKDIR /app
ENV BLOMBOORU_BASE_DIR=/app
EXPOSE 8000
CMD ["/app/blombooru-rs"]

FROM runtime-base AS final-prebuilt
COPY dist/blombooru-rs /app/blombooru-rs
COPY web /app/web
USER appuser

# Recent CUDA runtime (onnxruntime-gpu 1.23.2 / cuDNN 9.24.0.43).
FROM ghcr.io/finnynull/blombooru-rs:cuda-base-latest AS cuda-latest-prebuilt
USER root
COPY dist/blombooru-rs /app/blombooru-rs
COPY web /app/web
USER appuser

# Legacy CUDA runtime for older drivers/GPUs (onnxruntime-gpu 1.22.0 / cuDNN 9.10.2.21).
FROM ghcr.io/finnynull/blombooru-rs:cuda-base-legacy AS cuda-legacy-prebuilt
USER root
COPY dist/blombooru-rs /app/blombooru-rs
COPY web /app/web
USER appuser

# --- Default target (plain image, built from source) -----------------------
# Keep last so plain `docker build .` builds this without needing dist/ or the
# published CUDA runtime base images.
FROM runtime-base AS final
COPY --from=builder /blombooru-rs /app/blombooru-rs
COPY web /app/web
USER appuser
