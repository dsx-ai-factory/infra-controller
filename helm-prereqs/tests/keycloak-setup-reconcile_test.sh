#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Run the real keycloak/setup.sh without a cluster. Every kubectl call succeeds except
# the client scope reconciliation, whose exit status the case chooses.
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

kubectl() {
    local arg stdin=0 seen=0 args=()
    case "$1" in
        exec)
            [[ "$*" == *reconcile-client-scopes* ]] || return 0
            # Keep the arguments after the script's name; the one before it is the script.
            for arg in "$@"; do
                if (( seen == 1 )); then
                    args+=("${arg}")
                elif [[ "${arg}" == -i ]]; then
                    stdin=1
                elif [[ "${arg}" == reconcile-client-scopes ]]; then
                    seen=1
                fi
            done
            printf '%s\n' "${args[*]}" > "${WORK}/reconcile.args"
            if (( stdin == 1 )); then
                cat > "${WORK}/reconcile.stdin"
            fi
            return "${TEST_RECONCILE_STATUS}"
            ;;
        apply)
            [[ "${*: -1}" != - ]] || cat > /dev/null
            ;;
        create)
            [[ "$*" != *--dry-run=client* ]] || echo 'kind: Secret'
            ;;
    esac
}
envsubst() { cat; }
export -f kubectl envsubst
export WORK

# run_setup [VAR=value...] records setup.sh's exit status in STATUS and its output in OUTPUT.
run_setup() {
    rm -f "${WORK}/reconcile.args" "${WORK}/reconcile.stdin"
    STATUS=0
    OUTPUT="$(env "$@" bash "${SCRIPT_DIR}/../keycloak/setup.sh" 2>&1 < /dev/null)" || STATUS=$?
}

fail() {
    printf '%s: %s\n%s\n' "${CASE}" "$1" "${OUTPUT}" >&2
    exit 1
}

CASE='reconciliation succeeds'
run_setup TEST_RECONCILE_STATUS=0
[[ "${STATUS}" -eq 0 ]] || fail "expected exit status 0, got ${STATUS}"
[[ "${OUTPUT}" == *'Keycloak ready'* ]] || fail 'expected the ready message'
[[ "$(<"${WORK}/reconcile.args")" == 'nico nico-rest' ]] || fail 'unexpected reconcile arguments'
[[ ! -e "${WORK}/reconcile.stdin" ]] || fail 'reconcile got stdin without a password file'

CASE='reconciliation fails'
run_setup TEST_RECONCILE_STATUS=17
[[ "${STATUS}" -eq 17 ]] || fail "expected exit status 17, got ${STATUS}"
[[ "${OUTPUT}" == *'client scope reconciliation in realm nico failed'* ]] || fail 'expected the error message'
[[ "${OUTPUT}" != *'Keycloak ready'* ]] || fail 'reported ready after a failed reconciliation'

CASE='current admin credentials'
printf 'rotated-synthetic\n' > "${WORK}/password"
run_setup TEST_RECONCILE_STATUS=0 KEYCLOAK_ADMIN_USERNAME=ops KEYCLOAK_ADMIN_PASSWORD_FILE="${WORK}/password"
[[ "${STATUS}" -eq 0 ]] || fail "expected exit status 0, got ${STATUS}"
[[ "$(<"${WORK}/reconcile.args")" == 'nico nico-rest --admin-user ops --password-stdin' ]] \
    || fail 'unexpected reconcile arguments'
[[ "$(<"${WORK}/reconcile.stdin")" == 'rotated-synthetic' ]] || fail 'the password did not reach stdin'

CASE='password file is missing'
run_setup TEST_RECONCILE_STATUS=0 KEYCLOAK_ADMIN_PASSWORD_FILE="${WORK}/missing"
[[ "${STATUS}" -ne 0 ]] || fail 'expected a nonzero exit status'
[[ "${OUTPUT}" == *'cannot read KEYCLOAK_ADMIN_PASSWORD_FILE'* ]] || fail 'expected the error message'
[[ ! -e "${WORK}/reconcile.args" ]] || fail 'reconciled with other credentials'

echo "keycloak setup reconcile tests passed"
