#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT="${SCRIPT_DIR}/../keycloak/reconcile-client-scopes.sh"

# Exercise the real script against a kcadm.sh stand-in that keeps each client's default
# and optional scope lists in files. Like Keycloak, it ignores an assignment of a scope
# the client already holds in either list.
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

cat > "${WORK}/kcadm.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
# Read stdin to its end, as a kcadm that prompts would. The script must not leave the
# listing it is iterating there.
cat > /dev/null
printf '%s %s\n' "$1" "$2" >> "${STATE}/calls"
case "$1 $2" in
    'config credentials')
        # Record who logged in, so the cases can tell which credentials the script used.
        printf '%s\n' "${KC_CLI_PASSWORD:-}" > "${STATE}/login.password"
        while (( $# > 1 )); do
            [[ "$1" != --user ]] || printf '%s\n' "$2" > "${STATE}/login.user"
            shift
        done
        ;;
    'get client-scopes') cat "${STATE}/scopes" ;;
    'get clients')
        cat "${STATE}/clients"
        # A listing that prints its entries and then fails.
        [[ "${TEST_FAIL:-}" != listing ]] || exit 1
        ;;
    get\ clients/*-client-scopes)
        IFS=/ read -r _ client list <<< "$2"
        cat "${STATE}/${client}.${list%-client-scopes}" 2>/dev/null || true
        ;;
    update\ clients/*)
        [[ "${TEST_FAIL:-}" != update ]] || exit 1
        [[ "${TEST_FAIL:-}" != ignored-update ]] || exit 0
        IFS=/ read -r _ client list scope <<< "$2"
        if ! grep -qxF -- "${scope}" "${STATE}/${client}.default" "${STATE}/${client}.optional" 2>/dev/null; then
            echo "${scope}" >> "${STATE}/${client}.${list%-client-scopes}"
        fi
        ;;
    delete\ clients/*)
        IFS=/ read -r _ client list scope <<< "$2"
        grep -vxF -- "${scope}" "${STATE}/${client}.${list%-client-scopes}" > "${STATE}/tmp" || true
        mv "${STATE}/tmp" "${STATE}/${client}.${list%-client-scopes}"
        ;;
    *) printf 'unexpected kcadm call: %s\n' "$*" >&2; exit 99 ;;
esac
STUB
chmod +x "${WORK}/kcadm.sh"

# new_realm <client>... creates a realm whose clients hold no scope of interest. A client
# is "<uuid>,<serviceAccountsEnabled>,<clientId>".
new_realm() {
    export STATE="${WORK}/state"
    rm -rf "${STATE}"
    mkdir -p "${STATE}"
    printf 'sa-id,service_account\nadmin-id,kc-admin-api\nother-id,profile\n' > "${STATE}/scopes"
    printf '%s\n' "$@" > "${STATE}/clients"
}

# reconcile [TEST_FAIL value [script argument...]] runs the script the way setup.sh does,
# with STDIN as its stdin, and records its exit status in STATUS and its output in OUTPUT.
STDIN=/dev/null
reconcile() {
    local test_fail="${1:-}"
    shift || true
    : > "${STATE}/calls"
    STATUS=0
    OUTPUT="$(TEST_FAIL="${test_fail}" KCADM="${WORK}/kcadm.sh" \
        KC_BOOTSTRAP_ADMIN_USERNAME=admin KC_BOOTSTRAP_ADMIN_PASSWORD=synthetic \
        bash -c "$(<"${SCRIPT}")" reconcile-client-scopes nico nico-rest "$@" 2>&1 < "${STDIN}")" || STATUS=$?
}

fail() {
    printf '%s: %s\n%s\n' "${CASE}" "$1" "${OUTPUT}" >&2
    exit 1
}

# expect_scopes <uuid> <default|optional> <expected lines, space separated>
expect_scopes() {
    local actual
    actual="$({ sort "${STATE}/$1.$2" 2>/dev/null || true; } | tr '\n' ' ')"
    [[ "${actual% }" == "$3" ]] || fail "client $1 $2 scopes: expected '$3', got '${actual% }'"
}

# expect_login <user> <password>
expect_login() {
    [[ "$(<"${STATE}/login.user")" == "$1" ]] || fail "expected a login as $1"
    [[ "$(<"${STATE}/login.password")" == "$2" ]] || fail "expected a login with the password $2"
}

expect_status() {
    [[ "${STATUS}" -eq "$1" ]] || fail "expected exit status $1, got ${STATUS}"
}

expect_failure() {
    [[ "${STATUS}" -ne 0 ]] || fail "expected a nonzero exit status"
    [[ "${OUTPUT}" == *"$1"* ]] || fail "expected output to contain '$1'"
}

REST='rest-uuid,true,nico-rest'
SERVICE='svc-uuid,true,acme,automation'
PUBLIC='pub-uuid,false,web-app'

CASE='clients that hold neither scope'
new_realm "${REST}" "${SERVICE}" "${PUBLIC}"
reconcile
expect_status 0
expect_login admin synthetic
expect_scopes rest-uuid default 'sa-id'
expect_scopes rest-uuid optional 'admin-id'
# The comma in this client ID must not shift its service account flag.
expect_scopes svc-uuid default 'sa-id'
expect_scopes svc-uuid optional ''
# A client without service accounts is left alone.
expect_scopes pub-uuid default ''
! grep -q 'pub-uuid' "${STATE}/calls" || fail 'the client without service accounts was touched'

CASE='second run on a reconciled realm'
reconcile
expect_status 0
! grep -qE '^(update|delete) ' "${STATE}/calls" || fail 'a reconciled realm was changed'

CASE='service_account held as optional'
new_realm "${REST}" "${SERVICE}"
echo sa-id > "${STATE}/svc-uuid.optional"
reconcile
expect_status 0
expect_scopes svc-uuid default 'sa-id'
expect_scopes svc-uuid optional ''

CASE='kc-admin-api held as default'
new_realm "${REST}"
printf 'sa-id\nadmin-id\n' > "${STATE}/rest-uuid.default"
reconcile
expect_status 0
expect_scopes rest-uuid default 'admin-id sa-id'
expect_scopes rest-uuid optional ''

CASE='client listing fails after printing its entries'
new_realm "${REST}" "${SERVICE}"
reconcile listing
expect_failure ''
! grep -qE '^(update|delete) ' "${STATE}/calls" || fail 'assignments ran after a failed listing'

CASE='assignment fails'
new_realm "${REST}"
reconcile update
expect_failure ''

CASE='assignment succeeds without taking effect'
new_realm "${REST}"
reconcile ignored-update
expect_failure 'service_account is not a default scope after the assignment'

CASE='REST API client is missing'
new_realm "${SERVICE}"
reconcile
expect_failure 'client nico-rest not found in realm nico'

CASE='client scope is missing'
new_realm "${REST}"
printf 'sa-id,service_account\n' > "${STATE}/scopes"
reconcile
expect_failure 'client scope kc-admin-api not found in realm nico'

CASE='current admin credentials from the arguments and stdin'
new_realm "${REST}"
# No trailing newline, as a file written with printf or echo -n has.
printf 'rotated-synthetic' > "${WORK}/password"
STDIN="${WORK}/password"
reconcile '' --admin-user ops --password-stdin
expect_status 0
expect_login ops rotated-synthetic
expect_scopes rest-uuid optional 'admin-id'

CASE='password on stdin with a CRLF line ending'
new_realm "${REST}"
printf 'rotated-synthetic\r\n' > "${WORK}/password"
STDIN="${WORK}/password"
reconcile '' --password-stdin
expect_status 0
[[ "$(<"${STATE}/login.password")" == 'rotated-synthetic' ]] || fail 'logged in with the carriage return'

CASE='no password on stdin'
new_realm "${REST}"
STDIN=/dev/null
reconcile '' --password-stdin
expect_failure '--password-stdin: no password on stdin'
[[ ! -e "${STATE}/login.user" ]] || fail 'logged in without a password from stdin'

echo "reconcile-client-scopes tests passed"
