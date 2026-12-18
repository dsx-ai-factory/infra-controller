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

# Runtime image for forge-dhcp-server on arm64 DPUs.
#
# The binary is cross-compiled externally using the
# build-artifacts-container-cross-aarch64 image and copied into this
# minimal runtime container.

# 'dev' provides a busybox shell.
ARG RUNTIME_IMAGE=nvcr.io/nvidia/distroless/cc:v3.4.1-dev@sha256:2c1431fda5f8352450aae91e701c74aa4246e0d58dd913336b7578a7d222973b

# NVIDIA Distroless Container
FROM --platform=linux/arm64 ${RUNTIME_IMAGE}

COPY --chmod=755 target/aarch64-unknown-linux-gnu/release/forge-dhcp-server /var/support/forge-dhcp/bin/forge-dhcp-server

ENTRYPOINT ["/var/support/forge-dhcp/bin/forge-dhcp-server"]
