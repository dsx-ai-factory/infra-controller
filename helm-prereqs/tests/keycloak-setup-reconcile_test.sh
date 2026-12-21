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
    printf '%s\n' "$1" >> "${WORK}/kubectl.calls"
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

# run_setup [VAR=value...] runs SETUP and records its exit status in STATUS and its
# output in OUTPUT.
SETUP="${SCRIPT_DIR}/../keycloak/setup.sh"
run_setup() {
    rm -f "${WORK}/reconcile.args" "${WORK}/reconcile.stdin" "${WORK}/kubectl.calls"
    STATUS=0
    OUTPUT="$(env "$@" bash "${SETUP}" 2>&1 < /dev/null)" || STATUS=$?
}

# Nothing may reach the cluster when setup.sh stops on a local file it cannot read: the
# Deployment apply is what starts the one-way database migration.
expect_no_kubectl_call() {
    [[ ! -e "${WORK}/kubectl.calls" ]] || fail "called kubectl: $(tr '\n' ' ' < "${WORK}/kubectl.calls")"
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
expect_no_kubectl_call

CASE='realm and client from the environment'
run_setup TEST_RECONCILE_STATUS=0 KEYCLOAK_REALM=acme KEYCLOAK_REST_CLIENT_ID=acme-rest
[[ "${STATUS}" -eq 0 ]] || fail "expected exit status 0, got ${STATUS}"
[[ "$(<"${WORK}/reconcile.args")" == 'acme acme-rest' ]] || fail 'unexpected reconcile arguments'

# helm-prereqs/setup.sh picks the realm and the client with _set_keycloak_scope_target
# from preflight.sh, then runs keycloak/setup.sh. Run the two the same way against a
# nico-rest-api values file.
target_fns="$(sed -n \
    -e '/^_yaml_toplevel_value()/,/^}/p' \
    -e '/^_keycloak_ns()/,/^}/p' \
    -e '/^_set_keycloak_scope_target()/,/^}/p' "${SCRIPT_DIR}/../preflight.sh")"
CASE='scope target from the values file'
[[ "${target_fns}" == *'_set_keycloak_scope_target()'* ]] \
    || fail 'could not extract _set_keycloak_scope_target from preflight.sh'
printf 'keycloak:\n  namespace: nico-rest\n' > "${WORK}/values.yaml"
printf 'set -euo pipefail\n_SITE_VALUES_CFG=%q\n%s\n_set_keycloak_scope_target %q\nbash %q\n' \
    "${WORK}/values.yaml" "${target_fns}" "${WORK}/nico-rest.yaml" "${SETUP}" > "${WORK}/installer.sh"

# run_installer BASE_URL REALM CLIENT_ID [VAR=value...] writes the values file, then
# runs the installer steps with a stale KEYCLOAK_REALM in the environment.
run_installer() {
    printf 'nico-rest-api:\n  config:\n    keycloak:\n      enabled: true\n      baseURL: "%s"\n      realm: "%s"\n      clientID: "%s"\n' \
        "$1" "$2" "$3" > "${WORK}/nico-rest.yaml"
    shift 3
    rm -f "${WORK}/reconcile.args"
    STATUS=0
    OUTPUT="$(env TEST_RECONCILE_STATUS=0 KEYCLOAK_REALM=stale "$@" bash "${WORK}/installer.sh" 2>&1 < /dev/null)" || STATUS=$?
    [[ "${STATUS}" -eq 0 ]] || fail "expected exit status 0, got ${STATUS}"
}

CASE='nico-rest-api uses the bundled Keycloak'
run_installer 'http://keycloak.nico-rest:8082' acme acme-rest
[[ "$(<"${WORK}/reconcile.args")" == 'acme acme-rest' ]] || fail 'unexpected reconcile arguments'

CASE='bundled Keycloak by its full Service name, with a port and a path'
run_installer 'http://keycloak.nico-rest.svc.cluster.local:8082/' acme acme-rest
[[ "$(<"${WORK}/reconcile.args")" == 'acme acme-rest' ]] || fail 'unexpected reconcile arguments'

CASE='bundled Keycloak in another namespace'
run_installer 'http://keycloak.auth:8082' acme acme-rest KEYCLOAK_NS=auth
[[ "$(<"${WORK}/reconcile.args")" == 'acme acme-rest' ]] || fail 'unexpected reconcile arguments'

CASE='values file without a base URL'
run_installer '' acme acme-rest
[[ "$(<"${WORK}/reconcile.args")" == 'acme acme-rest' ]] || fail 'unexpected reconcile arguments'

# The realm in the values file is in the other Keycloak, so the bundled one keeps the
# realm it imports. Looking for the configured realm there would fail the install.
CASE='nico-rest-api uses another Keycloak'
run_installer 'https://keycloak.mysite.example.com' your-realm nico-api
[[ "$(<"${WORK}/reconcile.args")" == 'nico nico-rest' ]] || fail 'unexpected reconcile arguments'
[[ "${OUTPUT}" == *'https://keycloak.mysite.example.com, which this'* ]] || fail 'expected the note'

# A copy of keycloak/ without the script that runs in the pod.
CASE='reconcile script is missing'
mkdir "${WORK}/keycloak"
cp "${SCRIPT_DIR}/../keycloak/setup.sh" "${SCRIPT_DIR}"/../keycloak/*.yaml "${WORK}/keycloak/"
SETUP="${WORK}/keycloak/setup.sh"
run_setup TEST_RECONCILE_STATUS=0
[[ "${STATUS}" -ne 0 ]] || fail 'expected a nonzero exit status'
[[ "${OUTPUT}" == *'reconcile-client-scopes.sh, or the file is empty'* ]] || fail 'expected the error message'
[[ "${OUTPUT}" != *'Keycloak ready'* ]] || fail 'reported ready without running the script'
expect_no_kubectl_call

CASE='reconcile script is empty'
: > "${WORK}/keycloak/reconcile-client-scopes.sh"
run_setup TEST_RECONCILE_STATUS=0
[[ "${STATUS}" -ne 0 ]] || fail 'expected a nonzero exit status'
expect_no_kubectl_call

echo "keycloak setup reconcile tests passed"
