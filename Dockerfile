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
# building this target. There is a single image (`:latest`): the AI tagger's
# CUDA runtime libraries are downloaded on demand from Admin -> AI Tagger
# into data/cuda-libs/ (see src/ai_tagger.rs), so no multi-GB CUDA image is
# needed. LD_LIBRARY_PATH is declared here so the search path exists from
# process start, before the libraries arrive; the app re-execs itself after
# the first download so the loader picks the directories up.
# Debian 13 (trixie) ships ffmpeg 7.1 built against libjxl 0.11, whose
# JPEG XL decoder is markedly faster (and warning-free) compared with
# bookworm's ffmpeg 5.1 / libjxl 0.7 on modern JXL codestreams.
FROM debian:trixie-slim AS runtime-base
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg ca-certificates libstdc++6 \
 && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1000 appuser \
 && mkdir -p /app/media/original /app/media/thumbnails /app/media/transcoded \
      /app/media/cache/stripped /app/data /app/data/models \
      /app/data/custom_models /app/data/ai_tagger_jobs \
      /app/data/custom_backgrounds /app/data/custom_themes \
 && chown -R appuser:appuser /app
WORKDIR /app
ENV BLOMBOORU_BASE_DIR=/app
ENV LD_LIBRARY_PATH=/app/data/cuda-libs/onnxruntime/capi:/app/data/cuda-libs/nvidia/cudnn/lib:/app/data/cuda-libs/nvidia/cublas/lib:/app/data/cuda-libs/nvidia/cuda_runtime/lib:/app/data/cuda-libs/nvidia/cuda_nvrtc/lib:/app/data/cuda-libs/nvidia/cufft/lib:/app/data/cuda-libs/nvidia/curand/lib
EXPOSE 8000
CMD ["/app/blombooru-rs"]

FROM runtime-base AS final-prebuilt
COPY dist/blombooru-rs /app/blombooru-rs
COPY web /app/web
USER appuser

# --- Default target (built from source) ------------------------------------
# Keep last so plain `docker build .` builds this without needing dist/.
FROM runtime-base AS final
COPY --from=builder /blombooru-rs /app/blombooru-rs
COPY web /app/web
USER appuser
