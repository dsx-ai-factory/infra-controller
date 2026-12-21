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

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
NS="${KEYCLOAK_NS:-nico-rest}"

# KEYCLOAK_DB_* — target database for Keycloak. Defaults to the legacy
# standalone postgres.postgres StatefulSet. setup.sh exports these pointing
# at nico-pg-cluster instead when helm-prereqs/values.yaml::keycloak.useHaPostgres
# resolves to true (see phase 7d), along with KEYCLOAK_DB_PASSWORD_SECRET_NAME/KEY
# pointing at the ESO-synced nico-keycloak-pg-creds Secret.
: "${KEYCLOAK_DB_HOST:=postgres.postgres}"
: "${KEYCLOAK_DB_NAME:=keycloak}"
: "${KEYCLOAK_DB_USER:=keycloak}"
export KEYCLOAK_DB_HOST KEYCLOAK_DB_NAME KEYCLOAK_DB_USER

# KEYCLOAK_DB_SSLMODE — postgres.postgres never terminates TLS, so PgJDBC's
# default sslmode ("prefer") would silently connect in plaintext there;
# "disable" makes that explicit instead of implicit. nico-pg-cluster's
# pg_hba.conf requires TLS, so setup.sh's nico-pg-cluster path exports "require" here.
# Neither mode validates the server certificate/hostname (that needs a
# truststore wired to the operator's CA, not done here) — "require" is
# encrypted-but-unauthenticated, an improvement over the legacy path's plain
# TLS negotiation, not full verification.
: "${KEYCLOAK_DB_SSLMODE:=disable}"
export KEYCLOAK_DB_SSLMODE

# KEYCLOAK_REALM / KEYCLOAK_REST_CLIENT_ID: the realm and the client that nico-rest-api
# is configured with. setup.sh phase 7d exports them from values/nico-rest.yaml
# (keycloak.realm and keycloak.clientID). The defaults are what realm-configmap.yaml
# imports.
REALM="${KEYCLOAK_REALM:-nico}"
REST_CLIENT="${KEYCLOAK_REST_CLIENT_ID:-nico-rest}"

# reconcile-client-scopes.sh runs in the Keycloak pod after the rollout (see below).
# Check what it needs from this machine before anything is applied: the first start of
# a newer Keycloak migrates the database one way, so a file that cannot be read has to
# stop the install before that. An unreadable script would otherwise reach the pod as
# an empty command, which exits 0.
if ! _RECONCILE_SCRIPT="$(cat "${SCRIPT_DIR}/reconcile-client-scopes.sh")" \
    || [[ -z "${_RECONCILE_SCRIPT}" ]]; then
    echo "ERROR: cannot read ${SCRIPT_DIR}/reconcile-client-scopes.sh, or the file is empty" >&2
    exit 1
fi
_ADMIN_PASSWORD=""
if [[ -n "${KEYCLOAK_ADMIN_PASSWORD_FILE:-}" ]]; then
    if [[ ! -r "${KEYCLOAK_ADMIN_PASSWORD_FILE}" || ! -f "${KEYCLOAK_ADMIN_PASSWORD_FILE}" ]]; then
        echo "ERROR: cannot read KEYCLOAK_ADMIN_PASSWORD_FILE (${KEYCLOAK_ADMIN_PASSWORD_FILE})" >&2
        exit 1
    fi
    IFS= read -r _ADMIN_PASSWORD < "${KEYCLOAK_ADMIN_PASSWORD_FILE}" || true
    # A file saved with CRLF line endings leaves a carriage return on the line.
    _ADMIN_PASSWORD="${_ADMIN_PASSWORD%$'\r'}"
    if [[ -z "${_ADMIN_PASSWORD}" ]]; then
        echo "ERROR: KEYCLOAK_ADMIN_PASSWORD_FILE (${KEYCLOAK_ADMIN_PASSWORD_FILE}) has an empty first line" >&2
        exit 1
    fi
fi

kubectl create namespace "${NS}" 2>/dev/null || true

if [[ "${KEYCLOAK_DB_HOST}" == "postgres.postgres" ]]; then
    echo "  Ensuring keycloak database (legacy postgres.postgres)..."
    _PG_POD="$(kubectl get pods -n postgres -l app=postgres \
        -o jsonpath='{.items[0].metadata.name}' 2>/dev/null || true)"

    if [[ -n "${_PG_POD}" ]]; then
        kubectl exec -n postgres "${_PG_POD}" -- \
            psql -U postgres -c "CREATE DATABASE keycloak;" 2>/dev/null || true
        kubectl exec -n postgres "${_PG_POD}" -- \
            psql -U postgres -c "CREATE USER keycloak WITH ENCRYPTED PASSWORD 'keycloak';" 2>/dev/null || true
        kubectl exec -n postgres "${_PG_POD}" -- \
            psql -U postgres -c "ALTER USER keycloak WITH ENCRYPTED PASSWORD 'keycloak';"
        kubectl exec -n postgres "${_PG_POD}" -- \
            psql -U postgres -c "GRANT ALL PRIVILEGES ON DATABASE keycloak TO keycloak;"
        kubectl exec -n postgres "${_PG_POD}" -- \
            psql -U postgres -d keycloak -c "GRANT ALL ON SCHEMA public TO keycloak;"
    else
        echo "  WARNING: no postgres pod found — ensure keycloak DB exists"
    fi

    # deployment.yaml's KC_DB_PASSWORD always reads from a Secret (see
    # KEYCLOAK_DB_PASSWORD_SECRET_NAME/KEY below) — provision one here for
    # the legacy dev password rather than embedding it as a plaintext env value.
    : "${KEYCLOAK_DB_PASSWORD_SECRET_NAME:=keycloak-legacy-db-creds}"
    : "${KEYCLOAK_DB_PASSWORD_SECRET_KEY:=password}"
    kubectl create secret generic "${KEYCLOAK_DB_PASSWORD_SECRET_NAME}" -n "${NS}" \
        --from-literal="${KEYCLOAK_DB_PASSWORD_SECRET_KEY}=keycloak" \
        --dry-run=client -o yaml | kubectl apply -f -
else
    # nico-pg-cluster path: the Zalando operator already created the
    # keycloak.nico user and keycloak database (helm-prereqs/templates/postgresql.yaml,
    # unless keycloak.useHaPostgres is false), so there's nothing to provision here. setup.sh phase
    # 7d already exported KEYCLOAK_DB_PASSWORD_SECRET_NAME/KEY pointing at
    # the ESO-synced nico-keycloak-pg-creds Secret in this namespace.
    echo "  Using nico-pg-cluster (${KEYCLOAK_DB_HOST}/${KEYCLOAK_DB_NAME}) — database already provisioned by the postgres operator"
    : "${KEYCLOAK_DB_PASSWORD_SECRET_NAME:?KEYCLOAK_DB_PASSWORD_SECRET_NAME must be set by setup.sh phase 7d when KEYCLOAK_DB_HOST points at nico-pg-cluster}"
    : "${KEYCLOAK_DB_PASSWORD_SECRET_KEY:?KEYCLOAK_DB_PASSWORD_SECRET_KEY must be set by setup.sh phase 7d when KEYCLOAK_DB_HOST points at nico-pg-cluster}"
fi
export KEYCLOAK_DB_PASSWORD_SECRET_NAME KEYCLOAK_DB_PASSWORD_SECRET_KEY

# deployment.yaml is the only place the image is pinned. Read the tag back from it so a
# bump there cannot leave this message reporting a version we are not deploying, which
# is the version an operator quotes when debugging.
_KC_IMAGE="$(awk '$1 == "image:" { print $2; exit }' "${SCRIPT_DIR}/deployment.yaml")"
echo "  Deploying Keycloak (${_KC_IMAGE:-image pinned in deployment.yaml})..."
kubectl apply -n "${NS}" \
    -f "${SCRIPT_DIR}/realm-configmap.yaml" \
    -f "${SCRIPT_DIR}/service.yaml"
envsubst '${KEYCLOAK_DB_HOST} ${KEYCLOAK_DB_NAME} ${KEYCLOAK_DB_USER} ${KEYCLOAK_DB_SSLMODE} ${KEYCLOAK_DB_PASSWORD_SECRET_NAME} ${KEYCLOAK_DB_PASSWORD_SECRET_KEY}' \
    < "${SCRIPT_DIR}/deployment.yaml" | kubectl apply -n "${NS}" -f -

echo "  Waiting for Keycloak to be ready..."
kubectl rollout status deployment/keycloak -n "${NS}" --timeout=180s

# --import-realm skips a realm that already exists, so a realm created by an earlier
# Keycloak never receives the client scopes realm-configmap.yaml now assigns; see the
# script for which ones NICo depends on. The script logs in as the admin user from the
# Deployment. A Site that changed that user's password, or replaced the user, passes the
# current ones:
#
#   KEYCLOAK_ADMIN_PASSWORD_FILE  file holding the password of the master realm admin
#                                 on its first line. Its content reaches the pod on
#                                 stdin, so it appears in no argument list.
#   KEYCLOAK_ADMIN_USERNAME       that admin's user name, when it is not the one in the
#                                 Deployment.
_RECONCILE_ARGS=("${REALM}" "${REST_CLIENT}")
if [[ -n "${KEYCLOAK_ADMIN_USERNAME:-}" ]]; then
    _RECONCILE_ARGS+=(--admin-user "${KEYCLOAK_ADMIN_USERNAME}")
fi

echo "  Reconciling client scopes in realm ${REALM}..."
_RECONCILE_STATUS=0
if [[ -n "${_ADMIN_PASSWORD}" ]]; then
    printf '%s\n' "${_ADMIN_PASSWORD}" | kubectl exec -i -n "${NS}" deployment/keycloak -- \
        bash -c "${_RECONCILE_SCRIPT}" reconcile-client-scopes \
        "${_RECONCILE_ARGS[@]}" --password-stdin || _RECONCILE_STATUS=$?
else
    kubectl exec -n "${NS}" deployment/keycloak -- \
        bash -c "${_RECONCILE_SCRIPT}" reconcile-client-scopes \
        "${_RECONCILE_ARGS[@]}" || _RECONCILE_STATUS=$?
fi

# Keycloak is up at this point, but the install is not done: without these scopes the
# tokens NICo depends on are wrong. Return the script's status so that whatever runs
# this installer sees the failure.
if (( _RECONCILE_STATUS != 0 )); then
    {
        echo "ERROR: Keycloak is running, but client scope reconciliation in realm ${REALM} failed"
        echo "       (exit status ${_RECONCILE_STATUS}). Until the scopes are assigned:"
        echo "       - a service account client without the service_account scope gets tokens"
        echo "         with no client_id claim, which nico-rest-api does not accept as a"
        echo "         service account"
        echo "       - email login through an identity provider fails, because the Keycloak"
        echo "         Admin API answers 401 to ${REST_CLIENT} without the kc-admin-api scope"
        echo "       If the Keycloak admin password was changed, write the current one to a"
        echo "       file only you can read and run setup.sh again with"
        echo "       KEYCLOAK_ADMIN_PASSWORD_FILE set to its absolute path."
    } >&2
    exit "${_RECONCILE_STATUS}"
fi

echo "  Keycloak ready (realm: ${REALM}, client: ${REST_CLIENT})"
