#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
bootstrap="$(dirname "$0")/kea-bootstrap-digests"
: > "$PROMOTE_BASES"
build_args=$(jq -cn --arg version "$KEA_VERSION" '{KEA_VERSION:$version}')
echo "build_args=$build_args" >> "$GITHUB_OUTPUT"

# Hash the original manifest bytes to preserve any provenance attached to the
# index. Select the platform from those same bytes before inspecting its config.
resolve_manifest() {
    local repository=$1 selector=$2 digest child
    shift 2
    ref=""
    if ! docker "$@" buildx imagetools inspect --raw "$repository$selector" > "$scratch/manifest" 2>"$scratch/error"; then
        if grep -Eiq 'manifest unknown|name unknown|: not found$' "$scratch/error"; then
            return 0
        fi
        cat "$scratch/error" >&2
        return 1
    fi
    digest=$(sha256sum < "$scratch/manifest")
    ref="$repository@sha256:${digest%% *}"
    child=$(jq -er --arg arch "$platform" --arg digest "${ref##*@}" '
        if .manifests then
            [.manifests[] | select(.platform.os == "linux" and .platform.architecture == $arch)]
            | if length == 1 then .[0].digest else error("expected one matching platform") end
        else $digest end' "$scratch/manifest")
    [[ "$child" =~ ^sha256:[0-9a-f]{64}$ ]]
    docker "$@" buildx imagetools inspect "${ref%@*}@$child" --format '{{json .Image}}' |
        jq -e --arg arch "$platform" '.os == "linux" and .architecture == $arch' >/dev/null
}

for arch in x86_64 aarch64; do
    case "$arch" in
        x86_64) platform=amd64 ;;
        aarch64) platform=arm64 ;;
    esac
    for kind in build runtime; do
        name="$kind-container-$arch"
        output=${name//-/_}
        ignore="dev/docker/Dockerfile.$name.dockerignore"
        [[ -f "$ignore" ]] || ignore=.dockerignore
        inputs=("$ignore" "dev/docker/Dockerfile.$name"
                dev/docker/kea.version dev/docker/setup-kea-repository.sh dev/docker/isc-kea-3-0.asc)
        if [[ "$kind" == runtime ]]; then
            inputs+=(dev/docker/configure-kea-runtime.sh dev/docker/fluentbit.key dev/docker/fluentbit.list)
        fi
        # Include the actual build args passed to Buildx, the target platform,
        # and the tracked recipe (the Dockerfile contains the parent digest).
        hash=$({
            printf '%s\0' "linux/$platform" "$build_args"
            git ls-tree -z HEAD -- "${inputs[@]}"
        } | sha256sum)
        hash=${hash%% *}
        tag="inputs-$hash"
        # A forced rebuild must refresh the recipe tag even on a cache hit.
        if [[ "$TRUSTED_PUBLISH" == true ]]; then
            echo "${output}_tag=$TARGET_REGISTRY/$name:$tag" >> "$GITHUB_OUTPUT"
        fi
        image="$SOURCE_REGISTRY/$name"
        ref=""
        if [[ "$TRUSTED_PUBLISH" == true && "$TARGET_REGISTRY" != "$SOURCE_REGISTRY" ]]; then
            resolve_manifest "$TARGET_REGISTRY/$name" ":$tag" --config "$TARGET_DOCKER_CONFIG"
            if [[ -n "$ref" ]]; then echo 'target_cache_hit=true' >> "$GITHUB_OUTPUT"; fi
        fi
        if [[ -z "$ref" ]]; then resolve_manifest "$image" ":$tag"; fi
        if [[ -z "$ref" ]]; then
            seed=$(awk -v name="$name" -v hash="$hash" '$1 == name && $2 == hash {print $3}' "$bootstrap")
            if [[ -n "$seed" ]]; then resolve_manifest "$image" "@$seed"; fi
        fi
        if [[ -z "$ref" ]]; then
            if [[ "$CAN_PUBLISH_BASES" != true ]]; then
                echo "::error::No matching base for $image:$tag in the configured source. Publish it from a trusted build."
                exit 1
            fi
            echo "Build $name for $tag"
        else
            echo "Reuse $ref for $tag"
            echo "${output}_ref=$ref" >> "$GITHUB_OUTPUT"
            # Reverts can hit an older recipe. Keep main's public aliases in
            # step with the checkout using the existing manifest.
            if [[ "$GITHUB_REF" == refs/heads/main && -n "$PUSH_BEFORE" ]] &&
                ! git diff --quiet "$PUSH_BEFORE" HEAD -- "${inputs[@]}" "dev/docker/Dockerfile.$name.dockerignore" .github/ci/resolve-kea-bases.sh; then
                echo "promote=true" >> "$GITHUB_OUTPUT"
                printf '%s %s %s\n' "$name" "$ref" "$tag" >> "$PROMOTE_BASES"
            fi
        fi
    done
done
