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
#
# realm-configmap.yaml assigns these client scopes on a first import, but --import-realm
# skips a realm that already exists. A realm created by Keycloak 24.0 therefore needs
# them assigned here:
#
#   service_account  on every client with service accounts enabled. Since 26.1.0 this
#                    scope is what adds the client_id claim nico-rest-api uses to tell a
#                    service account from a user. Keycloak 24.0 added the claim to a
#                    client the first time it requested a token, so a client that never
#                    did would otherwise lose it.
#   kc-admin-api     on the REST API client. Since 26.8.2 the Admin REST API accepts a
#                    token only with this scope, and nico-rest-api calls that API with
#                    the client's own token to find the identity provider for an email
#                    login.
#
# Each assignment is a PUT, so repeating it changes nothing.

set -euo pipefail

REALM="${1:?realm is required}"
REST_CLIENT="${2:?REST API client ID is required}"

KCADM=/opt/keycloak/bin/kcadm.sh
CONFIG="$(mktemp)"
trap 'rm -f "${CONFIG}"' EXIT

kcadm() {
    "${KCADM}" "$@" --config "${CONFIG}"
}

# kcadm reads the password from KC_CLI_PASSWORD, which keeps it out of the process list.
KC_CLI_PASSWORD="${KC_BOOTSTRAP_ADMIN_PASSWORD}" kcadm config credentials \
    --server http://localhost:8080 --realm master \
    --user "${KC_BOOTSTRAP_ADMIN_USERNAME}" >/dev/null

scope_id() {
    local id name
    while IFS=, read -r id name; do
        if [[ "${name}" == "$1" ]]; then
            echo "${id}"
            return 0
        fi
    done < <(kcadm get client-scopes -r "${REALM}" --fields id,name --format csv --noquotes)
    echo "client scope $1 not found in realm ${REALM}" >&2
    return 1
}

service_account_scope="$(scope_id service_account)"
admin_api_scope="$(scope_id kc-admin-api)"

rest_client_found=0
# clientId is the last field, so a comma inside it stays in client_id.
while IFS=, read -r id service_accounts_enabled client_id; do
    if [[ "${service_accounts_enabled}" == "true" ]]; then
        kcadm update "clients/${id}/default-client-scopes/${service_account_scope}" -r "${REALM}"
        echo "    ${client_id}: service_account"
    fi
    if [[ "${client_id}" == "${REST_CLIENT}" ]]; then
        kcadm update "clients/${id}/default-client-scopes/${admin_api_scope}" -r "${REALM}"
        echo "    ${client_id}: kc-admin-api"
        rest_client_found=1
    fi
done < <(kcadm get clients -r "${REALM}" --fields id,serviceAccountsEnabled,clientId \
    --format csv --noquotes)

if (( rest_client_found == 0 )); then
    echo "client ${REST_CLIENT} not found in realm ${REALM}" >&2
    exit 1
fi
