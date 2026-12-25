# syntax=docker/dockerfile:1
# The antenna TV demo in one container. Built and run by scripts/try-antenna.sh
# (which publishes it on 127.0.0.1 only); never deployed, never pushed.
# Base images are the ones the product's Dockerfiles pin.

FROM rust:1.100-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS bin
WORKDIR /build
COPY Cargo.toml Cargo.lock LICENSE ./
COPY crates ./crates
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=try-antenna-target,target=/build/target,sharing=locked \
    if [ -z "${CARGO_BUILD_JOBS:-}" ]; then unset CARGO_BUILD_JOBS; fi \
 && cargo build --release -p softtuner -p iptv -p gateway --bin softtuner --bin iptv --bin eex-gateway \
 && mkdir /out && cp target/release/softtuner target/release/iptv target/release/eex-gateway /out/

FROM node:26-slim@sha256:aa8fa825983c9ce8c794de92beb9c5402572e07fb0b4b80164856497894cc722 AS web
WORKDIR /spa
COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY index.html vite.config.ts tsconfig.json tsconfig.app.json tsconfig.node.json ./
COPY src ./src
COPY public ./public
RUN npx vite build

FROM node:26-slim@sha256:aa8fa825983c9ce8c794de92beb9c5402572e07fb0b4b80164856497894cc722
# The static ffmpeg, as in the gateway's image: it refuses to boot with one
# before 6. (The iptv image runs Debian's 5.1 instead.)
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates python3 fontconfig fonts-dejavu-core \
 && rm -rf /var/lib/apt/lists/*
COPY --from=mwader/static-ffmpeg:7.1@sha256:a8090df5f5608daef387e1b2e93b98aaacb4d92153ad904e7d715c725724fca4 /ffmpeg /ffprobe /usr/local/bin/
COPY --from=bin /out/ /usr/local/bin/
COPY --from=web /spa/dist /demo/web/dist
COPY scripts/try-antenna/ /demo/
COPY crates/softtuner/scripts/make-broadcasts.sh /demo/make-broadcasts.sh
RUN mkdir -p /data && chown node:node /data
USER node
VOLUME /data
ENTRYPOINT ["/demo/entrypoint.sh"]
