# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
# http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Runtime image for forge-dpu-agent on arm64 DPUs.
#
# The binary is cross-compiled externally using the
# build-artifacts-container-cross-aarch64 image and copied into this
# minimal runtime container.

ARG DEBIAN_IMAGE=debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
# 'dev' provides a busybox shell.
ARG RUNTIME_IMAGE=nvcr.io/nvidia/distroless/cc:v3.4.1-dev@sha256:2c1431fda5f8352450aae91e701c74aa4246e0d58dd913336b7578a7d222973b

# NVIDIA Distroless Container

# Stage 1

FROM --platform=linux/arm64 ${DEBIAN_IMAGE} AS builder

# Get libraries and install MFT (provides flint for DPU firmware enumeration)
RUN apt-get update && apt-get install -y \
     libudev1 \
     bash

# Working flint extraction
COPY mft-4.35.0-159-aarch64-deb/DEBS/mft_4.35.0-159_arm64.deb /tmp/mstflint.deb
RUN mkdir -p /extract && dpkg-deb -x /tmp/mstflint.deb /extract
RUN mkdir -p /deps && \
    # Locate the binary (usually in /usr/bin/ inside the extraction folder)
    BINARY_PATH=$(find /extract -name flint -o -name mstflint | head -n 1) && \
    # Use ldd to find dependencies, but point it to the libraries in the extraction folder if needed
    ldd $BINARY_PATH | grep "=> /" | awk '{print $3}' | xargs -I '{}' cp -v '{}' /deps/

# Setup directory to collect all shared libraries
RUN mkdir -p /deps && \
    cp $(ldd /bin/bash | grep "=> /" | awk '{print $3}') /deps/

# Stage 2
FROM --platform=linux/arm64 ${RUNTIME_IMAGE}

# Copy bash binary, libraries, and mft from builder
COPY --from=builder /lib/aarch64-linux-gnu/libudev.so.1 /lib/aarch64-linux-gnu/libudev.so.1
# The DPF LLDP sidecar mounts the host's /lib over the image's /lib so it can
# run the host lldpcli. Keep libudev in a path that mount cannot hide; deployments
# can opt in to this path when the host does not provide libudev in /lib.
COPY --from=builder /lib/aarch64-linux-gnu/libudev.so.1 /usr/lib/forge-runtime/libudev.so.1
COPY --from=builder --chmod=755 /bin/bash /bin/bash
COPY --from=builder --chmod=755 /extract/usr/bin/ /usr/bin/
COPY --from=builder /deps/* /lib/

# Copy forge-dpu-agent and set entry point
COPY --chmod=755 target/aarch64-unknown-linux-gnu/release/forge-dpu-agent /usr/bin/forge-dpu-agent
COPY --chmod=755 target/aarch64-unknown-linux-gnu/release/nico-service-vpc-ipam /usr/bin/nico-service-vpc-ipam

ENTRYPOINT ["/usr/bin/forge-dpu-agent"]
