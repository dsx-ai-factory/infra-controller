#!/bin/bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

echo "BMC_IP $BMC_IP"
echo "BMC_USERNAME $BMC_USERNAME"
if [[ $BMC_IP != 192* ]]; then
    echo "Wrong BMC IP"
    exit 1
fi

# $0 names the per-test link. Its sibling file holds the port and timeout in seconds.
IFS=' ' read -r port read_timeout_seconds < "${0%/*}/release-settings" || exit 1
exec 3<>"/dev/tcp/127.0.0.1/$port" || exit 1
IFS= read -r -t "$read_timeout_seconds" <&3
release_status=$?
if (( release_status != 0 )); then
    echo "Release connection closed or timed out before a newline"
    exit "$release_status"
fi
cat /proc/self/stat
exit 0
