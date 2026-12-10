#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

resolver="$PWD/.github/ci/resolve-kea-bases.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
git archive HEAD -- .dockerignore dev/docker | tar -x -C "$fixture"
cd "$fixture"
git init -q
git add .dockerignore dev/docker
git -c user.name=CI -c user.email=ci@example.invalid -c commit.gpgsign=false commit -qm fixture

export SOURCE_REGISTRY=registry.test/source TARGET_REGISTRY=registry.test/target
export TARGET_DOCKER_CONFIG="$fixture/target" SEPARATE_REGISTRY_AUTH=true
export KEA_VERSION=fixture TRUSTED_PUBLISH=true CAN_PUBLISH_BASES=true
export FORCE_REBUILD=false
export GITHUB_REF=refs/tags/v2.5.0-rc.1 PUSH_BEFORE='' GITHUB_OUTPUT="$fixture/outputs" PROMOTE_BASES="$fixture/promotions"
export FIXTURE_SCENARIO=hits
# The target contains only the amd64 compiler. The source has single-platform
# runtime manifests and compiler indexes with provenance entries.
docker() {
    local ref arch=amd64
    if [[ "$1" == --config ]]; then shift 2; fi
    if [[ "$4" == --raw ]]; then
        ref=$5
        if [[ "$FIXTURE_SCENARIO" == denied ]]; then echo '403 Forbidden' >&2; return 1; fi
        if [[ "$FIXTURE_SCENARIO" == miss || ( "$ref" == */target/* && "$ref" != */build-container-x86_64:* ) ]]; then
            echo 'manifest unknown' >&2
            return 1
        fi
        [[ "$ref" != *aarch64:* ]] || arch=arm64
        if [[ "$ref" == */build-container-* ]]; then
            printf '{"manifests":[{"digest":"sha256:%064d","platform":{"os":"linux","architecture":"%s"}},{"platform":{"os":"unknown","architecture":"unknown"}}]}' 1 "$arch"
        else
            printf '{"schemaVersion":2}'
        fi
    else
        ref=$4
        [[ "$ref" != *aarch64@* ]] || arch=arm64
        [[ "$FIXTURE_SCENARIO" != wrong_arch ]] || arch=s390x
        printf '{"os":"linux","architecture":"%s"}' "$arch"
    fi
}
export -f docker

run_resolver() {
    : > "$GITHUB_OUTPUT"
    bash "$resolver" > "$fixture/log" 2>&1
}
must_fail() {
    if run_resolver; then echo "unexpected resolver success: $*" >&2; exit 1; fi
}

run_resolver
grep -q "^build_container_x86_64_ref=$TARGET_REGISTRY/build-container-x86_64@sha256:" "$GITHUB_OUTPUT"
grep -q "^runtime_container_x86_64_ref=$SOURCE_REGISTRY/runtime-container-x86_64@sha256:" "$GITHUB_OUTPUT"
[[ $(wc -l < "$PROMOTE_BASES") -eq 1 ]]
grep -q "^build-container-x86_64 $TARGET_REGISTRY/" "$PROMOTE_BASES"
TARGET_REGISTRY=$SOURCE_REGISTRY run_resolver
[[ $(wc -l < "$PROMOTE_BASES") -eq 4 ]]

FORCE_REBUILD=true FIXTURE_SCENARIO=wrong_arch run_resolver
[[ $(grep -c '_tag=' "$GITHUB_OUTPUT") -eq 4 && ! -s "$PROMOTE_BASES" ]]
if grep -q '_ref=' "$GITHUB_OUTPUT"; then exit 1; fi

GITHUB_REF=refs/heads/main PUSH_BEFORE=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa must_fail "unknown push baseline"
GITHUB_REF=refs/heads/main PUSH_BEFORE=0000000000000000000000000000000000000000 TARGET_REGISTRY=$SOURCE_REGISTRY run_resolver
[[ $(wc -l < "$PROMOTE_BASES") -eq 4 ]]

TARGET_REGISTRY=$SOURCE_REGISTRY run_resolver
grep '_tag=' "$GITHUB_OUTPUT" > "$fixture/original-tags"
before=$(git rev-parse HEAD)
echo '# changed runtime input' >> dev/docker/fluentbit.list
git add dev/docker/fluentbit.list
git -c user.name=CI -c user.email=ci@example.invalid -c commit.gpgsign=false commit -qm 'change runtime recipe'
GITHUB_REF=refs/heads/main PUSH_BEFORE=$before TARGET_REGISTRY=$SOURCE_REGISTRY run_resolver
[[ $(wc -l < "$PROMOTE_BASES") -eq 2 ]]
for arch in x86_64 aarch64; do
    for kind in build runtime; do
        key="${kind}_container_${arch}_tag="
        old=$(grep "^${key}" "$fixture/original-tags")
        new=$(grep "^${key}" "$GITHUB_OUTPUT")
        if [[ "$kind" == build ]]; then [[ "$old" == "$new" ]]; else [[ "$old" != "$new" ]]; fi
    done
done

FIXTURE_SCENARIO=wrong_arch must_fail "wrong platform"
FIXTURE_SCENARIO=denied must_fail "registry authorization"
grep -q '403 Forbidden' "$fixture/log"
FIXTURE_SCENARIO=miss run_resolver
[[ $(grep -c '^Build ' "$fixture/log") -eq 4 ]]
TRUSTED_PUBLISH=false CAN_PUBLISH_BASES=false GITHUB_REF=refs/heads/pull-request/123 FIXTURE_SCENARIO=miss must_fail "unpublished input"
grep -q 'No matching base' "$fixture/log"

git rm -q dev/docker/fluentbit.key
git -c user.name=CI -c user.email=ci@example.invalid -c commit.gpgsign=false commit -qm 'remove a declared input'
must_fail "missing tracked input"
grep -q 'dev/docker/fluentbit.key' "$fixture/log"
