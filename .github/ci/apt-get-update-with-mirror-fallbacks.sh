#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

# Acquire::Retries only re-asks the same host, so the cloud regional
# mirror these runners point at returns 503 on every try while it is
# down. Walk independent origins instead, Canonical's own first and then
# two university mirrors. security.ubuntu.com is deliberately left
# alone, it is a separate origin and is not the one that fails.
# Let APT ignore commented entries, disabled stanzas, and inactive source files.
source_uris="$(sudo apt-get --print-uris update)"
if grep -qE "^'https?://[^/]+/ubuntu-ports/" <<< "${source_uris}"; then
  repo_path=ubuntu-ports
  fallbacks="https://ports.ubuntu.com/ubuntu-ports/
             https://mirrors.ocf.berkeley.edu/ubuntu-ports/
             https://mirrors.mit.edu/ubuntu-ports/"
else
  repo_path=ubuntu
  fallbacks="https://archive.ubuntu.com/ubuntu/
             https://mirrors.ocf.berkeley.edu/ubuntu/
             https://mirrors.mit.edu/ubuntu/"
fi

updated=0
if sudo apt-get -o APT::Update::Error-Mode=any update; then
  updated=1
else
  for base in ${fallbacks}; do
    echo "::warning::apt-get update failed, retrying against ${base}"
    # Match archive roots only, preserving third-party sources such as Microsoft's.
    sudo sed -i -E "s#https?://(([A-Za-z0-9._-]+\.)?(archive|ports)\.ubuntu\.com|mirrors\.ocf\.berkeley\.edu|mirrors\.mit\.edu)/${repo_path}/?([[:space:]]|$)#${base}\4#g" \
      /etc/apt/sources.list /etc/apt/sources.list.d/*.sources /etc/apt/sources.list.d/*.list 2>/dev/null || true
    source_uris="$(sudo apt-get --print-uris update)"
    if ! grep -qF "'${base}" <<< "${source_uris}"; then
      echo "::error::No Ubuntu APT source could be switched to ${base}"
      exit 1
    fi
    if sudo apt-get -o APT::Update::Error-Mode=any update; then
      updated=1
      break
    fi
  done
fi
[ "${updated}" = 1 ]
