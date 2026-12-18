#!/bin/sh
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
set -eu

# Ubuntu can ship its generic ARM64 kernel inside an EFI wrapper. mkosi needs
# the .linux payload to build a bootable UKI with the lab initrd and cmdline.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for kernel in "$BUILDROOT"/usr/lib/modules/*/vmlinuz; do
    ukify inspect "$kernel" --section ".linux:binary@$tmp/linux"
    if [ -e "$tmp/linux" ]; then
        test -s "$tmp/linux"
        chmod --reference="$kernel" "$tmp/linux"
        mv -f "$tmp/linux" "$kernel"
    fi
done
