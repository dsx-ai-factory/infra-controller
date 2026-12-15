# syntax=docker/dockerfile:1.7

# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# Build from the repository root, which is where the cargo workspace lives:
#
#   docker buildx build --platform linux/amd64,linux/arm64 \
#     -f crates/rest-api-site-manager/Dockerfile \
#     --build-arg VERSION=0.1.0 -t nico-rest-site-manager:latest .
#
# NOTE: Cross-compilation architecture
# The builder stage always runs NATIVE on the build host ($BUILDPLATFORM) and
# cross-compiles to the TARGETARCH's gnu triple. This avoids QEMU emulation,
# which SEGFAULTS while assembling aws-lc-sys's hand-written assembly code.
#
# Builder pinned by manifest-list digest so a rebuild cannot pick up different
# toolchain content without a source change; the tag documents the version and
# must match rust-toolchain.toml.
ARG BUILDER_BASE=rust:1.100.0-slim-bookworm@sha256:7c7d4eb4d05b7781187a327809466cfddf29753f6defdc3d19a0e291951b7a37
# One overridable runtime base consumed by every target architecture: a single
# manifest-list digest, so the per-arch base versions cannot drift.
ARG RUNTIME_BASE=gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f

FROM --platform=$BUILDPLATFORM ${BUILDER_BASE} AS builder

ARG TARGETARCH
# `.dockerignore` excludes `.git/`, so `carbide_version::build()` cannot fall
# back to git here: these two are the only version source the build has, and
# `/version` reports VERSION.
ARG VERSION=dev
ARG CI_COMMIT_SHORT_SHA
ENV VERSION=${VERSION}
ENV CI_COMMIT_SHORT_SHA=${CI_COMMIT_SHORT_SHA}

RUN apt-get update && apt-get install -y --no-install-recommends \
    git \
    pkg-config \
    protobuf-compiler \
    libprotobuf-dev \
    && case "$TARGETARCH" in \
         amd64) \
           if [ "$(uname -m)" != "x86_64" ]; then \
             apt-get install -y --no-install-recommends \
               gcc-x86-64-linux-gnu libc6-dev-amd64-cross; \
           else \
             apt-get install -y --no-install-recommends gcc libc6-dev; \
           fi ;; \
         arm64) \
           if [ "$(uname -m)" != "aarch64" ]; then \
             apt-get install -y --no-install-recommends \
               gcc-aarch64-linux-gnu libc6-dev-arm64-cross; \
           else \
             apt-get install -y --no-install-recommends gcc libc6-dev; \
           fi ;; \
         *) echo "unsupported TARGETARCH=$TARGETARCH" >&2; exit 1 ;; \
       esac \
    && rm -rf /var/lib/apt/lists/*

ENV CARGO_HOME=/cargo-home
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true
ENV CARGO_TARGET_DIR=/cargo-target
ENV RUST_BACKTRACE=1

WORKDIR /workspace
COPY . .

# Build the release binary, cross-compiling when builder and target differ.
RUN --mount=type=cache,id=nico-rest-site-manager-cargo-home-$TARGETARCH,target=/cargo-home,sharing=locked \
    --mount=type=cache,id=nico-rest-site-manager-cargo-target-$TARGETARCH,target=/cargo-target,sharing=locked \
    case "$TARGETARCH" in \
      amd64) \
        RUST_TARGET=x86_64-unknown-linux-gnu; \
        if [ "$(uname -m)" != "x86_64" ]; then \
          export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
                 CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc; \
        fi ;; \
      arm64) \
        RUST_TARGET=aarch64-unknown-linux-gnu; \
        if [ "$(uname -m)" != "aarch64" ]; then \
          export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
                 CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc; \
        fi ;; \
    esac && \
    rustup target add "$RUST_TARGET" && \
    cargo build -p nico-rest-site-manager --bin nico-rest-site-manager --locked --release \
      --target "$RUST_TARGET" && \
    mkdir -p /app && \
    cp "/cargo-target/$RUST_TARGET/release/nico-rest-site-manager" /app/nico-rest-site-manager

# Runtime image: distroless with glibc, nothing else. No CA bundle is needed --
# Cert Manager is verified against the bundle the chart mounts, and the
# Kubernetes API against the service account's.
FROM ${RUNTIME_BASE}

ARG VERSION=dev
ARG CI_COMMIT_SHORT_SHA
LABEL org.opencontainers.image.version="${VERSION}"
LABEL org.opencontainers.image.revision="${CI_COMMIT_SHORT_SHA}"
LABEL org.opencontainers.image.title="nico-rest-site-manager"
LABEL org.opencontainers.image.description="NICo REST Site Manager: Site lifecycle and bootstrap credentials"
LABEL org.opencontainers.image.vendor="NVIDIA"

# The path the CI workflow extracts the binary from for its per-arch artifact.
COPY --from=builder /app/nico-rest-site-manager /app/nico-rest-site-manager

# Numeric UID:GID — the chart sets runAsNonRoot and overrides this with 1000,
# and the kubelet rejects a named user under runAsNonRoot.
USER 65532:65532

EXPOSE 8100

ENTRYPOINT ["/app/nico-rest-site-manager"]
