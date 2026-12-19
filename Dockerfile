# syntax=docker/dockerfile:1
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

FROM python:3.12-slim AS cuda-libs-latest
# `[cuda]` pulls the NVIDIA user-mode libs the CUDA EP links against
# (cuda-runtime, cufft, curand, cublas, nvrtc); without them the EP shared
# library fails to load and ORT silently falls back to CPU.
RUN pip install --no-cache-dir --target /opt/cuda-libs \
      'onnxruntime-gpu[cuda]==1.23.2' nvidia-cudnn-cu12==9.24.0.43

FROM python:3.12-slim AS cuda-libs-legacy
RUN pip install --no-cache-dir --target /opt/cuda-libs \
      'onnxruntime-gpu[cuda]==1.22.0' nvidia-cudnn-cu12==9.10.2.21

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg ca-certificates \
 && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1000 appuser \
 && mkdir -p /app/media/original /app/media/thumbnails /app/media/transcoded \
      /app/media/cache/stripped /app/data /app/data/models \
      /app/data/custom_models /app/data/ai_tagger_jobs \
      /app/data/custom_backgrounds /app/data/custom_themes \
 && chown -R appuser:appuser /app
COPY --from=builder /blombooru-rs /app/blombooru-rs
COPY web /app/web
WORKDIR /app
USER appuser
ENV BLOMBOORU_BASE_DIR=/app
EXPOSE 8000
CMD ["/app/blombooru-rs"]

# Recent CUDA runtime (onnxruntime-gpu 1.23.2 / cuDNN 9.24.0.43).
# Tag: ghcr.io/finnynull/blombooru-rs:latest-cuda
FROM runtime AS cuda-latest
COPY --from=cuda-libs-latest /opt/cuda-libs /opt/cuda-libs
ENV LD_LIBRARY_PATH=/opt/cuda-libs/onnxruntime/capi:/opt/cuda-libs/nvidia/cudnn/lib:/opt/cuda-libs/nvidia/cublas/lib:/opt/cuda-libs/nvidia/cuda_runtime/lib:/opt/cuda-libs/nvidia/cuda_nvrtc/lib:/opt/cuda-libs/nvidia/cufft/lib:/opt/cuda-libs/nvidia/curand/lib

# Legacy CUDA runtime for older drivers/GPUs (onnxruntime-gpu 1.22.0 / cuDNN 9.10.2.21).
# Tag: ghcr.io/finnynull/blombooru-rs:legacy-cuda
FROM runtime AS cuda-legacy
COPY --from=cuda-libs-legacy /opt/cuda-libs /opt/cuda-libs
ENV LD_LIBRARY_PATH=/opt/cuda-libs/onnxruntime/capi:/opt/cuda-libs/nvidia/cudnn/lib:/opt/cuda-libs/nvidia/cublas/lib:/opt/cuda-libs/nvidia/cuda_runtime/lib:/opt/cuda-libs/nvidia/cuda_nvrtc/lib:/opt/cuda-libs/nvidia/cufft/lib:/opt/cuda-libs/nvidia/curand/lib

# Default target (plain image) — keep last so `docker build .` builds this one.
FROM runtime AS final
