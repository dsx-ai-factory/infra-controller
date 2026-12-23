#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
# http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Runs inside the Keycloak container; setup.sh passes it to `kubectl exec` as an argument.
#
# Usage: reconcile-client-scopes.sh <realm> <rest-api-client-id>
#            [--admin-user <name>] [--password-stdin]
#
# The script logs in to the master realm as KC_BOOTSTRAP_ADMIN_USERNAME with
# KC_BOOTSTRAP_ADMIN_PASSWORD, which the Deployment sets. A Site that changed them
# names the current admin with --admin-user and sends the current password as the
# first line of stdin with --password-stdin.
#
# realm-configmap.yaml assigns these client scopes on a first import, but --import-realm
# skips a realm that already exists. A realm created by Keycloak 24.0 therefore needs
# them assigned here:
#
#   service_account  as a default scope on every client with service accounts enabled.
#                    Since 26.1.0 this scope is what adds the client_id claim nico-rest-api
#                    uses to tell a service account from a user. Keycloak 24.0 added the
#                    claim to a client the first time it requested a token, so a client
#                    that never did would otherwise lose it.
#   kc-admin-api     as an optional scope on the REST API client. Since 26.8.2 the Admin
#                    REST API accepts a token only with this scope. nico-rest-api requests
#                    it for the token it uses to find the identity provider for an email
#                    login, so the tokens of user logins do not carry it. A client that
#                    already holds the scope as a default scope keeps it that way.
#
# The script reads every assignment back and fails if one is missing, so exit status 0
# means the scopes are in place. Running it again changes nothing.

set -euo pipefail

REALM="${1:?realm is required}"
REST_CLIENT="${2:?REST API client ID is required}"
shift 2

ADMIN_USER="${KC_BOOTSTRAP_ADMIN_USERNAME:-}"
ADMIN_PASSWORD="${KC_BOOTSTRAP_ADMIN_PASSWORD:-}"
while (( $# > 0 )); do
    case "$1" in
        --admin-user)
            ADMIN_USER="${2:?--admin-user needs a user name}"
            shift
            ;;
        --password-stdin)
            # A last line without a newline makes read fail after it filled the variable.
            IFS= read -r ADMIN_PASSWORD || true
            # A file saved with CRLF line endings leaves a carriage return on the line.
            ADMIN_PASSWORD="${ADMIN_PASSWORD%$'\r'}"
            if [[ -z "${ADMIN_PASSWORD}" ]]; then
                echo "--password-stdin: no password on stdin" >&2
                exit 1
            fi
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 1
            ;;
    esac
    shift
done
# Nothing below reads stdin, so do not leave the rest of it open to kcadm.
exec < /dev/null

if [[ -z "${ADMIN_USER}" || -z "${ADMIN_PASSWORD}" ]]; then
    echo "no admin user or password: KC_BOOTSTRAP_ADMIN_USERNAME and KC_BOOTSTRAP_ADMIN_PASSWORD are unset" >&2
    exit 1
fi

KCADM="${KCADM:-/opt/keycloak/bin/kcadm.sh}"
CONFIG="$(mktemp)"
trap 'rm -f "${CONFIG}"' EXIT

# kcadm never reads from the caller's stdin: inside the loops below that is the listing
# being iterated, which a reading kcadm would consume.
kcadm() {
    "${KCADM}" "$@" --config "${CONFIG}" < /dev/null
}

# kcadm reads the password from KC_CLI_PASSWORD, which keeps it out of the process list.
KC_CLI_PASSWORD="${ADMIN_PASSWORD}" kcadm config credentials \
    --server http://localhost:8080 --realm master \
    --user "${ADMIN_USER}" >/dev/null

# Prints a listing as CSV. Callers capture it in a variable before reading it, because a
# loop that reads from a process substitution does not see the listing fail.
list() {
    kcadm get "$1" -r "${REALM}" --fields "$2" --format csv --noquotes
}

# Succeeds if the listing in $1 has a line equal to $2.
has() {
    grep -qxF -- "$2" <<< "$1"
}

scopes="$(list client-scopes id,name)"
# clientId is the last field, so a comma inside it stays in client_id.
clients="$(list clients id,serviceAccountsEnabled,clientId)"

scope_id() {
    local id name
    while IFS=, read -r id name; do
        if [[ "${name}" == "$1" ]]; then
            echo "${id}"
            return 0
        fi
    done <<< "${scopes}"
    echo "client scope $1 not found in realm ${REALM}" >&2
    return 1
}

service_account_scope="$(scope_id service_account)"
admin_api_scope="$(scope_id kc-admin-api)"

rest_client_found=0
while IFS=, read -r id service_accounts_enabled client_id; do
    needs_service_account=0
    needs_admin_api=0
    if [[ "${service_accounts_enabled}" == "true" ]]; then
        needs_service_account=1
    fi
    if [[ "${client_id}" == "${REST_CLIENT}" ]]; then
        needs_admin_api=1
        rest_client_found=1
    fi
    if (( needs_service_account == 0 && needs_admin_api == 0 )); then
        continue
    fi

    default_scopes="$(list "clients/${id}/default-client-scopes" id)"
    optional_scopes="$(list "clients/${id}/optional-client-scopes" id)"

    if (( needs_service_account == 1 )) && ! has "${default_scopes}" "${service_account_scope}"; then
        # Keycloak ignores a default assignment of a scope the client holds as optional.
        if has "${optional_scopes}" "${service_account_scope}"; then
            kcadm delete "clients/${id}/optional-client-scopes/${service_account_scope}" -r "${REALM}"
        fi
        kcadm update "clients/${id}/default-client-scopes/${service_account_scope}" -r "${REALM}"
        echo "    ${client_id}: assigned service_account as a default scope"
    fi
    if (( needs_admin_api == 1 )) && ! has "${default_scopes}" "${admin_api_scope}" \
        && ! has "${optional_scopes}" "${admin_api_scope}"; then
        kcadm update "clients/${id}/optional-client-scopes/${admin_api_scope}" -r "${REALM}"
        echo "    ${client_id}: assigned kc-admin-api as an optional scope"
    fi

    # A successful update does not prove the assignment, so read it back.
    default_scopes="$(list "clients/${id}/default-client-scopes" id)"
    optional_scopes="$(list "clients/${id}/optional-client-scopes" id)"
    if (( needs_service_account == 1 )) && ! has "${default_scopes}" "${service_account_scope}"; then
        echo "${client_id}: service_account is not a default scope after the assignment" >&2
        exit 1
    fi
    if (( needs_admin_api == 1 )) && ! has "${default_scopes}" "${admin_api_scope}" \
        && ! has "${optional_scopes}" "${admin_api_scope}"; then
        echo "${client_id}: kc-admin-api is not assigned after the assignment" >&2
        exit 1
    fi
    echo "    ${client_id}: client scopes in place"
done <<< "${clients}"

if (( rest_client_found == 0 )); then
    echo "client ${REST_CLIENT} not found in realm ${REALM}" >&2
    exit 1
fi
