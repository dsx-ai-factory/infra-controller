#!/bin/bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -e

NAMESPACE="${NAMESPACE:-nico-rest}"
API_URL="${API_URL:-http://localhost:8388}"
KEYCLOAK_URL="${KEYCLOAK_URL:-http://localhost:8082}"
ORG="${ORG:-test-org}"
RESTART_API="${RESTART_API:-1}"
# Set to 0 when the Site Agent cannot reach Core yet, since it is not Ready until it
# connects to both Temporal and Core.
WAIT_FOR_SITE_AGENT="${WAIT_FOR_SITE_AGENT:-1}"

# Pin every read/write when invoked by a deployment frontend. Standalone callers
# retain kubectl's normal current-context behavior when no override is supplied.
kubectl() {
    if [[ -n "${LOCAL_DEV_KUBE_CONTEXT:-}" ]]; then
        command kubectl --context "$LOCAL_DEV_KUBE_CONTEXT" "$@"
    else
        command kubectl "$@"
    fi
}

usage() {
    echo "Usage: $0 <command>"
    echo ""
    echo "Commands:"
    echo "  pki         Setup PKI secrets and CA"
    echo "  site-agent  Setup site-agent with a real site"
    echo "  register-site  Register a site and preserve its Secret without changing workloads"
    echo "  temporal-namespace <name>  Ensure a Temporal namespace exists"
    echo "  all         Run both pki and site-agent setup"
    echo "  verify      Verify local deployment health"
    exit 1
}

# ============================================================================
# PKI Setup Functions
# ============================================================================

generate_ca() {
    echo "Generating CA certificate..."

    CA_DIR=$(mktemp -d)
    trap "rm -rf $CA_DIR" RETURN

    cat > "$CA_DIR/ca.cnf" << 'EOFCNF'
[req]
distinguished_name = req_distinguished_name
x509_extensions = v3_ca
prompt = no

[req_distinguished_name]
C = US
ST = CA
L = Local
O = NICo Dev
OU = Dev
CN = nico-local-ca

[v3_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign,digitalSignature
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always,issuer:always
EOFCNF

    openssl req -x509 -sha256 -nodes -newkey rsa:4096 \
        -keyout "$CA_DIR/ca.key" \
        -out "$CA_DIR/ca.crt" \
        -days 3650 \
        -config "$CA_DIR/ca.cnf" \
        -extensions v3_ca

    # Create CA secret in nico-rest namespace for credsmgr
    kubectl create secret tls ca-signing-secret \
        --cert="$CA_DIR/ca.crt" \
        --key="$CA_DIR/ca.key" \
        -n "$NAMESPACE" \
        --dry-run=client -o yaml | kubectl apply -f -

    # Create CA secret in cert-manager namespace for ClusterIssuer
    kubectl create secret tls ca-signing-secret \
        --cert="$CA_DIR/ca.crt" \
        --key="$CA_DIR/ca.key" \
        -n cert-manager \
        --dry-run=client -o yaml | kubectl apply -f -

    echo "CA secret created in both namespaces"
}

create_service_certs() {
    echo "Creating service secrets..."

    # Note: core-grpc-client-site-agent-certs and site-manager-tls are now managed by
    # cert-manager.io Certificate resources (see deploy/kustomize/base/site-agent/certificate.yaml
    # and deploy/kustomize/base/site-manager/certificate.yaml). They will be issued
    # automatically once the nico-rest-ca-issuer ClusterIssuer is applied.

    CA_CERT=$(kubectl get secret ca-signing-secret -n "$NAMESPACE" -o jsonpath='{.data.tls\.crt}' | base64 -d 2>/dev/null || echo "")

    if [ -z "$CA_CERT" ]; then
        echo "Warning: Could not retrieve CA certificate"
        return 0
    fi

    kubectl create secret generic site-registration \
        --from-literal=site-uuid="00000000-0000-4000-8000-000000000001" \
        --from-literal=otp="local-dev-otp-token" \
        --from-literal=creds-url="https://nico-rest-site-manager:8100/v1/sitecreds" \
        --from-literal=cacert="$CA_CERT" \
        -n "$NAMESPACE" \
        --dry-run=client -o yaml | kubectl apply -f -

    echo "Service secrets created"
}

setup_pki() {
    echo "Setting up local PKI..."
    kubectl get ns "$NAMESPACE" > /dev/null 2>&1 || kubectl create ns "$NAMESPACE"
    generate_ca
    create_service_certs
    echo "PKI setup complete."
}

# ============================================================================
# Site-Agent Setup Functions
# ============================================================================

wait_for_services() {
    echo "Waiting for Keycloak..."
    for i in {1..240}; do
        if curl -sf "$KEYCLOAK_URL/realms/nico-dev" > /dev/null 2>&1; then
            break
        fi
        if [ $i -eq 240 ]; then
            echo "ERROR: Keycloak not ready"
            exit 1
        fi
        sleep 1
        echo "Waiting for Keycloak... $i/240"
    done

    # Once Keycloak is ready we normally restart the API server because if Keycloak wasn't ready
    # when it started it would have failed to fetch the JWKS, and therefore it will automatically
    # disable Keycloak support. Integrated deployments can skip the restart when they guarantee
    # that Keycloak was ready before the API started.
    echo "Waiting for API ..."
    if [ "$RESTART_API" = "1" ]; then
        kubectl -n $NAMESPACE rollout restart deployment nico-rest-api
    fi
    if ! kubectl -n $NAMESPACE rollout status deployment nico-rest-api --timeout=240s; then
        echo "ERROR: API is not ready"
        exit 1
    fi

    echo "Waiting for site-manager..."
    if ! kubectl -n $NAMESPACE wait --for=condition=ready pod -l app=nico-rest-site-manager --timeout=360s; then
        echo "ERROR: Site-manager not ready"
        kubectl -n $NAMESPACE get pods -l app=nico-rest-site-manager
        exit 1
    fi
}

get_token() {
    TOKEN=$(curl -sf -X POST "$KEYCLOAK_URL/realms/nico-dev/protocol/openid-connect/token" \
        -H "Content-Type: application/x-www-form-urlencoded" \
        -d "client_id=nico-api" \
        -d "client_secret=nico-local-secret" \
        -d "grant_type=password" \
        -d "username=admin@example.com" \
        -d "password=adminpassword" | jq -r .access_token)

    if [ -z "$TOKEN" ] || [ "$TOKEN" == "null" ]; then
        echo "ERROR: Failed to acquire token"
        exit 1
    fi
    echo "$TOKEN"
}

create_site() {
    local token=$1

    curl -sf "$API_URL/v2/org/$ORG/nico/tenant/current" \
        -H "Authorization: Bearer $token" > /dev/null 2>&1 || true

    PROVIDER_RESP=$(curl -sf "$API_URL/v2/org/$ORG/nico/infrastructure-provider/current" \
        -H "Authorization: Bearer $token" 2>/dev/null || echo "{}")

    PROVIDER_ID=$(echo "$PROVIDER_RESP" | jq -r '.id // empty')
    if [ -z "$PROVIDER_ID" ]; then
        PROVIDER_RESP=$(curl -sf -X POST "$API_URL/v2/org/$ORG/nico/infrastructure-provider" \
            -H "Authorization: Bearer $token" \
            -H "Content-Type: application/json" \
            -d '{"name": "Local Dev Provider", "description": "Local development infrastructure provider"}')
        PROVIDER_ID=$(echo "$PROVIDER_RESP" | jq -r '.id')
    fi

    if ! EXISTING_RESP=$(curl -sf "$API_URL/v2/org/$ORG/nico/site?infrastructureProviderId=$PROVIDER_ID&pageSize=100" \
        -H "Authorization: Bearer $token"); then
        echo "ERROR: Failed to list sites for the infrastructure provider" >&2
        return 1
    fi
    EXISTING_SITE=$(echo "$EXISTING_RESP" | jq -er --arg provider "$PROVIDER_ID" '
        if type != "array" then error("invalid site list") else
          [.[] | select(.name == "local-dev-site" and .infrastructureProviderId == $provider)] as $matches |
          if ($matches | length) > 1 then error("ambiguous local site")
          elif ($matches | length) == 1 then $matches[0].id
          elif length >= 100 then error("local site lookup exceeds one page")
          else "" end
        end') || return 1

    if [ -n "$EXISTING_SITE" ] && [ "$EXISTING_SITE" != "null" ]; then
        SITE_ID="$EXISTING_SITE"
        SITE_REG_TOKEN=$(echo "$EXISTING_RESP" | jq -r --arg id "$SITE_ID" '.[] | select(.id == $id) | .registrationToken // empty' 2>/dev/null)
        return
    fi

    for attempt in 1 2 3; do
        FULL=$(curl -s -w "\n%{http_code}" -X POST "$API_URL/v2/org/$ORG/nico/site?infrastructureProviderId=$PROVIDER_ID" \
            -H "Authorization: Bearer $token" \
            -H "Content-Type: application/json" \
            -d '{
                "name": "local-dev-site",
                "description": "Local development site",
                "location": {"address": "Local Development", "city": "Santa Clara", "state": "CA", "country": "USA", "postalCode": "95054"},
                "contact": {"name": "Dev Team", "email": "dev@example.com", "phone": "555-0100"}
            }')
        HTTP_CODE=$(echo "$FULL" | tail -n 1)
        SITE_RESP=$(echo "$FULL" | sed '$d')

        SITE_ID=$(echo "$SITE_RESP" | jq -r '.id // empty')
        if [ -n "$SITE_ID" ] && [ "$SITE_ID" != "null" ]; then
            SITE_REG_TOKEN=$(echo "$SITE_RESP" | jq -r '.registrationToken // empty')
            return
        fi

        if [ $attempt -lt 3 ]; then
            echo "Site creation attempt $attempt failed (HTTP $HTTP_CODE), retrying..." >&2
            echo "Response: $SITE_RESP" >&2
            read -t 5 < /dev/null || true
        fi
    done

    echo "ERROR: Failed to create site (HTTP $HTTP_CODE)" >&2
    echo "Response: $SITE_RESP" >&2
    exit 1
}

ensure_temporal_namespace() {
    local temporal_namespace=$1
    local temporal_address="temporal-frontend.temporal.svc.cluster.local.:7233"
    local describe_error=""
    local create_error=""

    local temporal_command=(
        kubectl -n temporal exec deployment/temporal-admintools --
        temporal operator namespace
    )

    echo "Registering Temporal namespace: $temporal_namespace"
    for attempt in {1..30}; do
        if describe_error=$("${temporal_command[@]}" describe --namespace "$temporal_namespace" \
            --address "$temporal_address" \
            --tls-cert-path /var/secrets/temporal/certs/server-interservice/tls.crt \
            --tls-key-path /var/secrets/temporal/certs/server-interservice/tls.key \
            --tls-ca-path /var/secrets/temporal/certs/server-interservice/ca.crt \
            --tls-server-name interservice.server.temporal.local 2>&1); then
            echo "Temporal namespace confirmed: $temporal_namespace"
            return
        fi

        create_error=$("${temporal_command[@]}" create --namespace "$temporal_namespace" \
            --address "$temporal_address" \
            --tls-cert-path /var/secrets/temporal/certs/server-interservice/tls.crt \
            --tls-key-path /var/secrets/temporal/certs/server-interservice/tls.key \
            --tls-ca-path /var/secrets/temporal/certs/server-interservice/ca.crt \
            --tls-server-name interservice.server.temporal.local 2>&1) || true
        echo "Attempt $attempt: Temporal namespace not confirmed yet"
        sleep 5
    done

    if describe_error=$("${temporal_command[@]}" describe --namespace "$temporal_namespace" \
        --address "$temporal_address" \
        --tls-cert-path /var/secrets/temporal/certs/server-interservice/tls.crt \
        --tls-key-path /var/secrets/temporal/certs/server-interservice/tls.key \
        --tls-ca-path /var/secrets/temporal/certs/server-interservice/ca.crt \
        --tls-server-name interservice.server.temporal.local 2>&1); then
        echo "Temporal namespace confirmed: $temporal_namespace"
        return
    fi

    echo "ERROR: Temporal namespace $temporal_namespace was not created" >&2
    echo "Last describe error: $describe_error" >&2
    echo "Last create error: $create_error" >&2
    return 1
}

configure_site_agent() {
    local site_id=$1
    kubectl -n $NAMESPACE get configmap nico-rest-site-agent-config -o yaml | \
        sed "s/CLUSTER_ID: .*/CLUSTER_ID: \"$site_id\"/" | \
        sed "s/TEMPORAL_SUBSCRIBE_NAMESPACE: .*/TEMPORAL_SUBSCRIBE_NAMESPACE: \"$site_id\"/" | \
        sed "s/TEMPORAL_SUBSCRIBE_QUEUE: .*/TEMPORAL_SUBSCRIBE_QUEUE: \"site\"/" | \
        kubectl apply -f -

    kubectl -n $NAMESPACE rollout restart sts/nico-rest-site-agent
    # The StatefulSet does not replace a pod that is not Ready, and the Site Agent is
    # not Ready before it has a Site. So replace the pod directly.
    kubectl -n $NAMESPACE delete pod -l app=nico-rest-site-agent --wait=false
    if [ "$WAIT_FOR_SITE_AGENT" = "1" ]; then
        kubectl -n $NAMESPACE rollout status sts/nico-rest-site-agent --timeout=240s
    fi
}

save_site_registration() {
    local existing current_site_id sm_cacert
    # A failed read must not be interpreted as an absent registration.
    existing=$(kubectl -n "$NAMESPACE" get secret site-registration --ignore-not-found -o json) || return 1
    if [ -n "$existing" ]; then
        current_site_id=$(printf '%s' "$existing" | jq -er '.data["site-uuid"]' | base64 -d) || return 1
        if [ "$current_site_id" = "$SITE_ID" ]; then
            if ! printf '%s' "$existing" | jq -e '.data | [.["otp"], .["creds-url"], .cacert] |
                all(.[]; type == "string" and length > 0)' >/dev/null; then
                echo "ERROR: Existing site credentials are incomplete; restore the registration Secret" >&2
                return 1
            fi
            echo "Preserving existing site credentials"
            return
        fi
        if [ "${ALLOW_PLACEHOLDER_REGISTRATION:-0}" != 1 ] && \
           [ "$current_site_id" = "00000000-0000-4000-8000-000000000001" ]; then
            echo "ERROR: Existing registration is a setup placeholder; complete its legacy site-agent setup, or use a fresh cluster if it came from the older Tilt setup" >&2
            return 1
        fi
        if [ "${ALLOW_PLACEHOLDER_REGISTRATION:-0}" != 1 ] || \
           [ "$current_site_id" != "00000000-0000-4000-8000-000000000001" ]; then
            echo "ERROR: Existing site registration belongs to a different site" >&2
            echo "If the old site was discarded and a fresh registration token is available for the new site," >&2
            echo "remove the stale site-registration Secret in namespace $NAMESPACE (kubectl context: ${LOCAL_DEV_KUBE_CONTEXT:-current context}) and rerun registration." >&2
            return 1
        fi
    fi
    if [ -z "${SITE_REG_TOKEN:-}" ] || [ "$SITE_REG_TOKEN" = null ]; then
        echo "ERROR: Registration token is unavailable; restore the existing site credentials" >&2
        return 1
    fi
    sm_cacert=$(kubectl -n "$NAMESPACE" get secret site-manager-tls -o jsonpath='{.data.ca\.crt}' | base64 -d) || return 1
    if [ -z "$sm_cacert" ]; then
        echo "ERROR: Site-manager CA certificate is missing" >&2
        return 1
    fi
    # Keep the token out of process arguments and output. Only the legacy setup
    # path may replace its placeholder; a new binding uses create, not upsert.
    local operation=create
    [ -z "$existing" ] || operation=apply
    SITE_ID="$SITE_ID" SITE_REG_TOKEN="$SITE_REG_TOKEN" SITE_CA="$sm_cacert" SITE_NAMESPACE="$NAMESPACE" \
      jq -n '{apiVersion: "v1", kind: "Secret", metadata: {name: "site-registration", namespace: env.SITE_NAMESPACE},
        type: "Opaque", stringData: {"site-uuid": env.SITE_ID, otp: env.SITE_REG_TOKEN,
          "creds-url": "https://nico-rest-site-manager:8100/v1/sitecreds", cacert: env.SITE_CA}}' | \
      kubectl "$operation" -f -
}

setup_site_registration() {
    local site_resp

    echo "Registering local development site..."
    wait_for_services

    echo "Allowing API and Temporal to stabilize..."
    sleep 10

    echo "Acquiring token..."
    TOKEN=$(get_token)

    echo "Creating site..."
    create_site "$TOKEN"
    echo "Site ID: $SITE_ID"

    if [ -z "${SITE_REG_TOKEN:-}" ] || [ "$SITE_REG_TOKEN" = "null" ]; then
        if ! site_resp=$(curl -sf "$API_URL/v2/org/$ORG/nico/site/$SITE_ID?infrastructureProviderId=$PROVIDER_ID" \
            -H "Authorization: Bearer $TOKEN"); then
            echo "ERROR: Failed to fetch site registration token" >&2
            return 1
        fi
        SITE_REG_TOKEN=$(echo "$site_resp" | jq -r '.registrationToken // empty')
    fi
    if [ -z "$SITE_REG_TOKEN" ] || [ "$SITE_REG_TOKEN" = "null" ]; then
        echo "Registration token is no longer exposed by the API"
    else
        echo "Registration token acquired (${#SITE_REG_TOKEN} chars)"
    fi

    ensure_temporal_namespace "$SITE_ID"
    save_site_registration
    echo "Site registration complete."
}

setup_site_agent() {
    ALLOW_PLACEHOLDER_REGISTRATION=1
    setup_site_registration
    echo "Configuring site-agent..."
    configure_site_agent "$SITE_ID"

    kubectl -n $NAMESPACE get pods -l app=nico-rest-site-agent
    echo "Site-agent setup complete."
}

# ============================================================================
# Verify Functions
# ============================================================================

verify() {
    echo "Verifying local deployment..."

    echo -n "API health... "
    if curl -sf "$API_URL/healthz" 2>/dev/null | jq -e '.is_healthy == true' > /dev/null 2>&1; then
        echo "[OK]"
    else
        echo "[FAIL]"
    fi

    echo -n "Keycloak realm... "
    if curl -sf "$KEYCLOAK_URL/realms/nico-dev" 2>/dev/null | jq -e '.realm == "nico-dev"' > /dev/null 2>&1; then
        echo "[OK]"
    else
        echo "[FAIL]"
    fi

    echo -n "Cert manager... "
    if kubectl -n "$NAMESPACE" get deployment nico-rest-cert-manager -o jsonpath='{.status.readyReplicas}' 2>/dev/null | grep -q "[1-9]"; then
        echo "[OK]"
    else
        echo "[WARN]"
    fi

    echo ""
    kubectl -n $NAMESPACE get pods 2>/dev/null || echo "Could not get pod status"
}

# ============================================================================
# Main
# ============================================================================

case "${1:-}" in
    pki)
        setup_pki
        ;;
    register-site)
        RESTART_API=0
        setup_site_registration
        ;;
    site-agent)
        setup_site_agent
        ;;
    temporal-namespace)
        [ "$#" -eq 2 ] || usage
        ensure_temporal_namespace "$2"
        ;;
    all)
        setup_pki
        setup_site_agent
        ;;
    verify)
        verify
        ;;
    *)
        usage
        ;;
esac
