# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Shared mkosi staging for the lab's Scout and disk imager."""

import hashlib
import shutil
from pathlib import Path


def stage_base(repo, work):
    pxe = repo / 'pxe'
    shutil.copy2(pxe / 'mkosi.conf', work / 'mkosi.conf')
    shutil.copytree(pxe / 'mkosi.extra', work / 'mkosi.extra', symlinks=True)


def vm_config(config, extra_packages=()):
    # Keep the existing userspace and boot format, but use Ubuntu's 4 KiB
    # virtual kernel in both stages. vfkit does not expose 64 KiB page support.
    lines = config.splitlines()
    kernel_prefixes = ("linux-image-", "linux-nvidia-")
    if config.count("Packages=") != 1 or not any(
        line.strip().startswith(kernel_prefixes) for line in lines
    ):
        raise ValueError("VM profile no longer declares its kernel packages")
    prefixes = kernel_prefixes + (
        "linux-headers-",
        "linux-modules-",
        "linux-firmware",
    )
    config = (
        "\n".join(line for line in lines if not line.strip().startswith(prefixes))
        + "\n"
    )
    packages = "\n     ".join(("linux-image-virtual", *extra_packages))
    return config.replace("Packages=", f"Packages=\n     {packages}", 1)


def stage_profile(repo, work, profile, ipv6_boot):
    destination = work / 'mkosi.profiles' / profile
    shutil.copytree(repo / 'pxe/mkosi.profiles' / profile, destination, symlinks=True)
    if profile in ('scout-loader-aarch64', 'qcow-imager-aarch64'):
        hooks = destination / 'mkosi.postinst.d'
        hooks.mkdir(exist_ok=True)
        hook = hooks / 'unwrap-arm64-kernel'
        shutil.copy2(Path(__file__).with_name('unwrap-arm64-kernel.sh'), hook)
        hook.chmod(0o755)
    extra = destination / 'mkosi.extra'
    # IPv6 boot uses DHCP DNS; the default profile needs .local routing.
    if not ipv6_boot:
        resolved = extra / 'etc/systemd/resolved.conf.d'
        resolved.mkdir(parents=True, exist_ok=True)
        (resolved / '90-nico-lab.conf').write_text('[Resolve]\nDNS=10.96.0.10\nDomains=~cluster.local\n')
    return destination


def sha256(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()
