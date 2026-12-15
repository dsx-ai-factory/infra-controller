#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

# Docker has one login per host. Only switch to the target account when this
# build actually reads a target image. Keep any source images needed by the
# same solve in local OCI contexts before replacing the source login.
namespace=${IMAGE_NAME%/*}
host=${IMAGE_NAME%%/*}
source_args=()
target_login=$DIRECT_PUSH
bases=$(jq -r 'to_entries[] | select(.key | startswith("CONTAINER_")) | [.key,.value] | @tsv' <<< "$BUILD_ARGS")
while IFS=$'\t' read -r key ref; do
    [[ "${ref%%/*}" == "$host" ]] || continue
    if [[ "${ref%/*}" == "$namespace" ]]; then
        target_login=true
    else
        source_args+=("$key")
    fi
done <<< "$bases"
echo "target_login=$target_login" >> "$GITHUB_OUTPUT"

if [[ "$target_login" != true || ${#source_args[@]} == 0 ]]; then exit 0; fi
contexts=$(mktemp -d "$RUNNER_TEMP/mirror-base-contexts.XXXXXXXX")
echo "directory=$contexts" >> "$GITHUB_OUTPUT"
for i in "${!source_args[@]}"; do
    key=${source_args[i]}
    ref=$(jq -r --arg key "$key" '.[$key]' <<< "$BUILD_ARGS")
    context="mirror-base-$i"
    layout="$contexts/$context"
    printf '%s %s\n' "$ref" "$layout" >> "$contexts/sources"
    printf '%s=oci-layout://%s:base\n' "$context" "$layout" >> "$contexts/list"
    BUILD_ARGS=$(jq -c --arg key "$key" --arg context "$context" '.[$key]=$context' <<< "$BUILD_ARGS")
done
{
    echo "build_args=$BUILD_ARGS"
    echo 'contexts<<EOF_CONTEXTS'
    cat "$contexts/list"
    echo 'EOF_CONTEXTS'
} >> "$GITHUB_OUTPUT"
