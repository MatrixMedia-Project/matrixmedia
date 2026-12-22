# MatrixMedia -- Multi-stage Rust build
#
# Build:  docker build -f infra/docker/Dockerfile -t matrixmedia:local ../..
# Run:    docker run --rm -p 6167:6167 matrixmedia:local serve

# ---------------------------------------------------------------------------
# Stage 1: Build the Rust binary
# ---------------------------------------------------------------------------
FROM rust:1-slim-bookworm AS builder

RUN apt-get update && \
    apt-get install -y --no-install-recommends pkg-config libssl-dev && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Copy ONLY the inputs of the Rust build. With `COPY . .` this layer — and so the
# release compile after it — depended on every file in the context, and a PR that
# touched nothing but .github/workflows/ paid for a full rebuild (11–22 min on the
# shared buildkitd, against ~20 s cached). Dockerfile.fakestripe opens with the same
# COPYs, so the two images share these layers.
# mm-core/data/ is here because crates/mm-api include_str!s reserved_usernames.json.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY mm-core/data ./mm-core/data

# `s3` feature flag gates the aws-sdk-s3 dependency in mm-core.
# Without it MM_STORAGE_BACKEND=s3 errors at startup with
# "S3 storage backend requested but not compiled in". It is spelled
# `mm-server/s3` because cargo rejects a bare `--features` across several `-p`.
# Build only mm-server, mm-fleet-runner and mm-media-worker (the fleet runner and the ad
# media worker ship in this same image and run as their own compose services; the worker's
# image is this file's `media-worker` target, which adds ffmpeg on top of the runtime) to keep
# the image lean.
#
# Cache mounts live on the buildkitd's disk, never in the image:
#   - cargo registry + git: downloaded crates. cargo locks these itself, so the
#     default `shared` mode is safe and mm-core/mm-fakestripe can run side by side.
#   - target/: compiled dependencies survive between builds, so a Rust change
#     recompiles the workspace crates instead of every dependency.
# The target cache needs two guards, because cargo judges a workspace crate fresh by
# MTIME (sources older than the last build => reuse it), not by content:
#   1. `touch` every source, so a checkout whose files are older than the cached
#      artifacts (a run that started first but reached this step second) recompiles
#      instead of shipping the other run's binary;
#   2. `sharing=locked`, so no other build can write newer artifacts between our
#      touch and our cargo run.
# The ids are namespaced because the buildkitd is shared with other projects, and a
# mount without an id is keyed by its target path alone.
RUN --mount=type=cache,id=matrixmedia-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=matrixmedia-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=matrixmedia-target-mm-core,target=/build/target,sharing=locked \
    find crates mm-core -type f -exec touch {} + && \
    cargo build --release -p mm-server -p mm-fleet-runner -p mm-media-worker -p mm-caption-worker --features mm-server/s3 --locked && \
    cp target/release/mm-server /usr/local/bin/mm-server && \
    cp target/release/mm-fleet-runner /usr/local/bin/mm-fleet-runner && \
    cp target/release/mm-media-worker /usr/local/bin/mm-media-worker && \
    cp target/release/mm-caption-worker /usr/local/bin/mm-caption-worker

# ---------------------------------------------------------------------------
# Stage 2: Minimal runtime image (shared by the mm-core and media-worker targets)
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates curl && \
    rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/mm-server /usr/local/bin/matrixmedia
COPY --from=builder /usr/local/bin/mm-fleet-runner /usr/local/bin/mm-fleet-runner
COPY --from=builder /usr/local/bin/mm-media-worker /usr/local/bin/mm-media-worker

# The ids are pinned (they are what Debian bookworm-slim hands out today) because
# deploy/install.sh chowns the ad-media directories to 100:101 on the host. One source of truth.
RUN addgroup --system --gid 101 matrixmedia && \
    adduser --system --uid 100 --ingroup matrixmedia --no-create-home matrixmedia && \
    mkdir -p /data /etc/matrixmedia /var/lib/mm-fleet && \
    chown matrixmedia:matrixmedia /data /etc/matrixmedia /var/lib/mm-fleet

# The git commit this image is built from: /_mm/admin/v1/health reports it and the
# dashboard sidebar shows it. It is declared in this runtime stage, not the builder, so a
# new commit changes only this metadata layer and the cached compile is reused.
#   docker build --build-arg MM_BUILD_COMMIT="$(git rev-parse HEAD)" ...
ARG MM_BUILD_COMMIT=
ENV MM_BUILD_COMMIT=${MM_BUILD_COMMIT}

USER matrixmedia

VOLUME ["/data", "/etc/matrixmedia"]

EXPOSE 6167 6168 9090

ENTRYPOINT ["matrixmedia"]
CMD ["serve"]

# ---------------------------------------------------------------------------
# Stage 3: mm-media-worker (internal spec 2026-10-11 §5.2), the runtime plus ffmpeg.
# Same base, same `matrixmedia` user (uid 100, gid 101) and the same binaries as mm-core, so
# the Rust build is shared and never runs twice:
#   docker build -f infra/docker/Dockerfile --target media-worker \
#     --build-arg MM_BUILD_COMMIT="$(git rev-parse HEAD)" -t <registry>/matrixmedia-mm-media-worker:<tag> .
# ---------------------------------------------------------------------------
FROM runtime AS media-worker
USER root
RUN apt-get update && \
    apt-get install -y --no-install-recommends ffmpeg && \
    rm -rf /var/lib/apt/lists/*
USER matrixmedia
ENTRYPOINT ["mm-media-worker"]
CMD ["run"]

# ---------------------------------------------------------------------------
# whisper.cpp (caption STT engine, E1 CPU): built from a pinned tag so both
# amd64 and arm64 images carry a working binary (no prebuilt binaries ship
# for arm64). The small model is baked in; GPU large-v3 arrives in E2 with
# the transcode-GPU story.
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS whisper-builder
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates cmake g++ make git && \
    rm -rf /var/lib/apt/lists/*
RUN git clone --depth 1 --branch v1.9.5 https://github.com/ggerganov/whisper.cpp.git /whisper && \
    cmake -B /whisper/build -S /whisper -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF && \
    cmake --build /whisper/build -j --config Release --target whisper-cli whisper-server && \
    /whisper/build/bin/whisper-cli --help >/dev/null && \
    /whisper/build/bin/whisper-server --help >/dev/null

# ---------------------------------------------------------------------------
# caption-worker: runtime + ffmpeg + whisper.cpp + small model. Always on
# (no profile): captions are core, not ads.
# ---------------------------------------------------------------------------
FROM runtime AS caption-worker
USER root
RUN apt-get update && \
    apt-get install -y --no-install-recommends ffmpeg && \
    rm -rf /var/lib/apt/lists/*
COPY --from=whisper-builder /whisper/build/bin/whisper-cli /usr/local/bin/whisper-cli
# whisper-cli must run with zero missing shared libraries: the builder check
# above passes even for a shared-linked binary (the .so sits beside it), but
# the slim runtime only has what we copy. Static build makes this vacuous;
# the ldd guard fails the image build if that ever regresses.
RUN ! ldd /usr/local/bin/whisper-cli 2>/dev/null | grep -q 'not found'
# The address names one version of the file, and the build stops if the content is another.
ADD --checksum=sha256:ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-small-q5_1.bin /models/ggml-small.bin
RUN chmod 644 /models/ggml-small.bin
COPY --from=builder /usr/local/bin/mm-caption-worker /usr/local/bin/mm-caption-worker
# MM_CAPTION_WORK_DIR in the compose file. A new volume mounted here takes over the owner.
RUN install -d -o matrixmedia -g matrixmedia -m 0700 /work
USER matrixmedia
ENTRYPOINT ["mm-caption-worker"]

# ---------------------------------------------------------------------------
# live-engine: whisper-server sidecar for live captions (P2). The switch
# taps programme audio and POSTs WAV windows to this companion's
# /inference; base.en keeps CPU latency low for English-only live use
# (batch polish stays on the small model in caption-worker).
# ---------------------------------------------------------------------------
FROM runtime AS live-engine
# whisper-server links OpenMP (libgomp); the slim runtime does not ship it.
USER root
RUN apt-get update && apt-get install -y --no-install-recommends libgomp1 && rm -rf /var/lib/apt/lists
USER matrixmedia
COPY --from=whisper-builder /whisper/build/bin/whisper-server /usr/local/bin/whisper-server
# Same static-link reasoning as caption-worker: fail the build if the slim
# runtime cannot satisfy the binary.
RUN ! ldd /usr/local/bin/whisper-server 2>/dev/null | grep -q 'not found'
ADD --checksum=sha256:4baf70dd0d7c4247ba2b81fafd9c01005ac77c2f9ef064e00dcf195d0e2fdd2f https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.en-q5_1.bin /models/ggml-base.en.bin
# Remote ADDs land root-owned 600; the matrixmedia runtime must read the model.
USER root
RUN chmod 644 /models/ggml-base.en.bin
USER matrixmedia
EXPOSE 8179
ENTRYPOINT ["whisper-server"]
CMD ["-m", "/models/ggml-base.en.bin", "--host", "0.0.0.0", "--port", "8179"]

# ---------------------------------------------------------------------------
# mm-core: the runtime unchanged. It must stay the LAST stage, because a plain
# `docker build -f infra/docker/Dockerfile .` (no --target) builds the last stage.
# ---------------------------------------------------------------------------
FROM runtime AS mm-core
