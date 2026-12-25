# The self-updater's own image (selfhost/docker-compose.updater.yml).
#
# Build context is the REPO ROOT:
#   docker build -f crates/updater/Dockerfile .
#
# It holds the Docker socket, so it holds as little else as possible: three
# static programs and the public release key. No shell, no package manager.
# Why it exists at all, and why like this: crates/updater/src/resident.rs.

FROM rust:1.100-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32 AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock LICENSE ./
COPY crates ./crates
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/build/target,sharing=locked,id=updater-musl-target \
    if [ -z "${CARGO_BUILD_JOBS:-}" ]; then unset CARGO_BUILD_JOBS; fi \
 && cargo build --release -p emerald-updater --bin emerald-updater \
 && cp target/release/emerald-updater /usr/local/bin/

# Docker 28, not newer: its CLI still speaks to the older Docker on many NAS
# systems (API 1.24 and up; the 29 series needs 1.44).
FROM docker:28-cli@sha256:625d9431a9f54c5a2bc90f24f0e1c3d55b1349fd857dd85035f98c2c9acbdd4d AS docker

FROM scratch
COPY --from=docker /usr/local/bin/docker /usr/local/libexec/docker/cli-plugins/docker-compose /usr/local/bin/
COPY --from=builder /usr/local/bin/emerald-updater /usr/local/bin/
# The key every release must be signed with. The pattern lets a tree without
# one build (that image keeps updates off and says so); the first file is there
# because a pattern alone may not match nothing.
COPY selfhost/docker-compose.updater.yml selfhost/release-signing.pu[b] /etc/emerald/
ENV PATH=/usr/local/bin
# docker and compose want a home for their settings; /tmp is a tmpfs.
ENV HOME=/tmp
ENTRYPOINT ["emerald-updater"]
CMD ["resident"]
