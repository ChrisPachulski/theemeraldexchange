# Multi-stage build for the recommender (crates/recommender, bin eex-recommender):
# /score, /events/*, /metrics/funnel and the in-process jobs (03:30 optimizer,
# 04:00 TMDB changes then featurize, hourly retention + ranker warm).
#
# Build context is the REPO ROOT (see docker-compose.yml) so cargo resolves the
# full workspace: the recommender depends on media-core and emerald-contracts.
# CI builds this image; the NAS never compiles it.

# BIN_SOURCE: 'builder' (default) compiles the binary in this Dockerfile, the
# NAS fallback and tagged-release path. CI passes 'prebuilt': it compiles all
# five service binaries once in one shared target directory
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
 && cargo build --release -p recommender --bin eex-recommender \
 && cp /build/target/release/eex-recommender /usr/local/bin/eex-recommender

# Prebuilt binary from the build context (see BIN_SOURCE above). The same cargo
# command, compiler image and profile produce it, so the bytes match.
FROM scratch AS prebuilt
COPY --chmod=0755 prebuilt/eex-recommender /usr/local/bin/eex-recommender

FROM ${BIN_SOURCE} AS bin

# ---------------------------------------------------------------------------
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime

WORKDIR /srv

# ca-certificates: TLS to TMDB and Anthropic. curl: the HEALTHCHECK. gosu: the
# entrypoint chowns the bind-mounted /data as root, then drops to uid 10001.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gosu \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /data /srv/minilm /srv/gte-small \
 && groupadd --system --gid 10001 recommender \
 && useradd --system --uid 10001 --gid recommender --home-dir /srv --no-create-home recommender \
 && chown -R recommender:recommender /data /srv

# all-MiniLM-L6-v2 at the pinned revision c9745ed, sha256-checked at build time
# (Dockerfile frontend >= 1.6). /srv/minilm is created above and the files are
# owned by uid 10001: with ADD creating the dir itself, the first CI image gave
# uid 10001 EACCES on config.json. Same files the Python image downloaded into
# /data/hf-cache at featurize time; `eex-recommender verify-embedding` proves
# them against the committed baseline in CI.
ARG MINILM=https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/resolve/c9745ed1d9f207416be6d2e6f8de32d1f16199bf
ADD --chown=10001:10001 --chmod=644 --checksum=sha256:953f9c0d463486b10a6871cc2fd59f223b2c70184f49815e7efbcab5d8908b41 ${MINILM}/config.json /srv/minilm/config.json
ADD --chown=10001:10001 --chmod=644 --checksum=sha256:be50c3628f2bf5bb5e3a7f17b1f74611b2561a3a27eeab05e5aa30f411572037 ${MINILM}/tokenizer.json /srv/minilm/tokenizer.json
ADD --chown=10001:10001 --chmod=644 --checksum=sha256:53aa51172d142c89d9012cce15ae4d6cc0ca6895895114379cacb4fab128d9db ${MINILM}/model.safetensors /srv/minilm/model.safetensors

# gte-small (MIT) at the pinned revision 17e1f34, the encoder of plain-language
# search, pinned and checked the same way. Loaded only when search is enabled.
ARG GTE=https://huggingface.co/thenlper/gte-small/resolve/17e1f347d17fe144873b1201da91788898c639cd
ADD --chown=10001:10001 --chmod=644 --checksum=sha256:00273cdfb3e05c7304d180270bdef8adae45023e7bdfc396338bdd815943dc59 ${GTE}/config.json /srv/gte-small/config.json
ADD --chown=10001:10001 --chmod=644 --checksum=sha256:da0e79933b9ed51798a3ae27893d3c5fa4a201126cef75586296df9b4d2c62a0 ${GTE}/tokenizer.json /srv/gte-small/tokenizer.json
ADD --chown=10001:10001 --chmod=644 --checksum=sha256:9a1eb90bbac323ea08aa5629b624fe6ae75db121b904799c2266a1e2c2de22d2 ${GTE}/model.safetensors /srv/gte-small/model.safetensors

COPY --from=bin /usr/local/bin/eex-recommender /usr/local/bin/eex-recommender
COPY --chmod=755 crates/recommender/docker-entrypoint.sh /usr/local/bin/recommender-entrypoint

ENV RECOMMENDER_DB_PATH=/data/exchange.db
ENV RECOMMENDER_MODEL_DIR=/srv/minilm
ENV RECOMMENDER_SEARCH_MODEL_DIR=/srv/gte-small
# glibc's per-thread heaps hold on to about 100 MB after the search index loads.
ENV MALLOC_ARENA_MAX=2

# Fixed listen address 0.0.0.0:8000; compose publishes it to the host loopback.
EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8000/health || exit 1

ENTRYPOINT ["/usr/local/bin/recommender-entrypoint"]
CMD ["eex-recommender"]
