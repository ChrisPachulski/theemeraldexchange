# Encoder-bench image: the CI-built transcoder image plus what the bench needs
# and production does not: python3, a VMAF-capable ffmpeg (scoring only) and
# scripts/encoder-bench. See scripts/encoder-bench/README.md.
#
# Built FROM the transcoder image of the same commit, so the `transcoder`
# binary (print-args), Debian's ffmpeg and the Intel VAAPI stack are exactly
# what the service runs. Encodes use that ffmpeg; the static ffmpeg below is
# only the scorer, because Debian's ffmpeg has no libvmaf and a static ffmpeg
# cannot open the iGPU.
#
# Nothing here compiles: it is an apt install and two COPYs. CI builds and
# pushes it; the NAS only ever pulls it. Build context = THIS directory (the
# root .dockerignore drops scripts/ from a repo-root context).
#
#   docker build --build-arg TRANSCODER_IMAGE=<transcoder image> \
#     -t encoder-bench scripts/encoder-bench

ARG TRANSCODER_IMAGE=theemeraldexchange-transcoder:latest

# Same pinned static ffmpeg the gateway image ships (root Dockerfile).
FROM mwader/static-ffmpeg:7.1@sha256:a8090df5f5608daef387e1b2e93b98aaacb4d92153ad904e7d715c725724fca4 AS vmaf

FROM ${TRANSCODER_IMAGE}

USER root
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3 \
 && rm -rf /var/lib/apt/lists/*

COPY --from=vmaf /ffmpeg /opt/encoder-bench/bin/ffmpeg-vmaf
# Fail the build, not the evening window, if the pinned build ever loses libvmaf.
RUN /opt/encoder-bench/bin/ffmpeg-vmaf -hide_banner -filters | grep -q ' libvmaf '

COPY bench.py arms.json /opt/encoder-bench/
COPY encbench /opt/encoder-bench/encbench

ENV ENCODER_BENCH_FFMPEG_VMAF=/opt/encoder-bench/bin/ffmpeg-vmaf
# The service's own /health (loopback; run with --network host). The bench
# yields while it reports an active session.
ENV ENCODER_BENCH_HEALTH_URL=http://127.0.0.1:8003/health
ENV PYTHONDONTWRITEBYTECODE=1

USER transcoder
# The base image's HEALTHCHECK probes the service, which does not run here.
HEALTHCHECK NONE
ENTRYPOINT ["python3", "/opt/encoder-bench/bench.py"]
CMD ["--help"]
