#!/usr/bin/env sh
#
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
#

# Enable GPU persistence mode before DCGM diagnostic
# This prevents "Persistence Mode" failures when nvidia-persistenced is not running
for uuid in $(timeout 30 nvidia-smi --query-gpu=uuid --format=csv,noheader 2>/dev/null); do
    timeout 30 nvidia-smi -i "$uuid" -pm 1 >/dev/null 2>&1 || true
done

# Run nvidia-smi to initialize GPUs
nvidia-smi
