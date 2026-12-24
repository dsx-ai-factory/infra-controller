#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# The Vault TLS reload sidecar signals the Vault server only, never a vault CLI
# command that shares the pod's process namespace.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
reload_script="$(yq -er '.server.extraContainers[] | select(.name == "vault-cert-reload") | .command[2]' \
    "${SCRIPT_DIR}/../operators/values/vault.yaml")"

# PROCS is the process table, one "pid command line" per line; pgrep -f matches
# its pattern against the command lines as BusyBox pgrep does. The first sleep
# ends the loop.
stubs='pgrep() {
    [ "$1" = -f ] || { echo "unexpected pgrep $*" >&2; exit 2; }
    printf "%s\n" "${PROCS}" | while read -r pid cmd; do
        printf "%s\n" "${cmd}" | grep -Eq -- "$2" && echo "${pid}"
    done
    return 0
}
kill() { echo "kill $*"; }
date() { echo 1000; }
sleep() { exit 0; }'

check() { # $1 case, $2 process table, $3 the expected kill or empty
    local got
    got="$(PROCS="$2" /bin/sh -c "${stubs}
${reload_script}" | grep '^kill' || true)"
    [[ "${got}" == "$3" ]] || { echo "$1: got '${got}', want '$3'" >&2; exit 1; }
}

check "server, its entrypoint shell and CLI commands" "100 /bin/sh -ec /usr/local/bin/docker-entrypoint.sh vault server -config=/tmp/storageconfig.hcl
101 vault server -config=/tmp/storageconfig.hcl
102 vault operator init -format=json
103 vault status -format=json" "kill -s HUP 101"
check "CLI commands only" "102 vault operator init -format=json
103 vault operator unseal" ""

echo "Vault certificate reload sidecar tests passed"
