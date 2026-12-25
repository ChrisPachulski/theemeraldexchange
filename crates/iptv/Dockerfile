# Multi-stage build for the iptv Rust service (live TV, EPG, DVR).
#
# Build context is the REPO ROOT (see docker-compose.yml) so cargo resolves the
# full workspace: iptv depends on media-core and emerald-contracts.
#
# Runtime: debian-slim + Debian's stock ffmpeg (libx264 included). The service
# spawns ffmpeg for the AVPlayer live remux (and the H.264 re-encode of non-H.264
# channels), feed-check captures and DVR recordings. CPU encode only: the iGPU
# belongs to the transcoder. CI builds this image; the NAS never compiles it.

# BIN_SOURCE: 'builder' (default) compiles the binary in this Dockerfile, the
# NAS fallback and tagged-release path. CI passes 'prebuilt': it compiles
# each of the five service binaries once, on a runner of its own
# (scripts/ci-build-binaries.sh) and stages them in prebuilt/, so BuildKit
# skips the builder stage here.
ARG BIN_SOURCE=builder

FROM rust:1.100-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS builder

WORKDIR /build

# Workspace resolution needs every member manifest present; .dockerignore
# already excludes target/.
COPY Cargo.toml Cargo.lock LICENSE ./
COPY crates ./crates

# Compile-parallelism cap for shared hosts (see crates/transcoder/Dockerfile for
# the Plex brown-out history). compose interpolates an unset value to "", which
# cargo cannot parse, so the RUN normalizes empty to unset (cargo default).
ARG CARGO_BUILD_JOBS
# BuildKit cache mounts keep target/ and the registry across builds, so a source
# change recompiles only the changed crates. They are not in the image layer, so
# the binary is copied out for the runtime stage.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/build/target,sharing=locked \
    if [ -z "${CARGO_BUILD_JOBS:-}" ]; then unset CARGO_BUILD_JOBS; fi \
 && cargo build --release -p iptv \
 && cp /build/target/release/iptv /usr/local/bin/iptv-bin

# Prebuilt binary from the build context (see BIN_SOURCE above). The same cargo
# command, compiler image and profile produce it, so the bytes match.
FROM scratch AS prebuilt
COPY --chmod=0755 prebuilt/iptv /usr/local/bin/iptv-bin

FROM ${BIN_SOURCE} AS bin

# ---------------------------------------------------------------------------
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime

WORKDIR /srv

# ca-certificates: ffmpeg verifies the provider's TLS through the egress proxy's
# CONNECT tunnel. curl: the HEALTHCHECK. /data holds iptv.db, recordings and
# snapshots (a volume at runtime).
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl ffmpeg \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /data \
 && groupadd --system --gid 10004 iptv \
 && useradd --system --uid 10004 --gid iptv --home-dir /srv --no-create-home iptv \
 && chown -R iptv:iptv /data /srv

COPY --from=bin /usr/local/bin/iptv-bin /usr/local/bin/iptv

# 0.0.0.0 so the backend reaches it over the docker network; compose publishes
# the port to the host loopback only.
ENV IPTV_HOST=0.0.0.0
ENV IPTV_PORT=8004
ENV IPTV_FFMPEG_BIN=/usr/bin/ffmpeg
ENV IPTV_DB_PATH=/data/iptv.db
ENV DVR_DIR=/data/recordings
ENV DB_BACKUP_DIR=/data/backups
# Remux and capture scratch: a tmpfs in compose.
ENV IPTV_REMUX_TMP_DIR=/tmp/iptv-remux
# SQLite temp tables (the EPG sync stages ~300 MB in one) spill to a file in
# TMPDIR, and /tmp is a RAM tmpfs charged to mem_limit that never shrinks;
# 2026-10-17 that OOM-killed the backend mid-sync twice while it ran this
# stack. Keep them on the data disk.
ENV SQLITE_TMPDIR=/data

EXPOSE 8004

USER iptv

HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8004/healthz || exit 1

CMD ["iptv"]
