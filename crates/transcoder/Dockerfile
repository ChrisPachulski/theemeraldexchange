# Multi-stage build for the transcoder (M4) Rust service.
#
# Stage 1 (builder): compiles the `transcoder` binary from the Rust
# workspace. Build context is the REPO ROOT (see docker-compose.yml) so
# cargo resolves the full workspace — transcoder depends on the
# media-core + emerald-contracts crates.
#
# Stage 2 (runtime): debian-slim + Debian's stock ffmpeg + Intel VAAPI stack.
# The transcoder spawns `ffmpeg` per session (tokio::process), so the
# binary MUST be present at runtime. The Rust binary is glibc-linked, so
# the runtime base matches the bookworm builder.
#
# ffmpeg provisioning — Debian's OWN ffmpeg, NOT mwader/static-ffmpeg (history):
# Intel hardware H.264 encode (§4.4) needs a DYNAMICALLY-linked ffmpeg with VAAPI
# plus the Intel runtime stack (the iHD driver + libva). A fully-static ffmpeg
# fundamentally cannot dlopen the iHD driver, so a hardware encoder could never
# open its device and the service silently fell back to libx264 on a weak
# 6-thread CPU. We use Debian's stock `ffmpeg` (built with --enable-vaapi) plus
# `intel-media-va-driver` (the iHD driver) and `libva` — all from the official
# Debian repos, no third-party/vendor build — and encode via VAAPI (h264_vaapi),
# the native Linux video API. Hardware encode ALSO requires /dev/dri/renderD128
# mapped in and the process in the render node's group — both wired in
# docker-compose.yml. Without the device the binary still runs everything on the
# CPU (graceful: the boot smoke-test demotes VAAPI→libx264), so the image is safe
# even on a box with no iGPU.

# BIN_SOURCE: 'builder' (default) compiles the binary in this Dockerfile, the
# NAS fallback and tagged-release path. CI passes 'prebuilt': it compiles
# each of the five service binaries once, on a runner of its own
# (scripts/ci-build-binaries.sh) and stages them in prebuilt/, so BuildKit
# skips the builder stage here.
ARG BIN_SOURCE=builder

FROM rust:1.100-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS builder

WORKDIR /build

# Workspace resolution needs every member manifest present. Copying the
# whole crates/ tree is simplest; .dockerignore already excludes target/.
COPY Cargo.toml Cargo.lock LICENSE ./
COPY crates ./crates

# Compile-parallelism cap for constrained / shared hosts. The NAS deploy passes
# --build-arg CARGO_BUILD_JOBS=2 (via docker-compose build.args) so a rebuild
# uses at most N of the box's cores and CANNOT pin the CPU and starve co-tenant
# services (Plex shares this host). Unset (CI / dev) = cargo's default (all
# cores). A real prior incident: an uncapped rebuild drove load to 73 on the
# 6-thread NAS and brown-outed Plex for ~13 minutes.
# NOTE: compose interpolates an unset CARGO_BUILD_JOBS to an EMPTY string, and
# cargo reads this env var natively — empty is a parse error, so the RUN below
# normalizes empty → unset (cargo default) before building.
ARG CARGO_BUILD_JOBS
# BuildKit cache mounts make rebuilds INCREMENTAL: the compiled-dependency
# `target/` and the downloaded crate `registry/` persist across builds, so a
# source change recompiles only the handful of changed crates (~1-2 min, light)
# instead of the whole 400-crate workspace from cold (~20-30 min, the load storm
# that brown-outed Plex). The cache mounts are NOT part of the image layer, so
# the built binary is copied OUT to a normal path for the runtime stage to grab.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/build/target,sharing=locked \
    if [ -z "${CARGO_BUILD_JOBS:-}" ]; then unset CARGO_BUILD_JOBS; fi \
 && cargo build --release -p transcoder \
 && cp /build/target/release/transcoder /usr/local/bin/transcoder-bin

# Prebuilt binary from the build context (see BIN_SOURCE above). The same cargo
# command, compiler image and profile produce it, so the bytes match.
FROM scratch AS prebuilt
COPY --chmod=0755 prebuilt/transcoder /usr/local/bin/transcoder-bin

FROM ${BIN_SOURCE} AS bin

# ---------------------------------------------------------------------------
# whisper.cpp for spoken-language identification (src/langid.rs, media-core's
# language gate). whisper-cli is built from a pinned tag whose commit is checked,
# CPU only, with static ggml libs and no OpenMP, so the runtime needs nothing
# beyond libstdc++. GGML_NATIVE is off so the binary never depends on the build
# host's CPU; amd64 enables AVX2/FMA/F16C/BMI2 by hand (the NAS's Pentium Gold
# 8505 has them). The multilingual base model (detection needs a multilingual
# model, not .en) comes from a pinned Hugging Face revision and is checked
# against its SHA-256. CARGO_BUILD_JOBS caps this compile too (default 2).
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS whisper

ARG TARGETARCH
ARG CARGO_BUILD_JOBS
ARG WHISPER_CPP_TAG=v1.9.6
ARG WHISPER_CPP_COMMIT=96ec4d9823e9d0211944172da35f9f29134af990
ARG WHISPER_MODEL_REV=5359861c739e955e79d9a303bcbc70fb988958b1
ARG WHISPER_MODEL_SHA256=60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git cmake make g++ \
 && rm -rf /var/lib/apt/lists/*
RUN git clone --depth 1 --branch "$WHISPER_CPP_TAG" https://github.com/ggml-org/whisper.cpp /src \
 && test "$(git -C /src rev-parse HEAD)" = "$WHISPER_CPP_COMMIT" \
 && cpu="" \
 && if [ "$TARGETARCH" = "amd64" ]; then \
      cpu="-DGGML_AVX=ON -DGGML_AVX2=ON -DGGML_FMA=ON -DGGML_F16C=ON -DGGML_BMI2=ON"; \
    fi \
 && cmake -S /src -B /build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
      -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DWHISPER_BUILD_TESTS=OFF \
      -DWHISPER_BUILD_SERVER=OFF $cpu \
 && cmake --build /build --target whisper-cli -j "${CARGO_BUILD_JOBS:-2}" \
 && install -m 0755 /build/bin/whisper-cli /usr/local/bin/whisper-cli \
 && mkdir -p /opt/whisper \
 && curl -fsSL -o /opt/whisper/ggml-base.bin \
      "https://huggingface.co/ggerganov/whisper.cpp/resolve/$WHISPER_MODEL_REV/ggml-base.bin" \
 && echo "$WHISPER_MODEL_SHA256  /opt/whisper/ggml-base.bin" | sha256sum -c -

# ---------------------------------------------------------------------------
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime

WORKDIR /srv

# ffmpeg + the Intel VAAPI runtime, all from the official Debian repos:
#   ffmpeg                 — built with --enable-vaapi AND --enable-libplacebo
#   intel-media-va-driver  — the iHD VA driver for Gen graphics (Alder Lake)
#   libva2 / libva-drm2    — the VAAPI userspace the driver plugs into
#   mesa-vulkan-drivers    — Intel ANV Vulkan ICD (/usr/share/vulkan/icd.d) +
#                            libvulkan1 loader; REQUIRED by the libplacebo filter,
#                            which is how Dolby Vision (esp. Profile 5) gets its
#                            RPU applied (`apply_dolbyvision`) so it tone-maps to
#                            correct SDR instead of green/magenta garbage. The
#                            iGPU render node (/dev/dri/renderD128, already mapped
#                            for VAAPI) backs both VAAPI and Vulkan.
# Tesseract 5 reads image subtitles (PGS / VOBSUB) into text ahead of playback
# (src/subs/ocr.rs). Debian's language packs are the small "fast" models:
# eng 4.0 MB, spa 2.3, fra 1.1, deu 1.5, ita 2.7, por 2.0, rus 3.8, jpn 2.4;
# with the engine and Leptonica (about 7 MB) that is roughly 27 MB of image.
# The orientation model (osd, 10 MB) is a hard dependency of the package but
# is never loaded for single-block pages, so it is deleted. A track in a
# language without a pack falls back to eng when its script is Latin and is
# skipped otherwise; add tesseract-ocr-<lang> here to cover more (kor 1.6 MB,
# chi-sim 2.4, ara 1.4 — not installed because they are unmeasured).
# curl is retained for the container HEALTHCHECK (audit 9-0). Then create a
# non-root user that owns /scratch (where ffmpeg writes HLS segments).
#
# intel-media-va-driver is amd64-only (Intel iGPU — the whole point of it);
# on arm64 (plan 006 Phase 5 multi-arch publish) apt has no such package and
# the install exit-100s the build. Arch-split it: arm64 images run CPU
# (libx264) transcode — the boot smoke-test already demotes missing HW
# encoders gracefully, so the same binary/config works on both.
ARG TARGETARCH
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl ffmpeg libva2 libva-drm2 \
      mesa-vulkan-drivers libvulkan1 \
      tesseract-ocr tesseract-ocr-eng tesseract-ocr-spa tesseract-ocr-fra \
      tesseract-ocr-deu tesseract-ocr-ita tesseract-ocr-por \
      tesseract-ocr-rus tesseract-ocr-jpn \
 && rm -f /usr/share/tesseract-ocr/5/tessdata/osd.traineddata \
 && if [ "$TARGETARCH" = "amd64" ]; then \
      apt-get install -y --no-install-recommends intel-media-va-driver; \
    fi \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /scratch \
 && groupadd --system --gid 10003 transcoder \
 && useradd --system --uid 10003 --gid transcoder --home-dir /srv --no-create-home transcoder \
 && chown -R transcoder:transcoder /scratch /srv

# From the persisted copy made in the builder (the `target/` cache mount that
# produced it is ephemeral and not present in the builder layer).
COPY --from=bin /usr/local/bin/transcoder-bin /usr/local/bin/transcoder
# The same binary under two more names: the nightly pre-encode queue refresh,
# run from the host's cron through `docker exec` (scripts/preencode-refresh.sh),
# and the predictor's grader (scripts/grade-preencode.sh). Neither opens a socket.
RUN ln -s transcoder /usr/local/bin/preencode-plan \
 && ln -s transcoder /usr/local/bin/preencode-replay
# Language identification (see the whisper stage): binary and model, read-only.
COPY --from=whisper /usr/local/bin/whisper-cli /usr/local/bin/whisper-cli
COPY --from=whisper /opt/whisper /opt/whisper
ENV TRANSCODER_WHISPER_BIN=/usr/local/bin/whisper-cli
ENV TRANSCODER_WHISPER_MODEL=/opt/whisper/ggml-base.bin
# Image-subtitle OCR (src/subs/ocr.rs); unset leaves it unavailable.
ENV TRANSCODER_TESSERACT_BIN=/usr/bin/tesseract

# Bind 0.0.0.0 inside the container so media-core/backend can reach it over
# the docker network; compose publishes the port to the host loopback only.
# Pin the port explicitly so the published port and the binary default match
# (binary default is 8090; we run on 8003).
ENV TRANSCODER_HOST=0.0.0.0
ENV TRANSCODER_PORT=8003
ENV TRANSCODER_FFMPEG_BIN=/usr/bin/ffmpeg
ENV TRANSCODER_TMP_DIR=/scratch
# Source-path confinement default; compose mounts the library at /media.
ENV TRANSCODER_MEDIA_ROOT=/media
# libplacebo (DV re-encode path) writes a Vulkan shader cache under $XDG_CACHE_HOME
# (default $HOME/.cache = /srv/.cache, which is read-only here → a per-session
# "Failed to create … shader cache … disabling" warning + a shader recompile on
# every DV session). Point it at /scratch, which EXISTS and is writable at runtime
# (the compose mount); a non-existent dir here makes libplacebo hard-fail instead
# of gracefully disabling. Non-DV sessions never touch libplacebo, so this is inert.
ENV XDG_CACHE_HOME=/scratch
# Pin the Intel iHD VA driver (the package also ships the legacy i965). VAAPI
# device open fails closed → the boot smoke-test demotes to libx264 if absent.
ENV LIBVA_DRIVER_NAME=iHD

EXPOSE 8003

# Drop root (audit 9-0). ffmpeg writes only to /scratch and reads the library
# via the read-only bind mount; no root needed at runtime.
# CAUTION: this `chown` of /scratch is MASKED at runtime when compose mounts a
# tmpfs over /scratch. A tmpfs mount with options (size=) defaults to root:root
# 0755, NOT this uid — so the compose tmpfs MUST set `mode=1777` or the
# transcoder cannot create a session dir (EACCES on every real transcode). The
# image chown only matters when /scratch is NOT a tmpfs (e.g. local `cargo run`).
USER transcoder

# Liveness/readiness probe (audit 9-0/9-1). /health is public (no auth).
HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8003/health || exit 1

CMD ["transcoder"]
