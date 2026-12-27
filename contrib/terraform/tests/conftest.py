# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Put the unified generator on sys.path for the Terraform backend tests."""

import os
import sys

_TOOLS_GENERATE = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), '..', '..', 'tools', 'generate',
)
sys.path.insert(0, os.path.abspath(_TOOLS_GENERATE))
